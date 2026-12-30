//! Opening links people send. A bot answers strangers, so only public
//! addresses are reached: never this machine or the network it sits in.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use percent_encoding::percent_decode_str;
use reqwest::header::{HeaderMap, ACCEPT_ENCODING, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use reqwest::{StatusCode, Url};

use super::icy::{self, Demux};
use super::types::{clean_title, strip_extension, title_from_url};
use crate::youtube::ranged::{BoxFuture, FetchError, RangeSource};

const MAX_REDIRECTS: usize = 10;
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// Enough to tell audio from a playlist or a web page.
const HEAD: usize = 4096;
/// Asked for first. Drive counts an open-ended request as a whole download and
/// refuses it once a popular file is over its quota.
const FIRST_RANGE: &str = "bytes=0-1048575";

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..20).contains(&b)))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let embedded = |hi: u16, lo: u16| {
        is_public_v4(Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8))
    };
    match s {
        // IPv4 written as IPv6: compatible, mapped, NAT64 and 6to4.
        [0, 0, 0, 0, 0, 0 | 0xffff, hi, lo] => embedded(hi, lo),
        [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => embedded(hi, lo),
        [0x2002, hi, lo, ..] => embedded(hi, lo),
        // Teredo, local NAT64 and documentation.
        [0x2001, 0, ..] | [0x64, 0xff9b, ..] | [0x2001, 0xdb8, ..] => false,
        // Everything public is in 2000::/3.
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

/// An error with its causes; reqwest keeps the useful part in those.
fn explain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(e) = cause {
        text = format!("{text}: {e}");
        cause = e.source();
    }
    text
}

/// The resolver never sees an address written as numbers, so those are checked here.
fn may_open(url: &Url, allow_private: bool) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(ip) => allow_private || is_public(ip),
        Err(_) => true,
    }
}

struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addrs: Vec<_> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|a| is_public(a.ip())).collect();
            if addrs.is_empty() {
                return Err("the name has no public address".into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Share links that lead to a page, turned into the file behind them.
fn direct_link(mut url: Url) -> Url {
    let host = url.host_str().unwrap_or_default().trim_start_matches("www.").to_string();
    let query = |key: &str| url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned());
    match host.as_str() {
        "drive.google.com" | "docs.google.com" => {
            let parts: Vec<&str> = url.path_segments().map(Iterator::collect).unwrap_or_default();
            let in_path = parts.windows(3).find(|w| w[0] == "file" && w[1] == "d").map(|w| w[2].to_string());
            let by_query = matches!(parts.last(), Some(&"open" | &"uc")).then(|| query("id")).flatten();
            let Some(id) = in_path.or(by_query) else { return url };
            let mut direct = Url::parse("https://drive.usercontent.google.com/download").expect("a fixed link");
            // `confirm` skips the page that says a large file was not virus scanned.
            direct.query_pairs_mut().append_pair("id", &id).append_pair("export", "download").append_pair("confirm", "t");
            if let Some(key) = query("resourcekey") {
                direct.query_pairs_mut().append_pair("resourcekey", &key);
            }
            direct
        }
        "dropbox.com" => {
            let kept: Vec<(String, String)> =
                url.query_pairs().into_owned().filter(|(k, _)| k != "dl" && k != "raw").collect();
            url.query_pairs_mut().clear().extend_pairs(kept).append_pair("dl", "1");
            url
        }
        _ => url,
    }
}

fn header(headers: &HeaderMap, name: impl reqwest::header::AsHeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// A header's text, which servers send as UTF-8 or Latin-1.
fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    let bytes = headers.get(name)?.as_bytes();
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    };
    let text = clean_title(&text);
    (!text.is_empty()).then_some(text)
}

fn disposition_name(headers: &HeaderMap) -> Option<String> {
    let value = String::from_utf8_lossy(headers.get(CONTENT_DISPOSITION)?.as_bytes()).into_owned();
    let param = |key: &str| {
        value.split(';').map(str::trim).find_map(|part| {
            let (k, v) = part.split_once('=')?;
            k.trim().eq_ignore_ascii_case(key).then(|| v.trim().trim_matches('"').to_string())
        })
    };
    let encoded = param("filename*")
        .and_then(|v| v.splitn(3, '\'').nth(2).map(|n| percent_decode_str(n).decode_utf8_lossy().into_owned()));
    encoded.or_else(|| param("filename")).filter(|n| !n.is_empty())
}

fn range_total(headers: &HeaderMap) -> Option<u64> {
    let (range, total) = header(headers, CONTENT_RANGE)?.trim().strip_prefix("bytes ")?.split_once('/')?;
    range.trim().starts_with("0-").then(|| total.trim().parse().ok()).flatten().filter(|&t| t > 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// The server sends any part of the file.
    Ranges { total: u64 },
    /// Sent once from the start; the length is not always known.
    Whole { total: Option<u64> },
    /// Radio.
    Live,
}

/// An opened link: what it is, and its bytes from the start.
pub struct Answer {
    /// The link that was opened.
    pub link: Url,
    /// Where the redirects led.
    pub url: Url,
    pub shape: Shape,
    pub content_type: Option<String>,
    /// The file name or station name the server gave.
    pub name: Option<String>,
    pub body: Body,
}

impl Answer {
    pub fn title(&self) -> String {
        match (&self.name, self.shape) {
            (Some(name), Shape::Live) => name.clone(),
            (Some(name), _) => clean_title(&strip_extension(name)),
            (None, _) => title_from_url(self.url.as_str()),
        }
    }

    /// The name that carries the file's extension.
    pub fn file_name(&self) -> &str {
        match self.shape {
            Shape::Live => self.url.path(),
            _ => self.name.as_deref().unwrap_or(self.url.path()),
        }
    }
}

pub struct Body {
    response: reqwest::Response,
    /// Audio read ahead while looking at the start.
    ahead: Vec<u8>,
    demux: Option<Demux>,
    song: Option<String>,
}

impl Body {
    /// The next piece of audio, or `None` at the end.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        if !self.ahead.is_empty() {
            return Ok(Some(std::mem::take(&mut self.ahead)));
        }
        loop {
            let Some(data) = self.response.chunk().await.map_err(|e| e.to_string())? else { return Ok(None) };
            let audio = self.take_titles(&data);
            if !audio.is_empty() {
                return Ok(Some(audio));
            }
        }
    }

    fn take_titles(&mut self, data: &[u8]) -> Vec<u8> {
        let Some(demux) = &mut self.demux else { return data.to_vec() };
        let mut audio = Vec::with_capacity(data.len());
        if let Some(song) = demux.push(data, &mut audio) {
            self.song = Some(song);
        }
        audio
    }

    /// The song title that arrived since the last call.
    pub fn take_song(&mut self) -> Option<String> {
        self.song.take()
    }

    /// The first bytes, which `chunk` still returns afterwards.
    pub async fn head(&mut self) -> Result<&[u8], String> {
        self.read_ahead(HEAD).await?;
        Ok(&self.ahead)
    }

    async fn read_ahead(&mut self, want: usize) -> Result<(), String> {
        while self.ahead.len() < want {
            let Some(data) = self.response.chunk().await.map_err(|e| e.to_string())? else { break };
            let audio = self.take_titles(&data);
            self.ahead.extend(audio);
        }
        Ok(())
    }

    /// Everything, for a small text file. `None` when it is over `limit`.
    pub async fn all(mut self, limit: u64) -> Result<Option<Vec<u8>>, String> {
        let mut out = Vec::new();
        while let Some(data) = self.chunk().await? {
            out.extend(data);
            if out.len() as u64 > limit {
                return Ok(None);
            }
        }
        Ok(Some(out))
    }
}

#[derive(Clone)]
pub struct WebClient {
    http: reqwest::Client,
    allow_private: bool,
}

impl WebClient {
    pub fn new() -> reqwest::Result<Self> {
        Self::build(false)
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::build(true).unwrap()
    }

    fn build(allow_private: bool) -> reqwest::Result<Self> {
        let redirects = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if !may_open(attempt.url(), allow_private) {
                attempt.error("redirected to an address that is not public")
            } else {
                attempt.follow()
            }
        });
        let mut builder = crate::net::stall_bounded_builder()
            // Some stations refuse any client with "bot" in its name.
            .user_agent(concat!("ttspotify/", env!("CARGO_PKG_VERSION")))
            .redirect(redirects)
            // A proxy would look names up itself, past the address check.
            .no_proxy()
            // SHOUTcast 1 answers `ICY 200 OK`.
            .http09_responses();
        if !allow_private {
            builder = builder.dns_resolver(Arc::new(PublicOnly));
        }
        Ok(Self { http: builder.build()?, allow_private })
    }

    async fn send(&self, url: &Url, ranged: bool) -> Result<reqwest::Response, String> {
        let mut request = self.http.get(url.clone()).header("icy-metadata", "1").header(ACCEPT_ENCODING, "identity");
        if ranged {
            request = request.header(RANGE, FIRST_RANGE);
        }
        tokio::time::timeout(ANSWER_TIMEOUT, request.send())
            .await
            .map_err(|_| "no answer".to_string())?
            .map_err(|e| explain(&e))
    }

    pub async fn open(&self, link: &str) -> Result<Answer, String> {
        let url = direct_link(Url::parse(link.trim()).map_err(|e| e.to_string())?);
        if !may_open(&url, self.allow_private) {
            return Err("not a public web address".to_string());
        }
        let is_radio = |h: &HeaderMap| h.keys().any(|k| k.as_str().starts_with("icy-"));
        let mut response = self.send(&url, true).await?;
        // Radio servers answer a range with a made-up length, or refuse it.
        let dislikes_ranges = match response.status().as_u16() {
            400 | 405 | 406 | 416 | 501 => true,
            206 => is_radio(response.headers()) || range_total(response.headers()).is_none(),
            _ => false,
        };
        if dislikes_ranges {
            response = self.send(&url, false).await?;
        }
        if response.version() == reqwest::Version::HTTP_09 {
            return Self::old_radio(url, response).await;
        }
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }

        let headers = response.headers();
        let radio = is_radio(headers);
        let shape = if radio {
            Shape::Live
        } else if let (StatusCode::PARTIAL_CONTENT, Some(total)) = (response.status(), range_total(headers)) {
            Shape::Ranges { total }
        } else {
            Shape::Whole { total: header(headers, CONTENT_LENGTH).and_then(|l| l.parse().ok()) }
        };
        let name = if radio { header_text(headers, "icy-name") } else { disposition_name(headers) };
        let metaint = header(headers, "icy-metaint").and_then(|n| n.trim().parse().ok()).filter(|&n| n > 0);
        Ok(Answer {
            link: url,
            url: response.url().clone(),
            shape,
            content_type: header(headers, CONTENT_TYPE).map(str::to_string),
            name,
            body: Body { response, ahead: Vec::new(), demux: metaint.map(Demux::new), song: None },
        })
    }

    async fn old_radio(link: Url, response: reqwest::Response) -> Result<Answer, String> {
        let url = response.url().clone();
        let mut body = Body { response, ahead: Vec::new(), demux: None, song: None };
        body.head().await?;
        if !body.ahead.starts_with(b"ICY 200") {
            return Err("not a web server".to_string());
        }
        let (headers, used) = icy::parse_answer(&body.ahead).ok_or("unreadable radio headers")?;
        let find = |key: &str| headers.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        let metaint = find("icy-metaint").and_then(|n| n.parse().ok()).filter(|&n| n > 0);
        let rest = body.ahead.split_off(used);
        body.demux = metaint.map(Demux::new);
        body.ahead = body.take_titles(&rest);
        Ok(Answer {
            link,
            url,
            shape: Shape::Live,
            content_type: find("content-type"),
            name: find("icy-name").map(|n| clean_title(&n)).filter(|n| !n.is_empty()),
            body,
        })
    }

    pub fn ranges(&self, answer: &Answer, total: u64) -> WebRanges {
        let (url, link) = (answer.url.clone(), answer.link.clone());
        WebRanges { client: self.clone(), url, link, refused: AtomicBool::new(false), total }
    }
}

/// Parts of a file on a server that serves them.
pub struct WebRanges {
    client: WebClient,
    url: Url,
    link: Url,
    /// Dropbox redirects to an address that works only once or twice. When
    /// `url` is refused, every part is asked for through `link` instead.
    refused: AtomicBool,
    total: u64,
}

impl RangeSource for WebRanges {
    fn fetch(&self, start: u64, end: u64) -> BoxFuture<'_, Result<Vec<u8>, FetchError>> {
        Box::pin(async move {
            let passing = |e: reqwest::Error| FetchError::Transient(format!("range at byte {start}: {e}"));
            let refused = self.refused.load(Ordering::Relaxed);
            let url = if refused { &self.link } else { &self.url };
            let request = self.client.http.get(url.clone()).header(ACCEPT_ENCODING, "identity");
            let mut response =
                request.header(RANGE, format!("bytes={start}-{}", end - 1)).send().await.map_err(passing)?;
            let status = response.status();
            let expected = format!("bytes {start}-{}/{}", end - 1, self.total);
            if status != StatusCode::PARTIAL_CONTENT || header(response.headers(), CONTENT_RANGE) != Some(&expected) {
                let why = format!("HTTP {} at byte {start}", status.as_u16());
                return Err(if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                    FetchError::Transient(why)
                } else {
                    FetchError::Refused { why, generation: refused.into() }
                });
            }
            let want = (end - start) as usize;
            let mut bytes = Vec::with_capacity(want);
            while let Some(data) = response.chunk().await.map_err(passing)? {
                bytes.extend_from_slice(&data);
                if bytes.len() > want {
                    break;
                }
            }
            if bytes.len() != want {
                return Err(FetchError::Transient(format!("the range at byte {start} has the wrong length")));
            }
            Ok(bytes)
        })
    }

    fn renew(&self, generation: u64) -> BoxFuture<'_, Result<(), String>> {
        self.refused.store(true, Ordering::Relaxed);
        let renewed = if generation == 0 { Ok(()) } else { Err("the link was refused too".to_string()) };
        Box::pin(async { renewed })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rstest::rstest;
    use parking_lot::Mutex;
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicU32;

    /// A server answering each request with what `answer` makes of its text.
    pub(crate) fn serve(answer: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (Ok(mut stream), answer) = (stream, answer.clone()) else { return };
                std::thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut buf = [0; 2048];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf) {
                            Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                            _ => return,
                        }
                    }
                    let _ = stream.write_all(&answer(&String::from_utf8_lossy(&request).to_lowercase()));
                });
            }
        });
        format!("http://{address}")
    }

    /// An HTTP answer that closes the connection after `body`.
    pub(crate) fn http(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {status}\r\nconnection: close\r\n").into_bytes();
        for header in headers {
            out.extend(format!("{header}\r\n").bytes());
        }
        out.extend(b"\r\n");
        out.extend(body);
        out
    }

    /// Serve `data` in ranges.
    pub(crate) fn ranged(request: &str, data: &[u8]) -> Vec<u8> {
        let range = request.split("range: bytes=").nth(1).and_then(|r| r.lines().next()).unwrap_or("0-");
        let (start, end) = range.split_once('-').unwrap();
        let start: usize = start.parse().unwrap();
        let end = end.trim().parse().map_or(data.len(), |e: usize| e + 1).min(data.len());
        let total = data.len();
        http(
            "206 Partial Content",
            &[&format!("content-range: bytes {start}-{}/{total}", end - 1), &format!("content-length: {}", end - start)],
            &data[start..end],
        )
    }

    #[rstest]
    #[case("8.8.8.8", true)]
    #[case("127.0.0.1", false)]
    #[case("10.1.2.3", false)]
    #[case("172.16.0.1", false)]
    #[case("192.168.1.1", false)]
    #[case("169.254.169.254", false)]
    #[case("100.64.0.1", false)]
    #[case("0.0.0.0", false)]
    #[case("255.255.255.255", false)]
    #[case("2606:4700::1111", true)]
    #[case("::1", false)]
    #[case("::", false)]
    #[case("fe80::1", false)]
    #[case("fd00::1", false)]
    #[case("::ffff:192.168.1.1", false)]
    #[case("::ffff:8.8.8.8", true)]
    #[case("64:ff9b::10.0.0.1", false)]
    #[case("2002:c0a8:0101::1", false)]
    fn only_public_addresses_are_public(#[case] ip: &str, #[case] public: bool) {
        assert_eq!(is_public(ip.parse().unwrap()), public);
    }

    #[rstest]
    #[case("http://127.0.0.1/a.mp3")]
    #[case("http://2130706433/a.mp3")]
    #[case("http://0x7f.1/a.mp3")]
    #[case("http://[::1]/a.mp3")]
    #[case("http://localhost/a.mp3")]
    #[case("ftp://example.com/a.mp3")]
    #[case("file:///etc/passwd")]
    #[tokio::test]
    async fn a_link_into_this_machine_is_never_opened(#[case] link: &str) {
        assert!(WebClient::new().unwrap().open(link).await.is_err());
    }

    #[rstest]
    #[case(
        "https://drive.google.com/file/d/1AbC-d_E/view?usp=sharing",
        "https://drive.usercontent.google.com/download?id=1AbC-d_E&export=download&confirm=t"
    )]
    #[case(
        "https://drive.google.com/open?id=XYZ&resourcekey=0-k",
        "https://drive.usercontent.google.com/download?id=XYZ&export=download&confirm=t&resourcekey=0-k"
    )]
    #[case("https://drive.google.com/drive/folders/XYZ", "https://drive.google.com/drive/folders/XYZ")]
    #[case(
        "https://www.dropbox.com/scl/fi/abc/song.mp3?rlkey=k&dl=0",
        "https://www.dropbox.com/scl/fi/abc/song.mp3?rlkey=k&dl=1"
    )]
    #[case("https://example.com/a.mp3?dl=0", "https://example.com/a.mp3?dl=0")]
    fn share_links_become_file_links(#[case] link: &str, #[case] direct: &str) {
        assert_eq!(direct_link(Url::parse(link).unwrap()).as_str(), direct);
    }

    #[tokio::test]
    async fn a_file_server_is_read_in_ranges() {
        let data: Vec<u8> = (0..9000u32).map(|n| n as u8).collect();
        let served = data.clone();
        let base = serve(move |request| ranged(request, &served));
        let web = WebClient::for_test();
        let mut answer = web.open(&format!("{base}/My%20Song.mp3")).await.unwrap();
        assert_eq!(answer.shape, Shape::Ranges { total: 9000 });
        assert_eq!(answer.title(), "My Song");
        assert!(answer.body.head().await.unwrap().starts_with(&data[..100]));
        let source = web.ranges(&answer, 9000);
        assert_eq!(source.fetch(10, 20).await.unwrap(), &data[10..20]);
    }

    #[tokio::test]
    async fn an_address_that_stops_working_is_asked_for_again_through_the_link() {
        let data: Vec<u8> = (0..9000u32).map(|n| n as u8).collect();
        let served = data.clone();
        let redirects = AtomicU32::new(0);
        let used = Mutex::new(std::collections::HashSet::new());
        let base = serve(move |request| {
            let path = request.split(' ').nth(1).unwrap().to_string();
            if path == "/song" {
                let n = redirects.fetch_add(1, Ordering::Relaxed);
                http("302 Found", &[&format!("location: /once/{n}"), "content-length: 0"], b"")
            } else if used.lock().insert(path) {
                ranged(request, &served)
            } else {
                http("403 Forbidden", &["content-length: 0"], b"")
            }
        });
        let web = WebClient::for_test();
        let answer = web.open(&format!("{base}/song")).await.unwrap();
        let source = web.ranges(&answer, 9000);
        let Err(FetchError::Refused { generation, .. }) = source.fetch(10, 20).await else { panic!("not refused") };
        source.renew(generation).await.unwrap();
        assert_eq!(source.fetch(10, 20).await.unwrap(), &data[10..20]);
        assert_eq!(source.fetch(20, 30).await.unwrap(), &data[20..30]);
        assert!(source.renew(1).await.is_err());
    }

    #[tokio::test]
    async fn a_name_from_the_server_wins_over_the_link() {
        let base = serve(|_| {
            http("200 OK", &["content-length: 3", "content-disposition: attachment; filename=\"x.mp3\"; filename*=UTF-8''Caf%C3%A9.mp3"], b"ID3")
        });
        let answer = WebClient::for_test().open(&format!("{base}/download?id=1")).await.unwrap();
        assert_eq!(answer.shape, Shape::Whole { total: Some(3) });
        assert_eq!((answer.title().as_str(), answer.file_name()), ("Caf\u{e9}", "Caf\u{e9}.mp3"));
    }

    const RADIO: &[u8] = b"AAAA\x02StreamTitle='One - Two';\0\0\0\0\0\0\0\0BBBB\0";

    #[tokio::test]
    async fn radio_is_live_even_when_it_claims_a_length() {
        let base = serve(|request| {
            let headers = ["icy-name: My Radio", "icy-metaint: 4", "content-type: audio/mpeg"];
            if request.contains("range:") {
                let faked = [&headers[..], &["content-range: bytes 0-9/10"]].concat();
                http("206 Partial Content", &faked, b"never read")
            } else {
                http("200 OK", &headers, RADIO)
            }
        });
        let mut answer = WebClient::for_test().open(&base).await.unwrap();
        assert_eq!((answer.shape, answer.title().as_str()), (Shape::Live, "My Radio"));
        assert_eq!(answer.body.head().await.unwrap(), b"AAAABBBB");
        assert_eq!(answer.body.take_song().as_deref(), Some("One - Two"));
    }

    #[tokio::test]
    async fn a_server_older_than_http_plays_too() {
        let base = serve(|_| [b"ICY 200 OK\r\nicy-name:Old Radio\r\nicy-metaint:4\r\n\r\n", RADIO].concat());
        let mut answer = WebClient::for_test().open(&base).await.unwrap();
        assert_eq!((answer.shape, answer.title().as_str()), (Shape::Live, "Old Radio"));
        assert_eq!(answer.body.head().await.unwrap(), b"AAAABBBB");
    }

    #[tokio::test]
    async fn a_redirect_into_the_home_network_is_refused() {
        let policy = |to: &str| may_open(&Url::parse(to).unwrap(), false);
        assert!(!policy("http://192.168.1.1/admin") && !policy("http://[::ffff:10.0.0.1]/"));
        assert!(policy("https://example.com/a.mp3") && policy("http://1.1.1.1/a.mp3"));
    }

    #[tokio::test]
    async fn a_missing_file_is_an_error() {
        let base = serve(|_| http("404 Not Found", &["content-length: 0"], b""));
        assert_eq!(WebClient::for_test().open(&base).await.err().as_deref(), Some("HTTP 404"));
    }
}
