//! Reading M3U and PLS playlist files.

use std::collections::BTreeMap;

pub const MAX_ENTRIES: usize = 1000;
/// Playlist files past this size are refused.
pub const MAX_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    /// A link, or a path that may be relative to the playlist.
    pub location: String,
    pub title: String,
    pub duration_ms: u32,
}

pub fn parse(bytes: &[u8]) -> Vec<Entry> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    // Old players wrote these in the system code page; Latin-1 is the nearest guess.
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    };
    let is_pls = text.trim_start().get(..10).is_some_and(|s| s.eq_ignore_ascii_case("[playlist]"));
    let mut entries = if is_pls { parse_pls(&text) } else { parse_m3u(&text) };
    entries.truncate(MAX_ENTRIES);
    entries
}

/// Seconds as playlists write them; -1 and 0 mean unknown.
fn duration(text: &str) -> u32 {
    let secs = text.trim().parse::<f64>().unwrap_or(0.0);
    if secs > 0.0 { (secs * 1000.0).min(u32::MAX as f64) as u32 } else { 0 }
}

fn parse_m3u(text: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut next = Entry::default();
    for line in text.lines().map(str::trim) {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            // `#EXTINF:123 tvg-id="a, b",Title`: the title follows the first comma outside quotes.
            let mut quoted = false;
            let comma = info.find(|c: char| {
                quoted ^= c == '"';
                c == ',' && !quoted
            });
            let (head, title) = comma.map_or((info, ""), |at| (&info[..at], &info[at + 1..]));
            next.duration_ms = duration(head.split_whitespace().next().unwrap_or(""));
            next.title = title.trim().to_string();
        } else if !line.is_empty() && !line.starts_with('#') {
            let mut entry = std::mem::take(&mut next);
            entry.location = line.to_string();
            entries.push(entry);
        }
    }
    entries
}

fn parse_pls(text: &str) -> Vec<Entry> {
    let mut entries: BTreeMap<u32, Entry> = BTreeMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim().to_lowercase();
        let digits = key.trim_start_matches(|c: char| !c.is_ascii_digit());
        let Ok(number) = digits.parse::<u32>() else { continue };
        let value = value.trim();
        match &key[..key.len() - digits.len()] {
            "file" => entries.entry(number).or_default().location = value.to_string(),
            "title" => entries.entry(number).or_default().title = value.to_string(),
            "length" => entries.entry(number).or_default().duration_ms = duration(value),
            _ => {}
        }
    }
    entries.into_values().filter(|e| !e.location.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(location: &str, title: &str, duration_ms: u32) -> Entry {
        Entry { location: location.into(), title: title.into(), duration_ms }
    }

    #[test]
    fn m3u_entries_keep_their_titles_and_lengths() {
        let text = "\u{feff}#EXTM3U\r\n#EXTINF:123,Artist - Song\r\nmusic\\a.mp3\r\n\r\n# note\r\nhttp://r/live\r\n\
                    #EXTINF:-1 tvg-name=\"a, b\",Radio\r\nhttp://r/2\r\n";
        assert_eq!(parse(text.as_bytes()), vec![
            entry("music\\a.mp3", "Artist - Song", 123_000),
            entry("http://r/live", "", 0),
            entry("http://r/2", "Radio", 0),
        ]);
    }

    #[test]
    fn pls_entries_come_in_number_order() {
        let text = "[playlist]\nFile10=http://c\nFile2=http://b\nTitle2=B\nLength2=60\nFile1=http://a\nTitle3=no file\nNumberOfEntries=3\n";
        assert_eq!(parse(text.as_bytes()), vec![
            entry("http://a", "", 0),
            entry("http://b", "B", 60_000),
            entry("http://c", "", 0),
        ]);
    }

    #[test]
    fn a_playlist_that_is_not_utf8_is_still_read() {
        assert_eq!(parse(b"#EXTM3U\n#EXTINF:1,Caf\xE9\ncaf\xE9.mp3\n"), vec![entry("caf\u{e9}.mp3", "Caf\u{e9}", 1000)]);
    }

    #[test]
    fn a_huge_playlist_is_cut() {
        assert_eq!(parse("http://a/x\n".repeat(5000).as_bytes()).len(), MAX_ENTRIES);
        assert!(parse(b"").is_empty());
    }
}
