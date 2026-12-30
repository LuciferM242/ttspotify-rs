//! Playing files uploaded to a TeamTalk channel. The SDK can only save them to
//! disk, so a temporary copy is played while it is still arriving.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use teamtalk::types::{ChannelId, CommandId, FileId, FileTransfer, FileTransferStatus, TransferId};

use super::growing::Growing;
use super::sniff;
use super::types::{FileRef, FileTrack};

/// The part of the TeamTalk client this needs.
#[cfg_attr(test, mockall::automock)]
pub trait FileServer: Send + Sync {
    /// Name, id and size of every file in a channel.
    fn list(&self, channel: i32) -> Vec<(String, i32, i64)>;
    /// Ask for a file; the command's id, or 0 when it could not be sent.
    fn request(&self, channel: i32, id: i32, path: &str) -> i32;
    fn cancel(&self, transfer: i32);
}

impl FileServer for teamtalk::Client {
    fn list(&self, channel: i32) -> Vec<(String, i32, i64)> {
        self.get_channel_files(ChannelId(channel)).into_iter().map(|f| (f.name, f.id.0, f.size)).collect()
    }

    fn request(&self, channel: i32, id: i32, path: &str) -> i32 {
        self.recv_file(ChannelId(channel), FileId(id), path).0
    }

    fn cancel(&self, transfer: i32) {
        let _ = self.cancel_file_transfer(TransferId(transfer));
    }
}

/// The audio files in a channel, in name order.
pub fn audio_files(server: &dyn FileServer, channel: i32) -> Vec<FileTrack> {
    let mut files: Vec<_> =
        server.list(channel).into_iter().filter(|(name, _, size)| *size > 0 && sniff::is_audio_name(name)).collect();
    files.sort_by_key(|(name, id, _)| (name.to_lowercase(), *id));
    files
        .into_iter()
        .map(|(name, id, _)| FileTrack::new(&FileRef::Channel { channel, id, name }, ""))
        .collect()
}

/// A fresh name in the cache folder the sweep looks after.
pub fn temp_path() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let cache = if cfg!(test) { std::env::temp_dir().join("ttspotify-test") } else { crate::paths::cache_dir() };
    cache.join("files").join(format!("{}-{n}.part", std::process::id()))
}

struct Running {
    growing: Weak<Growing>,
    command: i32,
    transfer: Option<i32>,
}

/// Downloads in progress, by the path the SDK writes to.
pub struct ChannelFiles {
    server: Arc<dyn FileServer>,
    running: Mutex<HashMap<String, Running>>,
}

/// A download that is cancelled when dropped.
pub struct Download {
    pub growing: Arc<Growing>,
    owner: Arc<ChannelFiles>,
    key: String,
}

impl Drop for Download {
    fn drop(&mut self) {
        self.growing.close();
        let running = self.owner.running.lock().remove(&self.key);
        if let Some(transfer) = running.and_then(|r| r.transfer) {
            self.owner.server.cancel(transfer);
        }
    }
}

impl ChannelFiles {
    pub fn new(server: Arc<dyn FileServer>) -> Arc<Self> {
        Arc::new(Self { server, running: Mutex::default() })
    }

    pub fn start(self: &Arc<Self>, channel: i32, id: i32, name: &str) -> Result<Download, String> {
        let listed = self.server.list(channel).into_iter().find(|(n, i, _)| *i == id && n == name);
        let Some((_, _, size)) = listed.filter(|(_, _, size)| *size > 0) else {
            return Err("the file is no longer in the channel".to_string());
        };
        let path = temp_path();
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        }
        let key = path.to_string_lossy().into_owned();
        let growing = Growing::new(path, size as u64);
        // Held across the request: its events arrive on another thread.
        let mut running = self.running.lock();
        let command = self.server.request(channel, id, &key);
        if command <= 0 {
            return Err("the download could not be requested".to_string());
        }
        running.insert(key.clone(), Running { growing: Arc::downgrade(&growing), command, transfer: None });
        drop(running);
        Ok(Download { growing, owner: self.clone(), key })
    }

    pub fn on_transfer(&self, transfer: &FileTransfer) {
        if !transfer.inbound {
            return;
        }
        let growing = {
            let mut running = self.running.lock();
            let entry = running.get_mut(&transfer.local_path);
            if let Some(entry) = entry {
                entry.transfer = Some(transfer.id.0);
                entry.growing.upgrade()
            } else {
                None
            }
        };
        let Some(growing) = growing else {
            // Skipped before the server answered.
            if transfer.status == FileTransferStatus::Active {
                self.server.cancel(transfer.id.0);
                drop(Growing::new(PathBuf::from(&transfer.local_path), 0));
            }
            return;
        };
        match transfer.status {
            FileTransferStatus::Active => {}
            FileTransferStatus::Finished => growing.finish(),
            FileTransferStatus::Error | FileTransferStatus::Closed => {
                growing.fail("the server stopped sending the file".to_string());
            }
        }
    }

    pub fn on_command_error(&self, command: CommandId, why: &str) {
        let running = self.running.lock();
        if let Some(growing) = running.values().find(|r| r.command == command.0).and_then(|r| r.growing.upgrade()) {
            growing.fail(format!("the server refused the file: {why}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::growing::GrowingReader;
    use std::io::Read;

    fn server() -> MockFileServer {
        let mut server = MockFileServer::new();
        server.expect_list().returning(|_| {
            vec![("b.mp3".into(), 2, 3), ("notes.txt".into(), 3, 9), ("A.flac".into(), 1, 3), ("empty.mp3".into(), 4, 0)]
        });
        server
    }

    fn event(status: FileTransferStatus, path: &str) -> FileTransfer {
        FileTransfer::new(status, TransferId(70), ChannelId(5), path, "b.mp3", 3, 0, true)
    }

    fn read(download: &Download) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        GrowingReader::new(download.growing.clone(), false).read_to_end(&mut out).map(|_| out)
    }

    #[test]
    fn only_audio_files_are_listed_by_name() {
        let names: Vec<_> = audio_files(&server(), 5).into_iter().map(|t| t.title).collect();
        assert_eq!(names, ["A.flac", "b.mp3"]);
    }

    #[test]
    fn a_file_arrives_and_a_finished_download_is_cleaned_up() {
        let mut server = server();
        server.expect_request().withf(|c, i, _| (*c, *i) == (5, 2)).return_const(9);
        server.expect_cancel().withf(|t| *t == 70).times(1).return_const(());
        let files = ChannelFiles::new(Arc::new(server));
        let download = files.start(5, 2, "b.mp3").unwrap();
        let path = download.growing.path().to_path_buf();
        files.on_transfer(&event(FileTransferStatus::Active, &download.key));
        std::fs::write(&path, b"abc").unwrap();
        files.on_transfer(&event(FileTransferStatus::Finished, &download.key));
        assert_eq!(read(&download).unwrap(), b"abc");
        drop(download);
        assert!(!path.exists() && files.running.lock().is_empty());
    }

    #[test]
    fn a_refused_download_says_why() {
        let mut server = server();
        server.expect_request().return_const(9);
        let files = ChannelFiles::new(Arc::new(server));
        let download = files.start(5, 2, "b.mp3").unwrap();
        files.on_command_error(CommandId(8), "someone else's");
        files.on_command_error(CommandId(9), "not authorized");
        assert_eq!(read(&download).unwrap_err().to_string(), "the server refused the file: not authorized");
    }

    #[test]
    fn a_transfer_starting_after_a_skip_is_cancelled() {
        let mut server = server();
        server.expect_request().return_const(9);
        server.expect_cancel().withf(|t| *t == 70).times(1).return_const(());
        let files = ChannelFiles::new(Arc::new(server));
        let download = files.start(5, 2, "b.mp3").unwrap();
        let key = download.key.clone();
        drop(download);
        files.on_transfer(&event(FileTransferStatus::Active, &key));
    }

    #[test]
    fn a_deleted_file_is_not_requested() {
        let files = ChannelFiles::new(Arc::new(server()));
        assert!(files.start(5, 2, "renamed.mp3").is_err() && files.start(5, 8, "b.mp3").is_err());
    }
}
