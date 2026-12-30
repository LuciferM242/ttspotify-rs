//! Turning what someone typed after `url` into tracks.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use super::playlist::{self, Entry};
use super::sniff::{self, Kind};
use super::types::{clean_title, is_web_link, strip_extension, FileRef, FileTrack};
use super::web::{Shape, WebClient};
use super::{local, sniff::classify};
use crate::audio::contain;

const TIMEOUT: Duration = Duration::from_secs(45);
/// A playlist holding only a link to another playlist is followed this often.
const MAX_NESTING: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveError {
    /// Paths are turned off in the config.
    LocalOff,
    /// One answer for every path that does not play, so nobody can find out
    /// which files exist.
    NotPlayable,
    LinkFailed,
    LinkNotAudio,
    WebPage,
    Hls,
    EmptyPlaylist,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Resolved {
    pub tracks: Vec<FileTrack>,
    /// They came out of a playlist, however many there are.
    pub is_list: bool,
}

/// Quotes come along when a path is copied in Explorer.
fn unquote(input: &str) -> &str {
    let input = input.trim();
    let inner = |a: char, b: char| input.strip_prefix(a).and_then(|s| s.strip_suffix(b));
    inner('"', '"').or_else(|| inner('\'', '\'')).or_else(|| inner('<', '>')).unwrap_or(input).trim()
}

pub async fn resolve(input: &str, web: &WebClient, allow_local: bool) -> Result<Resolved, ResolveError> {
    let input = unquote(input);
    if is_web_link(input) {
        return tokio::time::timeout(TIMEOUT, resolve_link(input, web)).await.unwrap_or(Err(ResolveError::LinkFailed));
    }
    if !allow_local {
        return Err(ResolveError::LocalOff);
    }
    let path = input.to_string();
    // Opening a file reads its headers, which is where broken ones do harm.
    contain::run(move || Ok(resolve_path(&path))).await.unwrap_or(Err(ResolveError::NotPlayable))
}

async fn resolve_link(link: &str, web: &WebClient) -> Result<Resolved, ResolveError> {
    let mut link = link.to_string();
    let mut title = String::new();
    for _ in 0..MAX_NESTING {
        let failed = |e: String| {
            tracing::info!("url: a link did not open: {e}");
            ResolveError::LinkFailed
        };
        let mut answer = web.open(&link).await.map_err(failed)?;
        let content_type = answer.content_type.clone();
        let name = answer.file_name().to_string();
        let kind = classify(answer.body.head().await.map_err(failed)?, content_type.as_deref(), &name);
        match kind {
            Kind::Audio(_) => {
                let title = if title.is_empty() { answer.title() } else { title };
                let mut track = FileTrack::new(&FileRef::Web(link), &title);
                track.live = answer.shape == Shape::Live;
                return Ok(Resolved { tracks: vec![track], is_list: false });
            }
            Kind::Hls => return Err(ResolveError::Hls),
            Kind::WebPage => return Err(ResolveError::WebPage),
            Kind::Other => return Err(ResolveError::LinkNotAudio),
            Kind::Playlist => {
                if matches!(answer.shape, Shape::Ranges { total } if total > playlist::MAX_BYTES) {
                    return Err(ResolveError::LinkNotAudio);
                }
                let base = answer.url.clone();
                let bytes = answer.body.all(playlist::MAX_BYTES).await.map_err(failed)?;
                let mut tracks: Vec<FileTrack> = playlist::parse(&bytes.ok_or(ResolveError::LinkNotAudio)?)
                    .iter()
                    .filter_map(|entry| web_entry(entry, &base))
                    .collect();
                merge_mirrors(&mut tracks);
                match tracks.len() {
                    0 => return Err(ResolveError::EmptyPlaylist),
                    // Usually a radio station: open it to learn what it is.
                    1 => {
                        let only = tracks.remove(0);
                        title = only.title;
                        link = only.uri;
                    }
                    _ => return Ok(Resolved { tracks, is_list: true }),
                }
            }
        }
    }
    Err(ResolveError::LinkNotAudio)
}

/// Stations list one stream on several servers; keep the first of each.
fn merge_mirrors(tracks: &mut Vec<FileTrack>) {
    let mut seen = std::collections::HashSet::new();
    tracks.retain(|track| {
        let Ok(url) = reqwest::Url::parse(&track.uri) else { return true };
        let is_stream = url.path().len() > 1 && !sniff::is_audio_name(url.path());
        !is_stream || seen.insert(format!("{}?{}", url.path(), url.query().unwrap_or("")))
    });
}

/// A playlist from the web may name links only, never files on this device.
fn web_entry(entry: &Entry, base: &reqwest::Url) -> Option<FileTrack> {
    let url = base.join(&entry.location).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some(with_length(FileTrack::new(&FileRef::Web(url.into()), &entry.title), entry))
}

fn with_length(mut track: FileTrack, entry: &Entry) -> FileTrack {
    track.duration_ms = entry.duration_ms;
    track
}

fn resolve_path(text: &str) -> Result<Resolved, ResolveError> {
    let refused = ResolveError::NotPlayable;
    let path = local::safe_path(text).ok_or(refused)?;
    let mut file = local::open(&path).map_err(|_| refused)?;
    let mut head = Vec::new();
    file.by_ref().take(4096).read_to_end(&mut head).map_err(|_| refused)?;
    match classify(&head, None, text) {
        Kind::Audio(_) => {
            let file = local::open(&path).map_err(|_| refused)?;
            let decoding =
                super::player::open(file, sniff::extension(text).as_deref()).map_err(|_| refused)?;
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let title = decoding.title.clone().unwrap_or_else(|| strip_extension(&name));
            let mut track = FileTrack::new(&FileRef::Local(path), &clean_title(&title));
            track.duration_ms = decoding.duration_ms;
            Ok(Resolved { tracks: vec![track], is_list: false })
        }
        Kind::Playlist => {
            let mut bytes = Vec::new();
            let file = local::open(&path).map_err(|_| refused)?;
            file.take(playlist::MAX_BYTES + 1).read_to_end(&mut bytes).map_err(|_| refused)?;
            if bytes.len() as u64 > playlist::MAX_BYTES {
                return Err(refused);
            }
            let folder = path.parent().unwrap_or(Path::new(""));
            let tracks: Vec<_> = playlist::parse(&bytes).iter().filter_map(|e| local_entry(e, folder)).collect();
            if tracks.is_empty() {
                return Err(refused);
            }
            Ok(Resolved { tracks, is_list: true })
        }
        _ => Err(refused),
    }
}

fn local_entry(entry: &Entry, folder: &Path) -> Option<FileTrack> {
    if is_web_link(&entry.location) {
        return Some(with_length(FileTrack::new(&FileRef::Web(entry.location.clone()), &entry.title), entry));
    }
    // Playlists written on Windows separate folders with backslashes.
    let location = if cfg!(windows) { entry.location.clone() } else { entry.location.replace('\\', "/") };
    // Joining a network path would replace the folder, so it is refused first.
    if location.starts_with("//") || location.starts_with(r"\\") {
        return None;
    }
    let path = local::safe_path(folder.join(location).to_str()?)?;
    if !sniff::is_audio_name(path.to_str()?) || !path.is_file() {
        return None;
    }
    let name = strip_extension(&path.file_name()?.to_string_lossy());
    let title = if entry.title.is_empty() { name } else { entry.title.clone() };
    Some(with_length(FileTrack::new(&FileRef::Local(path), &title), entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::web::tests::{http, serve};
    use rstest::rstest;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ttspotify-resolve-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn run(input: &str) -> Result<Resolved, ResolveError> {
        resolve(input, &WebClient::for_test(), true).await
    }

    const M4A: &[u8] = include_bytes!("../youtube/testdata/silence.m4a");

    #[tokio::test]
    async fn a_path_plays_and_shows_its_length() {
        let file = scratch("path").join("My Song.m4a");
        std::fs::write(&file, M4A).unwrap();
        let got = run(&format!("\"{}\"", file.display())).await.unwrap();
        assert_eq!(got.tracks[0].title, "My Song");
        assert!(got.tracks[0].duration_ms > 0 && !got.is_list);
    }

    #[tokio::test]
    async fn every_path_that_does_not_play_gets_the_same_answer() {
        let dir = scratch("same");
        std::fs::write(dir.join("notes.txt"), "private words").unwrap();
        std::fs::write(dir.join("fake.mp3"), "private words").unwrap();
        for name in ["notes.txt", "fake.mp3", "missing.mp3", ""] {
            assert_eq!(run(&dir.join(name).display().to_string()).await, Err(ResolveError::NotPlayable), "{name}");
        }
        assert_eq!(run(r"\\server\share\a.mp3").await, Err(ResolveError::NotPlayable));
    }

    #[tokio::test]
    async fn paths_can_be_turned_off_and_links_still_open() {
        let file = scratch("off").join("a.m4a");
        std::fs::write(&file, M4A).unwrap();
        let web = WebClient::for_test();
        assert_eq!(resolve(&file.display().to_string(), &web, false).await, Err(ResolveError::LocalOff));
        assert_eq!(resolve("/no/such/file", &web, false).await, Err(ResolveError::LocalOff));
        let base = serve(|_| http("200 OK", &["content-type: audio/mpeg"], b"ID3"));
        assert_eq!(resolve(&format!("{base}/a.mp3"), &web, false).await.unwrap().tracks[0].title, "a");
    }

    #[tokio::test]
    async fn a_playlist_on_the_device_plays_what_is_there() {
        let dir = scratch("list");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("one.m4a"), M4A).unwrap();
        std::fs::write(dir.join("secret.txt"), "x").unwrap();
        let list = "#EXTM3U\n#EXTINF:5,First\nsub\\one.m4a\nmissing.mp3\nsecret.txt\n\\\\server\\share\\a.mp3\n//server/share/b.mp3\nhttp://radio.example.com/live\n";
        std::fs::write(dir.join("mix.m3u"), list).unwrap();
        let got = run(&dir.join("mix.m3u").display().to_string()).await.unwrap();
        let titles: Vec<_> = got.tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["First", "live"]);
        assert!(got.is_list && got.tracks[0].duration_ms == 5000);
    }

    #[tokio::test]
    async fn a_playlist_on_the_web_cannot_name_files_on_the_device() {
        let base = serve(|_| {
            let list = "#EXTM3U\nC:\\Users\\me\\a.mp3\nfile:///etc/passwd\npath:/etc/passwd\nttfile:1:2:a.mp3\nsub/b.mp3\nhttp://e.com/c.mp3\n";
            http("200 OK", &["content-type: audio/x-mpegurl"], list.as_bytes())
        });
        let got = run(&format!("{base}/music/list.m3u")).await.unwrap();
        let uris: Vec<_> = got.tracks.iter().map(|t| t.uri.clone()).collect();
        assert_eq!(uris, [format!("{base}/music/sub/b.mp3"), "http://e.com/c.mp3".to_string()]);
    }

    #[tokio::test]
    async fn a_station_playlist_leads_to_the_station() {
        let base = serve(|request| {
            if request.starts_with("get /radio.pls") {
                http("200 OK", &["content-type: audio/x-scpls"], b"[playlist]\nFile1=/live\n")
            } else {
                http("200 OK", &["icy-name: My Radio", "content-type: audio/mpeg"], b"\xFF\xFB\x90\x64")
            }
        });
        let got = run(&format!("{base}/radio.pls")).await.unwrap();
        assert_eq!(got.tracks[0].uri, format!("{base}/live"));
        assert!(got.tracks[0].live && !got.is_list);
    }

    #[test]
    fn one_station_on_several_servers_is_one_entry() {
        let track = |uri: &str| FileTrack::new(&FileRef::Web(uri.into()), "x");
        let mut tracks: Vec<_> = [
            "https://ice1.e.com/jazz-128",
            "https://ice2.e.com/jazz-128",
            "https://ice1.e.com/rock-128",
            "http://a.e.com/",
            "http://b.e.com/",
            "https://a.e.com/disc1/01.mp3",
            "https://b.e.com/disc1/01.mp3",
        ]
        .map(track)
        .to_vec();
        merge_mirrors(&mut tracks);
        assert_eq!(tracks.len(), 6);
    }

    #[rstest]
    #[case(b"<!DOCTYPE html>", ResolveError::WebPage)]
    #[case(b"#EXTM3U\n#EXT-X-VERSION:3\n", ResolveError::Hls)]
    #[case(b"#EXTM3U\n", ResolveError::EmptyPlaylist)]
    #[case(b"PK\x03\x04", ResolveError::LinkNotAudio)]
    #[tokio::test]
    async fn a_link_to_something_else_says_what_is_wrong(#[case] body: &'static [u8], #[case] error: ResolveError) {
        let base = serve(move |_| http("200 OK", &[], body));
        assert_eq!(run(&base).await, Err(error));
    }

    #[tokio::test]
    async fn a_playlist_that_leads_to_itself_ends() {
        let base = serve(|_| http("200 OK", &[], b"#EXTM3U\n/again.m3u\n"));
        assert_eq!(run(&base).await, Err(ResolveError::LinkNotAudio));
    }
}
