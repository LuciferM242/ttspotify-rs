//! Telling audio, playlists and everything else apart by their first bytes.

/// Extensions listed by `files` and trusted when the bytes say nothing.
pub const AUDIO_EXTENSIONS: [&str; 13] =
    ["mp3", "m4a", "m4b", "aac", "flac", "wav", "ogg", "oga", "opus", "aif", "aiff", "mp2", "mp4"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Probably playable. Carries the container when the bytes name it.
    Audio(Option<&'static str>),
    Playlist,
    /// A list of short segments, which this player does not follow.
    Hls,
    WebPage,
    Other,
}

/// The lowercase extension of a file name or a link's path.
pub fn extension(name: &str) -> Option<String> {
    let name = name.split(['?', '#']).next().unwrap_or(name);
    let last = name.rsplit(['/', '\\']).next()?;
    let (stem, ext) = last.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then(|| ext.to_lowercase())
}

pub fn is_audio_name(name: &str) -> bool {
    extension(name).is_some_and(|ext| AUDIO_EXTENSIONS.contains(&ext.as_str()))
}

fn audio_magic(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"ID3") {
        return Some("mp3");
    }
    if head.starts_with(b"fLaC") {
        return Some("flac");
    }
    if head.starts_with(b"OggS") {
        return Some("ogg");
    }
    if head.len() >= 12 {
        if &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
            return Some("wav");
        }
        if &head[..4] == b"FORM" && matches!(&head[8..12], b"AIFF" | b"AIFC") {
            return Some("aiff");
        }
        if &head[4..8] == b"ftyp" {
            return Some("m4a");
        }
    }
    match head {
        // ADTS sync with layer 0, then MPEG audio sync with a real layer.
        [0xFF, b, ..] if b & 0xF6 == 0xF0 => Some("aac"),
        [0xFF, b, ..] if b & 0xE0 == 0xE0 && b & 0x06 != 0 => Some("mp3"),
        _ => None,
    }
}

/// `name` is the file name or link; `content_type` what a server called it.
pub fn classify(head: &[u8], content_type: Option<&str>, name: &str) -> Kind {
    if let Some(container) = audio_magic(head) {
        return Kind::Audio(Some(container));
    }
    let mime = content_type
        .and_then(|t| t.split(';').next())
        .map(|t| t.trim().to_lowercase())
        .unwrap_or_default();
    let ext = extension(name).unwrap_or_default();

    let text = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head).trim_ascii_start();
    if text.windows(7).any(|w| w == b"#EXT-X-") {
        return Kind::Hls;
    }
    let lower: Vec<u8> = text.iter().take(16).map(u8::to_ascii_lowercase).collect();
    if lower.starts_with(b"#extm3u") || lower.starts_with(b"[playlist]") {
        return Kind::Playlist;
    }
    if lower.starts_with(b"<") || mime == "text/html" {
        return Kind::WebPage;
    }
    let printable = !text.is_empty() && !text.contains(&0);
    let list_named = matches!(ext.as_str(), "m3u" | "m3u8" | "pls") || mime.contains("mpegurl") || mime.contains("scpls");
    if list_named && printable {
        return Kind::Playlist;
    }
    // Radio joins mid-frame, and some files start with padding.
    if mime.starts_with("audio/") || mime == "application/ogg" || AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        return Kind::Audio(None);
    }
    Kind::Other
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case(b"ID3\x04\0\0\0\0\0\0\0\0", Some("mp3"))]
    #[case(b"\xFF\xFB\x90\x64", Some("mp3"))]
    #[case(b"\xFF\xF1\x50\x80", Some("aac"))]
    #[case(b"fLaC\0\0", Some("flac"))]
    #[case(b"OggS\0\x02", Some("ogg"))]
    #[case(b"RIFF\0\0\0\0WAVEfmt ", Some("wav"))]
    #[case(b"\0\0\0\x20ftypM4A ", Some("m4a"))]
    #[case(b"FORM\0\0\0\0AIFFCOMM", Some("aiff"))]
    fn audio_is_known_by_its_bytes_whatever_it_is_called(#[case] head: &[u8], #[case] container: Option<&'static str>) {
        assert_eq!(classify(head, None, "notes.txt"), Kind::Audio(container));
        assert_eq!(classify(head, Some("application/octet-stream"), ""), Kind::Audio(container));
    }

    #[rstest]
    #[case(b"<!DOCTYPE html><html>", Some("text/html; charset=utf-8"), "song.mp3", Kind::WebPage)]
    #[case(b"  <html>", None, "song.mp3", Kind::WebPage)]
    #[case(b"\xEF\xBB\xBF#EXTM3U\n#EXTINF:1,a\na.mp3", None, "x", Kind::Playlist)]
    #[case(b"[Playlist]\nFile1=http://a/", None, "x", Kind::Playlist)]
    #[case(b"http://a/stream\n", None, "radio.m3u", Kind::Playlist)]
    #[case(b"#EXTM3U\n#EXT-X-VERSION:3\n", None, "live.m3u8", Kind::Hls)]
    #[case(b"\x12\x34\x56\x78", Some("audio/mpeg"), "stream", Kind::Audio(None))]
    #[case(b"MZ\x90\0", Some("application/x-msdownload"), "setup.exe", Kind::Other)]
    #[case(b"plain words", Some("text/plain"), "notes.txt", Kind::Other)]
    #[case(b"", None, "", Kind::Other)]
    fn everything_else_is_told_apart(
        #[case] head: &[u8],
        #[case] mime: Option<&str>,
        #[case] name: &str,
        #[case] kind: Kind,
    ) {
        assert_eq!(classify(head, mime, name), kind);
    }

    #[test]
    fn an_extension_comes_from_the_last_part_of_a_name() {
        assert_eq!(extension("https://e.com/a.b/Song.MP3?dl=1#t").as_deref(), Some("mp3"));
        assert_eq!(extension(r"C:\my.music\song"), None);
        assert_eq!(extension(".mp3"), None);
        assert!(is_audio_name("x.FLAC") && !is_audio_name("x.zip"));
    }
}
