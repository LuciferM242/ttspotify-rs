//! A temporary file that is read while something else is still writing it from
//! the start: the TeamTalk SDK, or a download that cannot be fetched in ranges.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use symphonia::core::io::MediaSource;

const POLL: Duration = Duration::from_millis(50);
/// How long a reader waits for the file to grow.
const STALL: Duration = Duration::from_secs(30);

#[derive(Default)]
struct State {
    /// Nothing more will be written.
    done: bool,
    failure: Option<String>,
    closed: bool,
}

pub struct Growing {
    path: PathBuf,
    total: u64,
    state: Mutex<State>,
}

impl Growing {
    pub fn new(path: PathBuf, total: u64) -> Arc<Self> {
        Arc::new(Self { path, total, state: Mutex::default() })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn finish(&self) {
        self.state.lock().done = true;
    }

    /// What is written still reads; waiting for more reports `why`.
    pub fn fail(&self, why: String) {
        self.state.lock().failure.get_or_insert(why);
    }

    /// Wake a waiting reader with an error.
    pub fn close(&self) {
        self.state.lock().closed = true;
    }

    pub fn touch(&self) {
        let _ = crate::audio_cache::touch(&self.path);
    }
}

impl Drop for Growing {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.path);
        if gone(&path) {
            return;
        }
        // The SDK keeps the file open for a moment after a cancel.
        std::thread::spawn(move || {
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(500));
                if gone(&path) {
                    return;
                }
            }
            tracing::debug!("{} is still in use; the cache sweep removes it later", path.display());
        });
    }
}

fn gone(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

pub struct GrowingReader {
    growing: Arc<Growing>,
    file: Option<File>,
    pos: u64,
    seekable: bool,
}

impl GrowingReader {
    /// Decoders scan to the end of a seekable source before the first sound,
    /// which waits for the whole file, so playback starts on an unseekable one.
    pub fn new(growing: Arc<Growing>, seekable: bool) -> Self {
        Self { growing, file: None, pos: 0, seekable }
    }

    /// Bytes on disk, once the writer has created the file.
    fn written(&mut self) -> io::Result<u64> {
        if self.file.is_none() {
            match File::open(&self.growing.path) {
                Ok(file) => self.file = Some(file),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
                Err(e) => return Err(e),
            }
        }
        self.file.as_ref().map_or(Ok(0), |f| Ok(f.metadata()?.len()))
    }
}

impl Read for GrowingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.growing.total {
            return Ok(0);
        }
        let mut last = 0;
        let mut grew = Instant::now();
        let available = loop {
            // Read before the length: nothing is written after `done`.
            let (done, failure) = {
                let state = self.growing.state.lock();
                if state.closed {
                    return Err(io::Error::other("the download was stopped"));
                }
                (state.done, state.failure.clone())
            };
            let written = self.written()?;
            if written > self.pos {
                break written - self.pos;
            }
            if let Some(why) = failure {
                return Err(io::Error::other(why));
            }
            if done {
                return Ok(0);
            }
            if written > last {
                last = written;
                grew = Instant::now();
            } else if grew.elapsed() > STALL {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the download stopped arriving"));
            }
            std::thread::sleep(POLL);
        };
        let want = buf.len().min(available as usize);
        let file = self.file.as_mut().expect("opened to learn its length");
        file.seek(SeekFrom::Start(self.pos))?;
        let n = file.read(&mut buf[..want])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for GrowingReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if !self.seekable {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "still downloading"));
        }
        let next = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => self.growing.total as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        self.pos = u64::try_from(next).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        Ok(self.pos)
    }
}

impl MediaSource for GrowingReader {
    fn is_seekable(&self) -> bool {
        self.seekable
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.growing.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ttspotify-growing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn a_reader_waits_for_bytes_that_are_still_to_come() {
        let growing = Growing::new(scratch("wait.part"), 6);
        let writer = {
            let growing = growing.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(120));
                let mut file = File::create(growing.path()).unwrap();
                file.write_all(b"abc").unwrap();
                std::thread::sleep(Duration::from_millis(120));
                file.write_all(b"def").unwrap();
                growing.finish();
            })
        };
        let mut got = String::new();
        GrowingReader::new(growing, false).read_to_string(&mut got).unwrap();
        writer.join().unwrap();
        assert_eq!(got, "abcdef");
    }

    #[test]
    fn a_failed_download_reads_as_far_as_it_got() {
        let growing = Growing::new(scratch("fail.part"), 6);
        std::fs::write(growing.path(), b"abc").unwrap();
        growing.fail("connection lost".into());
        let mut got = Vec::new();
        let error = GrowingReader::new(growing, false).read_to_end(&mut got).unwrap_err();
        assert_eq!((got.as_slice(), error.to_string().as_str()), (&b"abc"[..], "connection lost"));
    }

    #[test]
    fn a_stop_releases_a_waiting_reader() {
        let growing = Growing::new(scratch("stop.part"), 6);
        let reader = {
            let growing = growing.clone();
            std::thread::spawn(move || GrowingReader::new(growing, false).read(&mut [0; 4]))
        };
        std::thread::sleep(Duration::from_millis(100));
        growing.close();
        assert!(reader.join().unwrap().is_err());
    }

    #[test]
    fn the_file_is_deleted_when_nothing_uses_it() {
        let growing = Growing::new(scratch("drop.part"), 3);
        std::fs::write(growing.path(), b"abc").unwrap();
        let path = growing.path().to_path_buf();
        drop(growing);
        assert!(!path.exists());
    }
}
