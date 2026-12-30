//! Plays `Track::File` entries: files from links, the device and the channel,
//! and radio streams.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use symphonia::core::io::MediaSource;
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::task::JoinHandle;

use super::adts::AdtsReader;
use super::channel::{temp_path, ChannelFiles};
use super::growing::{Growing, GrowingReader};
use super::sniff::{classify, extension, Kind};
use super::types::FileRef;
use super::web::{Answer, Body, Shape, WebClient, WebRanges};
use crate::audio::contain;
use crate::audio::decode::{open_decoding, run_decode, Decoding, Ended, Output, Seeking, Touch, TrackControl};
use crate::bot::commands::BotCommand;
use crate::bot::state::SharedState;
use crate::player::MediaPlayer;
use crate::youtube::ranged::{spawn_workers, BlockStore, Coverage, StoreReader, FULL_DOWNLOAD_MAX, WORKERS};

/// Pieces of a stream held between the network and the decoder.
const PIPE: usize = 64;
/// A server can claim any length, and room is set aside for what it claims.
const MAX_FILE: u64 = 4 << 30;
/// Waits before opening a dropped radio stream again.
const RETRIES: [u64; 6] = [1, 2, 4, 8, 15, 30];
/// A stream that lasted this long gets every retry again.
const STEADY: Duration = Duration::from_secs(60);

/// What playing a track taught about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackInfo {
    /// The name in the file's tags.
    pub title: Option<String>,
    /// The song a radio station says it is playing.
    pub song: Option<String>,
    pub duration_ms: u32,
    pub live: bool,
}

struct Current {
    task: JoinHandle<()>,
    ctrl: Arc<TrackControl>,
    seekable: Arc<AtomicBool>,
}

pub struct FilePlayer {
    shared: Arc<Shared>,
    audio_tx: Sender<Vec<i16>>,
    state: SharedState,
    pipeline_pos_ms: Arc<AtomicU32>,
    current: Mutex<Option<Current>>,
    /// Bumped on every load and stop, so a stale end-of-track is recognised.
    generation: Arc<AtomicU64>,
}

struct Shared {
    web: WebClient,
    channel: Arc<ChannelFiles>,
    local_files: bool,
    cmd_tx: UnboundedSender<BotCommand>,
}

/// One track being played.
struct Playing {
    shared: Arc<Shared>,
    generation: u64,
    out: Output,
    seekable: Arc<AtomicBool>,
}

/// Runs when the task playing a track finishes or is aborted.
struct OnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

impl FilePlayer {
    pub fn new(
        web: WebClient,
        channel: Arc<ChannelFiles>,
        local_files: bool,
        cmd_tx: UnboundedSender<BotCommand>,
        audio_tx: Sender<Vec<i16>>,
        state: SharedState,
        pipeline_pos_ms: Arc<AtomicU32>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared { web, channel, local_files, cmd_tx }),
            audio_tx,
            state,
            pipeline_pos_ms,
            current: Mutex::new(None),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn is_stale_generation(&self, signal: u64) -> bool {
        signal != self.generation.load(Ordering::Relaxed)
    }

    fn abort_current(&self) {
        if let Some(current) = self.current.lock().take() {
            current.ctrl.stopped.store(true, Ordering::Relaxed);
            current.task.abort();
        }
    }
}

impl Drop for FilePlayer {
    fn drop(&mut self) {
        self.abort_current();
    }
}

impl MediaPlayer for FilePlayer {
    fn load(&self, uri: &str) {
        self.abort_current();
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let ctrl = Arc::new(TrackControl::default());
        let seekable = Arc::new(AtomicBool::new(true));
        let playing = Playing {
            shared: self.shared.clone(),
            generation,
            out: Output {
                audio_tx: self.audio_tx.clone(),
                ctrl: ctrl.clone(),
                state: self.state.clone(),
                pipeline_pos_ms: self.pipeline_pos_ms.clone(),
            },
            seekable: seekable.clone(),
        };
        let source = FileRef::parse(uri);
        let task = tokio::spawn(async move {
            let result = match source {
                Some(source) => playing.play(source).await,
                None => Err("unreadable track address".to_string()),
            };
            if let Err(e) = &result {
                tracing::error!("File playback failed: {e}");
            }
            let _ = playing.shared.cmd_tx.send(BotCommand::TrackEnded {
                service: crate::services::Service::File,
                generation,
                error: result.err(),
            });
        });
        *self.current.lock() = Some(Current { task, ctrl, seekable });
    }

    fn play(&self) {
        if let Some(current) = self.current.lock().as_ref() {
            current.ctrl.paused.store(false, Ordering::Relaxed);
        }
    }

    fn pause(&self) {
        if let Some(current) = self.current.lock().as_ref() {
            current.ctrl.paused.store(true, Ordering::Relaxed);
        }
    }

    fn stop(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.abort_current();
    }

    fn seek(&self, position_ms: u32) -> bool {
        let current = self.current.lock();
        let Some(current) = current.as_ref() else { return false };
        if current.task.is_finished() || !current.seekable.load(Ordering::Relaxed) {
            return false;
        }
        current.ctrl.seek_to_ms.store(position_ms, Ordering::Relaxed);
        current.ctrl.seek_requested.store(true, Ordering::Relaxed);
        true
    }

    fn preload(&self, _uri: &str) {}
}

/// Radio joins in the middle of a frame, where only the type tells what it is.
fn type_hint(content_type: Option<&str>) -> Option<String> {
    content_type?.to_lowercase().contains("aac").then(|| "aac".to_string())
}

/// Open a source as what its name, type or first bytes said it is.
pub(crate) fn open(source: impl MediaSource + 'static, hint: Option<&str>) -> Result<Decoding, String> {
    if hint == Some("aac") {
        open_decoding(Box::new(AdtsReader::new(source)), hint)
    } else {
        open_decoding(Box::new(source), hint)
    }
}

type Decoded = Result<Ended, String>;

impl Playing {
    async fn play(&self, source: FileRef) -> Result<(), String> {
        match source {
            FileRef::Local(path) => {
                if !self.shared.local_files {
                    return Err("playing files from this device is turned off".to_string());
                }
                self.decode(move |tell, out| {
                    let file = super::local::open(&path).map_err(|e| e.to_string())?;
                    let hint = path.to_str().and_then(extension);
                    let first = open(file, hint.as_deref())?;
                    tell.file(&first);
                    run_decode(first, Seeking::Native { priming: 0 }, 0, None, out)
                })
                .await
                .map(|_| ())
            }
            FileRef::Channel { channel, id, name } => {
                let download = self.shared.channel.start(channel, id, &name)?;
                self.growing(download.growing.clone(), extension(&name), std::future::pending()).await
            }
            FileRef::Web(url) => self.web(&url).await,
        }
    }

    /// Decode on a thread of its own, which ends by itself once stopped.
    async fn decode(&self, work: impl FnOnce(&Tell, Output) -> Decoded + Send + 'static) -> Decoded {
        let tell = self.tell();
        let out = self.out.clone();
        contain::run(move || work(&tell, out)).await
    }

    fn tell(&self) -> Tell {
        Tell { cmd_tx: self.shared.cmd_tx.clone(), generation: self.generation }
    }

    /// Decode what `feed` brings in. Only the decoder decides when it is over.
    async fn decode_fed(
        &self,
        feed: impl std::future::Future<Output = ()>,
        work: impl FnOnce(&Tell, Output) -> Decoded + Send + 'static,
    ) -> Decoded {
        let decode = self.decode(work);
        tokio::pin!(decode, feed);
        tokio::select! {
            result = &mut decode => return result,
            () = &mut feed => {}
        }
        decode.await
    }

    async fn growing(
        &self,
        growing: Arc<Growing>,
        hint: Option<String>,
        feed: impl std::future::Future<Output = ()>,
    ) -> Result<(), String> {
        let closing = growing.clone();
        let _close = OnDrop(move || closing.close());
        let open = move |growing: &Arc<Growing>, seekable| {
            open(GrowingReader::new(growing.clone(), seekable), hint.as_deref())
        };
        let ctrl = self.out.ctrl.clone();
        let work = move |tell: &Tell, out: Output| {
            let touched = growing.clone();
            let keepalive: Touch = Box::new(move || touched.touch());
            // Some files keep their index at the end and need all of it first.
            let first = match open(&growing, false) {
                Ok(first) => first,
                Err(_) if ctrl.stopped.load(Ordering::Relaxed) => return Ok(Ended::Done),
                Err(_) => open(&growing, true)?,
            };
            tell.file(&first);
            let seeking = Seeking::Reopen { open: Box::new(move || open(&growing, true)) };
            run_decode(first, seeking, 0, Some(keepalive), out)
        };
        self.decode_fed(feed, work).await.map(|_| ())
    }

    async fn web(&self, url: &str) -> Result<(), String> {
        let mut answer = self.shared.web.open(url).await?;
        let content_type = answer.content_type.clone();
        let name = answer.file_name().to_string();
        let kind = classify(answer.body.head().await?, content_type.as_deref(), &name);
        let Kind::Audio(container) = kind else {
            return Err(format!("the link leads to something that is not audio: {kind:?}"));
        };
        let hint = container.map(str::to_string).or_else(|| type_hint(content_type.as_deref())).or_else(|| extension(&name));
        match answer.shape {
            Shape::Live => self.live(url, answer, hint).await,
            Shape::Ranges { total } => self.ranges(self.shared.web.ranges(&answer, total), total, hint).await,
            Shape::Whole { total: Some(total) } if total > 0 && total <= FULL_DOWNLOAD_MAX => {
                let path = temp_path();
                if let Some(folder) = path.parent() {
                    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
                }
                let growing = Growing::new(path, total);
                let feed = save(answer.body, growing.clone());
                self.growing(growing, hint, feed).await
            }
            Shape::Whole { .. } => {
                self.seekable.store(false, Ordering::Relaxed);
                self.pipe(answer.body, hint, Seeking::Native { priming: 0 }, None).await.map(|_| ())
            }
        }
    }

    async fn ranges(&self, source: WebRanges, total: u64, hint: Option<String>) -> Result<(), String> {
        if total > MAX_FILE {
            return Err("the file is too large".into());
        }
        let store = BlockStore::create(&temp_path(), total, Coverage::for_size(total)).map_err(|e| e.to_string())?;
        let closing = store.clone();
        let _close = OnDrop(move || closing.close());
        spawn_workers(store.clone(), Arc::new(source), WORKERS);
        self.decode(move |tell, out| {
            let touched = store.clone();
            let keepalive: Touch = Box::new(move || touched.touch());
            let first = open(StoreReader::new(store, 0), hint.as_deref())?;
            tell.file(&first);
            run_decode(first, Seeking::Native { priming: 0 }, 0, Some(keepalive), out)
        })
        .await
        .map(|_| ())
    }

    /// Decode a stream as it arrives, without keeping it.
    async fn pipe(&self, body: Body, hint: Option<String>, seeking: Seeking, station: Option<Tell>) -> Decoded {
        let (tx, rx) = mpsc::channel(PIPE);
        let live = station.is_some();
        let feed = pump(body, tx, station);
        self.decode_fed(feed, move |tell, out| {
            let first = open(PipeReader { rx, piece: Vec::new(), pos: 0 }, hint.as_deref())?;
            if !live {
                tell.file(&first);
            }
            run_decode(first, seeking, 0, None, out)
        })
        .await
    }

    /// Play a station until stopped, opening it again whenever it drops.
    async fn live(&self, url: &str, first: Answer, hint: Option<String>) -> Result<(), String> {
        self.seekable.store(false, Ordering::Relaxed);
        self.tell().send(TrackInfo { live: true, ..Default::default() });
        let mut next = Some(first);
        let mut failures = 0;
        loop {
            let opened = Instant::now();
            let answer = match next.take() {
                Some(answer) => Ok(answer),
                None => self.shared.web.open(url).await,
            };
            let result = match answer {
                Ok(answer) => self.pipe(answer.body, hint.clone(), Seeking::Live, Some(self.tell())).await,
                Err(e) => Err(e),
            };
            if self.out.ctrl.stopped.load(Ordering::Relaxed) {
                return Ok(());
            }
            let why = match result {
                Ok(Ended::Resumed) => {
                    failures = 0;
                    continue;
                }
                Ok(Ended::Done) => "the stream ended".to_string(),
                Err(e) => e,
            };
            if opened.elapsed() > STEADY {
                failures = 0;
            }
            let Some(&wait) = RETRIES.get(failures) else { return Err(why) };
            failures += 1;
            tracing::warn!("Radio dropped ({why}); opening it again in {wait}s");
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
    }
}

/// Reports what was learned about the track being played.
#[derive(Clone)]
struct Tell {
    cmd_tx: UnboundedSender<BotCommand>,
    generation: u64,
}

impl Tell {
    fn send(&self, info: TrackInfo) {
        let _ = self.cmd_tx.send(BotCommand::TrackInfo { generation: self.generation, info });
    }

    fn file(&self, decoding: &Decoding) {
        self.send(TrackInfo {
            title: decoding.title.clone(),
            duration_ms: decoding.duration_ms,
            ..Default::default()
        });
    }
}

/// Write a download to disk behind the reader that plays it.
async fn save(mut body: Body, growing: Arc<Growing>) {
    let saved = async {
        let mut file = std::fs::File::create(growing.path()).map_err(|e| e.to_string())?;
        while let Some(data) = body.chunk().await? {
            io::Write::write_all(&mut file, &data).map_err(|e| e.to_string())?;
        }
        Ok::<(), String>(())
    };
    match saved.await {
        Ok(()) => growing.finish(),
        Err(why) => growing.fail(why),
    }
}

async fn pump(mut body: Body, tx: mpsc::Sender<Result<Vec<u8>, String>>, station: Option<Tell>) {
    loop {
        let piece = match body.chunk().await {
            Ok(Some(data)) => Ok(data),
            Ok(None) => return,
            Err(e) => Err(e),
        };
        if let (Some(tell), Some(song)) = (&station, body.take_song()) {
            tell.send(TrackInfo { song: Some(song), live: true, ..Default::default() });
        }
        let failed = piece.is_err();
        if tx.send(piece).await.is_err() || failed {
            return;
        }
    }
}

struct PipeReader {
    rx: mpsc::Receiver<Result<Vec<u8>, String>>,
    piece: Vec<u8>,
    pos: usize,
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.piece.len() {
            match self.rx.blocking_recv() {
                Some(Ok(piece)) => (self.piece, self.pos) = (piece, 0),
                Some(Err(why)) => return Err(io::Error::other(why)),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.piece.len() - self.pos);
        buf[..n].copy_from_slice(&self.piece[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Seek for PipeReader {
    fn seek(&mut self, _to: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "a stream is read in order"))
    }
}

impl MediaSource for PipeReader {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::state::PlayerState;
    use crate::files::channel::MockFileServer;
    use crate::files::web::tests::{http, ranged, serve};
    use crate::track::Track;
    use rstest::rstest;
    use teamtalk::types::{ChannelId, FileTransfer, FileTransferStatus, TransferId};

    struct Rig {
        player: FilePlayer,
        commands: mpsc::UnboundedReceiver<BotCommand>,
        audio: crossbeam_channel::Receiver<Vec<i16>>,
        channel: Arc<ChannelFiles>,
    }

    fn rig(server: MockFileServer, room: usize) -> Rig {
        let (audio_tx, audio) = crossbeam_channel::bounded(room);
        let (cmd_tx, commands) = mpsc::unbounded_channel();
        let channel = ChannelFiles::new(Arc::new(server));
        let state: SharedState = Arc::new(Mutex::new(PlayerState::new()));
        let player =
            FilePlayer::new(WebClient::for_test(), channel.clone(), true, cmd_tx, audio_tx, state, Arc::default());
        Rig { player, commands, audio, channel }
    }

    impl Rig {
        /// Everything learned about the track, and how it ended.
        async fn finish(&mut self) -> (Vec<TrackInfo>, Option<String>) {
            let mut infos = Vec::new();
            loop {
                let next = tokio::time::timeout(Duration::from_secs(20), self.commands.recv());
                match next.await.expect("the track ends").expect("the player is alive") {
                    BotCommand::TrackInfo { info, .. } => infos.push(info),
                    BotCommand::TrackEnded { service, error, .. } => {
                        assert_eq!(service, crate::services::Service::File);
                        return (infos, error);
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        }

        /// Milliseconds and loudest sample of what was played.
        fn heard(&self) -> (usize, i16) {
            let samples: Vec<i16> = self.audio.try_iter().flatten().collect();
            (samples.len() * 1000 / 88_200, samples.iter().map(|s| s.saturating_abs()).max().unwrap_or(0))
        }
    }

    fn assert_a_second_of_tone((ms, peak): (usize, i16)) {
        assert!((900..1200).contains(&ms) && peak > 2000, "{ms}ms, peak {peak}");
    }

    const MP3: &[u8] = include_bytes!("testdata/tone.mp3");
    const MPEG2_AAC: &[u8] = include_bytes!("testdata/mpeg2.aac");
    const M4A: &[u8] = include_bytes!("testdata/tone.m4a");

    #[rstest]
    #[case("tone.mp3", MP3)]
    #[case("tone.flac", include_bytes!("testdata/tone.flac"))]
    #[case("tone.wav", include_bytes!("testdata/tone.wav"))]
    #[case("tone.ogg", include_bytes!("testdata/tone.ogg"))]
    #[case("tone.opus", include_bytes!("testdata/tone.opus"))]
    #[case("tone.aac", include_bytes!("testdata/tone.aac"))]
    #[case("tone.aac", MPEG2_AAC)]
    #[case("tone.m4a", M4A)]
    #[case("tone.aiff", include_bytes!("testdata/tone.aiff"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn every_format_plays_from_disk_and_while_downloading(#[case] name: &str, #[case] data: &'static [u8]) {
        let dir = std::env::temp_dir().join(format!("ttspotify-player-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, data).unwrap();
        let mut rig = rig(MockFileServer::new(), 4096);
        rig.player.load(&FileRef::Local(path).to_uri());
        assert_eq!(rig.finish().await.1, None, "from disk");
        assert_a_second_of_tone(rig.heard());

        let base = serve(move |request| ranged(request, data));
        rig.player.load(&format!("{base}/{name}"));
        assert_eq!(rig.finish().await.1, None, "in ranges");
        assert_a_second_of_tone(rig.heard());

        // No ranges: written to a temporary file behind the decoder.
        let base = serve(move |_| http("200 OK", &[&format!("content-length: {}", data.len())], data));
        rig.player.load(&format!("{base}/{name}"));
        assert_eq!(rig.finish().await.1, None, "while downloading");
        assert_a_second_of_tone(rig.heard());

        // No length either: decoded as it arrives. An index at the end cannot be reached.
        if name != "tone.m4a" {
            let base = serve(move |_| http("200 OK", &[], data));
            rig.player.load(&format!("{base}/{name}"));
            assert_eq!(rig.finish().await.1, None, "as a stream");
            assert_a_second_of_tone(rig.heard());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_in_ranges_plays_and_names_itself() {
        let base = serve(|request| ranged(request, MP3));
        let mut rig = rig(MockFileServer::new(), 4096);
        rig.player.load(&format!("{base}/x.mp3"));
        let (infos, error) = rig.finish().await;
        assert_eq!((infos[0].title.as_deref(), error), (Some("Tester - Tone"), None));
        assert!((900..1200).contains(&infos[0].duration_ms));
        assert_a_second_of_tone(rig.heard());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_absurd_claimed_length_fails_the_track() {
        let base = serve(|_| {
            let range = format!("content-range: bytes 0-{}/{}", MP3.len() - 1, i64::MAX);
            http("206 Partial Content", &[&range], MP3)
        });
        let mut rig = rig(MockFileServer::new(), 16);
        rig.player.load(&format!("{base}/x.mp3"));
        assert_eq!(rig.finish().await.1.as_deref(), Some("the file is too large"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_channel_file_starts_before_it_has_arrived_and_is_deleted_after() {
        let mut server = MockFileServer::new();
        server.expect_list().returning(|_| vec![("tone.mp3".into(), 7, MP3.len() as i64)]);
        let (path_tx, path_rx) = crossbeam_channel::bounded(1);
        server.expect_request().returning(move |_, _, path| {
            path_tx.send(path.to_string()).unwrap();
            3
        });
        server.expect_cancel().return_const(());
        let mut rig = rig(server, 4096);
        rig.player.load("ttfile:1:7:tone.mp3");
        let path = path_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let send = |status| {
            rig.channel.on_transfer(&FileTransfer::new(status, TransferId(1), ChannelId(1), &path, "tone.mp3", 0, 0, true));
        };
        send(FileTransferStatus::Active);
        let (early, late) = MP3.split_at(MP3.len() / 2);
        let mut file = std::fs::File::create(&path).unwrap();
        io::Write::write_all(&mut file, early).unwrap();
        let first = rig.audio.recv_timeout(Duration::from_secs(5)).expect("sound from half a file");
        io::Write::write_all(&mut file, late).unwrap();
        drop(file);
        send(FileTransferStatus::Finished);
        assert_eq!(rig.finish().await.1, None);
        assert!(rig.heard().0 + first.len() * 1000 / 88_200 > 900);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seek_while_downloading_moves_on() {
        let base = serve(|_| http("200 OK", &[&format!("content-length: {}", MP3.len())], MP3));
        // Room for one frame, so the seek comes before the end.
        let mut rig = rig(MockFileServer::new(), 1);
        rig.player.load(&format!("{base}/x.mp3"));
        rig.audio.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(rig.player.seek(800));
        let audio = rig.audio.clone();
        let rest = tokio::task::spawn_blocking(move || {
            let mut samples = 0;
            while let Ok(frame) = audio.recv_timeout(Duration::from_secs(1)) {
                samples += frame.len();
            }
            samples * 1000 / 88_200
        });
        assert_eq!(rig.finish().await.1, None);
        let rest = rest.await.unwrap();
        assert!((100..450).contains(&rest), "{rest}ms after the seek");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn radio_reports_its_songs_and_comes_back_after_a_drop() {
        let hits = Arc::new(AtomicU32::new(0));
        let counted = hits.clone();
        let base = serve(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
            let (first, rest) = MP3.split_at(1000);
            let mut title = b"StreamTitle='A - B';".to_vec();
            title.resize(32, 0);
            let mut body = [first, &[2], &title, rest].concat();
            body.truncate(1000 + 33 + 1000);
            http("200 OK", &["icy-name: R", "icy-metaint: 1000", "content-type: audio/mpeg"], &body)
        });
        let mut rig = rig(MockFileServer::new(), 4096);
        rig.player.load(&base);
        assert!(rig.commands.recv().await.is_some());
        assert!(!rig.player.seek(1000), "live audio has no positions");
        let deadline = Instant::now() + Duration::from_secs(10);
        while hits.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(hits.load(Ordering::Relaxed) >= 2, "opened again");
        let mut songs = Vec::new();
        while let Ok(BotCommand::TrackInfo { info, .. }) = rig.commands.try_recv() {
            songs.extend(info.song);
        }
        assert_eq!(songs.first().map(String::as_str), Some("A - B"));
        rig.player.stop();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_path_does_not_play_when_that_is_off() {
        let path = std::env::temp_dir().join(format!("ttspotify-off-{}.mp3", std::process::id()));
        std::fs::write(&path, MP3).unwrap();
        let mut rig = rig(MockFileServer::new(), 4096);
        Arc::get_mut(&mut rig.player.shared).unwrap().local_files = false;
        rig.player.load(&FileRef::Local(path).to_uri());
        assert!(rig.finish().await.1.unwrap().contains("turned off"));
    }

    #[test]
    fn a_song_title_changes_the_name_but_not_what_a_favorite_keeps() {
        let mut state = PlayerState::new();
        let track = super::super::types::FileTrack::new(&FileRef::Web("http://r.example/x".into()), "My Radio");
        state.enqueue_next(crate::bot::queue::QueueEntry {
            track: Track::File(track),
            requester: String::new(),
            allow_recommend: true,
            context: None,
            start_ms: None,
        });
        assert!(!state.current().unwrap().allow_recommend, "a link seeds no radio");
        let song = |s: &str| TrackInfo { song: Some(s.into()), live: true, ..Default::default() };
        assert_eq!(state.update_current_file(song("A - B")).as_deref(), Some("My Radio: A - B"));
        assert_eq!(state.update_current_file(song("A - B")), None);
        assert!(state.is_live());
    }

    /// `TTSPOTIFY_URLS`: links separated by spaces. Plays ten seconds of each.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "opens links on the internet"]
    async fn real_links_play() {
        let links = std::env::var("TTSPOTIFY_URLS").unwrap_or_default();
        let jobs = links.split_whitespace().map(|link| async move {
            let web = WebClient::new().unwrap();
            let started = Instant::now();
            let found = match crate::files::resolve::resolve(link, &web, false).await {
                Ok(found) => found,
                Err(e) => return format!("{link}: {e:?}"),
            };
            let opened = started.elapsed().as_millis();
            let (audio_tx, audio) = crossbeam_channel::bounded(8);
            let (cmd_tx, mut commands) = mpsc::unbounded_channel();
            let channel = ChannelFiles::new(Arc::new(MockFileServer::new()));
            let state: SharedState = Arc::new(Mutex::new(PlayerState::new()));
            let player = FilePlayer::new(web, channel, false, cmd_tx, audio_tx, state, Arc::default());
            let loading = Instant::now();
            player.load(&found.tracks[0].uri);
            let heard = tokio::task::spawn_blocking(move || {
                let (mut first, mut samples, mut peak) = (None, 0usize, 0i16);
                while samples < 882_000 && loading.elapsed() < Duration::from_secs(25) {
                    let Ok(frame) = audio.recv_timeout(Duration::from_secs(1)) else { continue };
                    first.get_or_insert(loading.elapsed().as_millis());
                    samples += frame.len();
                    peak = peak.max(frame.iter().map(|s| s.saturating_abs()).max().unwrap_or(0));
                }
                format!("first sound {first:?}ms, {}ms heard, peak {peak}", samples * 10 / 882)
            })
            .await
            .unwrap();
            player.stop();
            let mut told = Vec::new();
            while let Ok(command) = commands.try_recv() {
                told.push(format!("{command:?}"));
            }
            format!("{link}: {} track(s), {:?}, opened {opened}ms, {heard}\n    {}", found.tracks.len(), found.tracks[0], told.join("\n    "))
        });
        for line in futures_util::future::join_all(jobs).await {
            println!("{line}");
        }
    }
}
