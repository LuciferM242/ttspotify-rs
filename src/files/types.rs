//! What a file track is and how its uri is written.

use std::path::PathBuf;

/// Longest title kept; it goes into the TeamTalk status line and chat replies.
const MAX_TITLE: usize = 150;

/// Where a file's audio comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRef {
    Web(String),
    Local(PathBuf),
    /// Uploaded to a TeamTalk channel.
    Channel { channel: i32, id: i32, name: String },
}

impl FileRef {
    pub fn to_uri(&self) -> String {
        match self {
            Self::Web(url) => url.clone(),
            Self::Local(path) => format!("path:{}", path.display()),
            Self::Channel { channel, id, name } => format!("ttfile:{channel}:{id}:{name}"),
        }
    }

    pub fn parse(uri: &str) -> Option<Self> {
        if let Some(path) = uri.strip_prefix("path:") {
            return Some(Self::Local(PathBuf::from(path)));
        }
        if let Some(rest) = uri.strip_prefix("ttfile:") {
            let mut parts = rest.splitn(3, ':');
            return Some(Self::Channel {
                channel: parts.next()?.parse().ok()?,
                id: parts.next()?.parse().ok()?,
                name: parts.next()?.to_string(),
            });
        }
        is_web_link(uri).then(|| Self::Web(uri.to_string()))
    }
}

pub fn is_web_link(text: &str) -> bool {
    let scheme = |s: &str| text.get(..s.len()).is_some_and(|head| head.eq_ignore_ascii_case(s));
    scheme("http://") || scheme("https://")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTrack {
    pub uri: String,
    pub title: String,
    /// The song a radio station says it is playing.
    pub song: Option<String>,
    /// 0 when the length is not known.
    pub duration_ms: u32,
    /// A stream with no end.
    pub live: bool,
}

impl FileTrack {
    pub fn new(source: &FileRef, title: &str) -> Self {
        let title = clean_title(title);
        Self {
            uri: source.to_uri(),
            title: if title.is_empty() { default_title(source) } else { title },
            song: None,
            duration_ms: 0,
            live: false,
        }
    }

    pub fn display_name(&self) -> String {
        match &self.song {
            Some(song) => format!("{}: {song}", self.title),
            None => self.title.clone(),
        }
    }

    pub fn duration_display(&self) -> String {
        if self.live {
            return "live".to_string();
        }
        if self.duration_ms == 0 {
            return "unknown length".to_string();
        }
        let secs = self.duration_ms / 1000;
        format!("{}:{:02}", secs / 60, secs % 60)
    }

    /// What `url` shows: the link, or only the name of a file that has none.
    pub fn link(&self) -> String {
        match FileRef::parse(&self.uri) {
            Some(FileRef::Web(url)) => url,
            Some(source) => default_title(&source),
            None => self.title.clone(),
        }
    }

    /// Whether the track can be found again after a restart.
    pub fn is_lasting(&self) -> bool {
        !matches!(FileRef::parse(&self.uri), Some(FileRef::Channel { .. }) | None)
    }
}

/// A title for a source that did not name itself.
fn default_title(source: &FileRef) -> String {
    match source {
        FileRef::Web(url) => title_from_url(url),
        FileRef::Local(path) => {
            clean_title(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
        }
        FileRef::Channel { name, .. } => clean_title(name),
    }
}

/// The file name at the end of a link, or its host.
pub fn title_from_url(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else { return clean_title(url) };
    let last = parsed
        .path_segments()
        .and_then(|mut parts| parts.rfind(|p| !p.is_empty()))
        .map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy().into_owned());
    let name = clean_title(&strip_extension(&last.unwrap_or_default()));
    if name.is_empty() { parsed.host_str().unwrap_or(url).to_string() } else { name }
}

/// Drop a short extension such as `.mp3`, keeping names like `Mr. Blue Sky`.
pub fn strip_extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty() && (1..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            stem.to_string()
        }
        _ => name.to_string(),
    }
}

/// One line, no control characters, not too long.
pub fn clean_title(raw: &str) -> String {
    let line: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().take(MAX_TITLE).collect::<String>().trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn a_uri_reads_back_as_what_wrote_it() {
        for source in [
            FileRef::Web("https://example.com/a.mp3".into()),
            FileRef::Local(PathBuf::from(r"C:\Music\a b.mp3")),
            FileRef::Channel { channel: 4, id: 17, name: "live: take 2.mp3".into() },
        ] {
            assert_eq!(FileRef::parse(&source.to_uri()), Some(source));
        }
        assert_eq!(FileRef::parse("spotify:track:abc"), None);
        assert_eq!(FileRef::parse("ttfile:x:1:a.mp3"), None);
    }

    #[rstest]
    #[case("https://example.com/music/My%20Song.mp3?x=1", "My Song")]
    #[case("https://example.com/Mr.%20Blue%20Sky", "Mr. Blue Sky")]
    #[case("https://radio.example.com/", "radio.example.com")]
    #[case("http://radio.example.com:8000/stream", "stream")]
    fn a_link_without_a_title_is_named_after_its_file(#[case] url: &str, #[case] title: &str) {
        assert_eq!(title_from_url(url), title);
    }

    #[test]
    fn a_title_is_one_short_line() {
        assert_eq!(clean_title(" a\r\nb\t c\0"), "a b c");
        assert_eq!(clean_title(&"\u{e9}".repeat(500)).chars().count(), MAX_TITLE);
    }

    #[test]
    fn a_length_is_shown_only_when_there_is_one() {
        let mut t = FileTrack::new(&FileRef::Web("https://e.com/a.mp3".into()), "");
        assert_eq!(t.duration_display(), "unknown length");
        t.duration_ms = 65_000;
        assert_eq!(t.duration_display(), "1:05");
        t.live = true;
        assert_eq!(t.duration_display(), "live");
    }

    #[test]
    fn the_link_of_a_device_file_does_not_show_its_folder() {
        let path = if cfg!(windows) { r"C:\Users\me\Music\a.mp3" } else { "/home/me/Music/a.mp3" };
        assert_eq!(FileTrack::new(&FileRef::Local(path.into()), "Tagged").link(), "a.mp3");
    }

    #[test]
    fn only_channel_files_do_not_last() {
        assert!(FileTrack::new(&FileRef::Web("https://e.com/a.mp3".into()), "").is_lasting());
        let uploaded = FileRef::Channel { channel: 1, id: 2, name: "a.mp3".into() };
        assert!(!FileTrack::new(&uploaded, "").is_lasting());
    }
}
