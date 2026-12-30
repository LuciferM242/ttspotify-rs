//! Files on the bot's own device. Anyone may name a path, so what a path can
//! reach is decided from its text, before the disk is touched.

use std::fs::File;
use std::path::PathBuf;

/// A path that can only be a file on this device.
///
/// On Windows merely opening `\\server\share` signs in to that server with the
/// account's credentials, so nothing but a drive-letter path is accepted.
pub fn safe_path(text: &str) -> Option<PathBuf> {
    if text.contains('\0') {
        return None;
    }
    let ok = if cfg!(windows) { is_drive_path(text) } else { text.starts_with('/') && !text.starts_with("//") };
    ok.then(|| PathBuf::from(text))
}

fn is_drive_path(text: &str) -> bool {
    let b = text.as_bytes();
    if b.len() < 4 || !b[0].is_ascii_alphabetic() || b[1] != b':' || !matches!(b[2], b'\\' | b'/') {
        return false;
    }
    // A second colon names a hidden stream inside a file.
    !text[2..].contains(':') && !text[3..].split(['\\', '/']).any(is_device_name)
}

/// Names Windows opens as hardware in any folder and with any extension.
fn is_device_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let port = |p: &str| stem.strip_prefix(p).is_some_and(|n| n.chars().count() == 1 && !n.starts_with(|c: char| c.is_alphabetic()));
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$") || port("COM") || port("LPT")
}

/// Open a regular file. Anything else, such as a folder or a pipe, is refused
/// before opening it, which could wait forever.
pub fn open(path: &std::path::Path) -> std::io::Result<File> {
    let refused = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file");
    let path = path.to_str().and_then(safe_path).ok_or_else(refused)?;
    if !std::fs::metadata(&path)?.is_file() {
        return Err(refused());
    }
    File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case(r"C:\Music\song.mp3", true)]
    #[case("d:/Music/My song (live).mp3", true)]
    #[case(r"C:\Music\Console.mp3", true)]
    #[case(r"\\server\share\a.mp3", false)]
    #[case("//server/share/a.mp3", false)]
    #[case(r"\\?\C:\a.mp3", false)]
    #[case(r"\\.\pipe\x", false)]
    #[case(r"\Music\a.mp3", false)]
    #[case("C:a.mp3", false)]
    #[case("a.mp3", false)]
    #[case(r"C:\a.mp3:hidden", false)]
    #[case(r"C:\con", false)]
    #[case(r"C:\x\NUL.mp3", false)]
    #[case(r"C:\COM1 .mp3", false)]
    #[case("", false)]
    fn only_drive_paths_are_opened_on_windows(#[case] path: &str, #[case] ok: bool) {
        assert_eq!(is_drive_path(path), ok);
    }

    #[test]
    fn a_folder_is_not_a_file() {
        assert!(open(&std::env::temp_dir()).is_err());
    }
}
