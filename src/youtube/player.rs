//! YouTube audio player: the sidecar finds a track's address, `ranged` fetches
//! the file in blocks, and a blocking worker decodes it, resamples to 44.1k
//! stereo and feeds the audio pipeline.
//!
//! Indexed files play fragment by fragment, so starting or seeking anywhere
//! needs only the block holding that point. Cached files and files without an
//! index are decoded as one seekable file.

use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::audio::decode::{open_decoding, run_decode, Output, Seeking, Touch, TrackControl};
use crate::bot::commands::BotCommand;
use crate::bot::state::SharedState;
use crate::player::MediaPlayer;
use crate::youtube::metadata::YouTubeMetadata;
use crate::youtube::mp4::{self, Layout, LayoutError};
use crate::youtube::ranged::{
    self, BlockStore, Coverage, HttpSource, RangeSource, Renewer, SegmentReader, StoreReader,
};
use crate::youtube::sidecar::{self, StreamInfo};

/// The sidecar normally answers in about a second.
const SIDECAR_TIMEOUT: Duration = Duration::from_secs(60);

/// A track-end signal from an older load than the current one.
fn generation_is_stale(signal_gen: u64, current_gen: u64) -> bool {
    signal_gen != current_gen
}

pub struct YouTubePlayer {
    audio_tx: Sender<Vec<i16>>,
    metadata: Arc<YouTubeMetadata>,
    http: reqwest::Client,
    cmd_tx: UnboundedSender<BotCommand>,
    state: SharedState,
    /// Milliseconds the pipeline has injected since its last reset; position
    /// is the last seek target plus this.
    pipeline_pos_ms: Arc<AtomicU32>,
    #[allow(clippy::type_complexity)]
    current: Arc<Mutex<Option<(JoinHandle<()>, Arc<TrackControl>)>>>,
    /// Bumped on every load and stop, so a stale end-of-track is recognised.
    generation: Arc<AtomicU64>,
}

impl YouTubePlayer {
    pub fn new(
        audio_tx: Sender<Vec<i16>>,
        metadata: Arc<YouTubeMetadata>,
        cmd_tx: UnboundedSender<BotCommand>,
        state: SharedState,
        pipeline_pos_ms: Arc<AtomicU32>,
    ) -> Self {
        let http = crate::net::stall_bounded_client_ipv4().unwrap_or_else(|e| {
            tracing::warn!("YouTube: HTTP client setup failed ({e}); using defaults");
            reqwest::Client::new()
        });
        Self {
            audio_tx,
            metadata,
            http,
            cmd_tx,
            state,
            pipeline_pos_ms,
            current: Arc::new(Mutex::new(None)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    fn spawn_track(&self, video_id: &str) {
        self.abort_current();
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;

        let metadata = self.metadata.clone();
        let http = self.http.clone();
        let cmd_tx = self.cmd_tx.clone();
        let video_id = video_id.to_string();
        let ctrl = Arc::new(TrackControl::default());
        let out = Output {
            audio_tx: self.audio_tx.clone(),
            ctrl: ctrl.clone(),
            state: self.state.clone(),
            pipeline_pos_ms: self.pipeline_pos_ms.clone(),
        };

        let handle = tokio::spawn(async move {
            let error = match play_track(video_id.clone(), metadata, http, out)
            .await
            {
                Ok(()) => None,
                Err(e) => {
                    tracing::error!("YouTube playback failed (video_id={video_id}): {e}");
                    Some(e)
                }
            };
            let _ = cmd_tx.send(BotCommand::TrackEnded { service: crate::services::Service::YouTube, generation, error });
        });

        *self.current.lock() = Some((handle, ctrl));
    }

    pub fn is_stale_generation(&self, signal_gen: u64) -> bool {
        generation_is_stale(signal_gen, self.current_generation())
    }

    fn abort_current(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        let mut cur = self.current.lock();
        if let Some((handle, ctrl)) = cur.take() {
            ctrl.stopped.store(true, Ordering::Relaxed);
            handle.abort();
        }
    }
}

impl Drop for YouTubePlayer {
    fn drop(&mut self) {
        // Shutdown paths never call stop; the running track must not outlive the player.
        self.abort_current();
    }
}

impl MediaPlayer for YouTubePlayer {
    fn load(&self, video_id: &str) {
        self.spawn_track(video_id);
    }

    fn play(&self) {
        if let Some((_, ctrl)) = self.current.lock().as_ref() {
            ctrl.paused.store(false, Ordering::Relaxed);
        }
    }

    fn pause(&self) {
        if let Some((_, ctrl)) = self.current.lock().as_ref() {
            ctrl.paused.store(true, Ordering::Relaxed);
        }
    }

    fn stop(&self) {
        self.abort_current();
    }

    fn seek(&self, position_ms: u32) -> bool {
        // A finished track keeps a dead control until the next load: report the
        // seek unaccepted so the runner does not flush the buffered tail.
        match self.current.lock().as_ref() {
            Some((_, ctrl)) if !ctrl.stopped.load(Ordering::Relaxed) => {
                tracing::debug!("YouTube seek requested to {position_ms}ms");
                ctrl.seek_to_ms.store(position_ms, Ordering::Relaxed);
                ctrl.seek_requested.store(true, Ordering::Relaxed);
                true
            }
            _ => {
                tracing::debug!("YouTube seek ignored: no live track");
                false
            }
        }
    }

    fn preload(&self, _video_id: &str) {}
}

fn read_all(mut from: impl Read) -> String {
    let mut out = String::new();
    let _ = from.read_to_string(&mut out);
    out
}

/// Ask the sidecar where the track's audio is. Blocking. `Ok(None)` when
/// `stop` was set while waiting.
fn resolve_stream(
    metadata: &YouTubeMetadata,
    video_id: &str,
    stop: Option<&AtomicBool>,
) -> Result<Option<StreamInfo>, String> {
    let outcome = run_sidecar(metadata, video_id, stop);
    metadata.note_sidecar_outcome(&outcome);
    outcome
}

fn run_sidecar(
    metadata: &YouTubeMetadata,
    video_id: &str,
    stop: Option<&AtomicBool>,
) -> Result<Option<StreamInfo>, String> {
    let mut child = metadata
        .spawn_sidecar(video_id)
        .map_err(|e| format!("sidecar spawn: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "sidecar stdout was not piped".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "sidecar stderr was not piped".to_string())?;
    // A child blocked on a full pipe never exits, so drain both while waiting.
    let out = std::thread::spawn(move || read_all(stdout));
    let err = std::thread::spawn(move || read_all(stderr));

    let started = Instant::now();
    let status = loop {
        if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out.join();
            let _ = err.join();
            return Ok(None);
        }
        if started.elapsed() > SIDECAR_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out.join();
            let said = sidecar::complaint(&err.join().unwrap_or_default());
            return Err(if said.is_empty() {
                "the sidecar did not answer within a minute".to_string()
            } else {
                format!("the sidecar did not answer within a minute ({said})")
            });
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => {
                let _ = child.kill();
                return Err(format!("waiting for the sidecar: {e}"));
            }
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if !status.success() {
        let said = sidecar::complaint(&stderr);
        return Err(if said.is_empty() {
            format!("the sidecar failed ({status})")
        } else {
            said
        });
    }
    sidecar::parse_stream_info(&stdout).map(Some)
}

/// Closes the store however playback ends, including an aborted task, so its
/// readers wake and its workers stop.
struct CloseOnDrop(Arc<BlockStore>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The address expires during a long track; the sidecar gives a fresh one.
fn sidecar_renewer(metadata: Arc<YouTubeMetadata>, video_id: String, ctrl: Arc<TrackControl>) -> Renewer {
    Box::new(move || {
        let metadata = metadata.clone();
        let video_id = video_id.clone();
        // Watch the stop flag here too: spawn_blocking cannot be aborted,
        // so without it a stop leaves the sidecar running to its timeout.
        let ctrl = ctrl.clone();
        Box::pin(async move {
            let found = tokio::task::spawn_blocking(move || {
                resolve_stream(&metadata, &video_id, Some(&ctrl.stopped))
            })
            .await
            .map_err(|e| format!("sidecar worker join: {e}"))??;
            let info = found.ok_or_else(|| "the sidecar was stopped".to_string())?;
            Ok((info.url, info.content_length))
        })
    })
}

async fn play_track(
    video_id: String,
    metadata: Arc<YouTubeMetadata>,
    http: reqwest::Client,
    out: Output,
) -> Result<(), String> {
    let ctrl = out.ctrl.clone();
    if let Some(path) = crate::youtube::cache::cached(&video_id) {
        crate::youtube::cache::mark_played(&path);
        match std::fs::File::open(&path) {
            Ok(file) => {
                let decoded = {
                    let out = out.clone();
                    tokio::task::spawn_blocking(move || decode_file(file, out))
                        .await
                        .map_err(|e| format!("decode worker join: {e}"))?
                };
                match decoded {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        // A file that opens but will not decode is truncated or
                        // corrupt; kept, it fails the same way on every replay.
                        tracing::warn!(
                            "YouTube: cached {video_id} did not decode ({e}); refetching"
                        );
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("YouTube: cached {video_id} could not be opened ({e}); refetching");
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    if ctrl.stopped.load(Ordering::Relaxed) {
        return Ok(());
    }
    let found = {
        let metadata = metadata.clone();
        let video_id = video_id.clone();
        let ctrl = ctrl.clone();
        tokio::task::spawn_blocking(move || resolve_stream(&metadata, &video_id, Some(&ctrl.stopped)))
            .await
            .map_err(|e| format!("sidecar worker join: {e}"))??
    };
    let Some(info) = found else {
        return Ok(());
    };
    tracing::debug!(
        "YouTube: {video_id} is {} bytes, served to {}",
        info.content_length,
        info.client
    );
    if info.signed_in {
        tracing::info!("YouTube: {video_id} was refused without a sign-in and is played with the cookies file");
    }

    let part = crate::youtube::cache::partial_path(&video_id)
        .ok_or_else(|| format!("unusable video id {video_id}"))?;
    let coverage = Coverage::for_size(info.content_length);
    let store = BlockStore::create(&part, info.content_length, coverage)
        .map_err(|e| format!("create {}: {e}", part.display()))?;
    if coverage == Coverage::Full {
        if let Some(target) = crate::youtube::cache::track_path(&video_id) {
            store.publish_on_complete(target);
        }
    }
    let _close = CloseOnDrop(store.clone());

    let renewer = sidecar_renewer(metadata.clone(), video_id.clone(), ctrl.clone());
    let source: Arc<dyn RangeSource> =
        Arc::new(HttpSource::new(http, info.url, info.content_length, renewer));
    ranged::spawn_workers(store.clone(), source, ranged::WORKERS);

    tokio::task::spawn_blocking(move || decode_ranged(store, out))
        .await
        .map_err(|e| format!("decode worker join: {e}"))?
}

/// What the start of a file says about how to play it. Both carry the bytes read.
enum Head {
    Indexed(Layout, Vec<u8>),
    Unindexed(String, Vec<u8>),
}

fn read_head(store: &BlockStore) -> Result<Head, String> {
    let total = store.total();
    let mut head: Vec<u8> = Vec::new();
    let mut want = ranged::BLOCK.min(total);
    loop {
        while (head.len() as u64) < want {
            let mut buf = vec![0u8; (want - head.len() as u64) as usize];
            let n = store
                .read_at(head.len() as u64, &mut buf)
                .map_err(|e| format!("reading the header: {e}"))?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
        }
        match mp4::parse_layout(&head, total) {
            Ok(layout) => return Ok(Head::Indexed(layout, head)),
            Err(LayoutError::Unsupported(why)) => return Ok(Head::Unindexed(why, head)),
            Err(LayoutError::NeedMore(n)) if n > want && n <= total => want = n,
            Err(LayoutError::NeedMore(n)) => {
                let why = format!("the header wants {n} bytes of a {total}-byte file");
                return Ok(Head::Unindexed(why, head));
            }
        }
    }
}

/// Decode a cached file. Blocking.
fn decode_file(
    mut file: std::fs::File,
    out: Output,
) -> Result<(), String> {
    let mut head = Vec::new();
    (&mut file)
        .take(ranged::BLOCK)
        .read_to_end(&mut head)
        .map_err(|e| format!("reading the cached file: {e}"))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("reading the cached file: {e}"))?;
    let first = open_decoding(Box::new(file), Some("m4a"))?;
    let priming = mp4::priming_frames(&head, first.src_rate);
    run_decode(first, Seeking::Native { priming }, priming, None, out).map(|_| ())
}

/// Decode a track being fetched into `store`. Blocking.
fn decode_ranged(
    store: Arc<BlockStore>,
    out: Output,
) -> Result<(), String> {
    let ctrl = out.ctrl.clone();
    let stopped = |ctrl: &TrackControl| ctrl.stopped.load(Ordering::Relaxed);
    let head = match read_head(&store) {
        Ok(h) => h,
        Err(_) if stopped(&ctrl) => return Ok(()),
        Err(e) => return Err(e),
    };
    let keepalive: Option<Touch> = {
        let store = store.clone();
        Some(Box::new(move || store.touch()))
    };
    match head {
        Head::Indexed(layout, bytes) => {
            let init: Arc<[u8]> = Arc::from(&bytes[..layout.init_len as usize]);
            let reader = SegmentReader::new(init.clone(), store.clone(), layout.segments[0].offset);
            let first = match open_decoding(Box::new(reader), Some("m4a")) {
                Ok(d) => d,
                Err(_) if stopped(&ctrl) => return Ok(()),
                Err(e) => return Err(e),
            };
            // Starting is a seek to zero: it skips the priming.
            let skip_units = layout.locate(0).map(|(_, into)| into).unwrap_or(layout.priming);
            let start_skip = skip_units.saturating_mul(first.src_rate as u64) / layout.timescale as u64;
            let seeking = Seeking::Segments { layout, init, store };
            run_decode(first, seeking, start_skip, keepalive, out).map(|_| ())
        }
        Head::Unindexed(why, bytes) => {
            tracing::info!("YouTube: {why}; reading the track as one file");
            let first = match open_decoding(Box::new(StoreReader::new(store.clone(), 0)), Some("m4a")) {
                Ok(d) => d,
                Err(_) if stopped(&ctrl) => return Ok(()),
                Err(e) => return Err(e),
            };
            let priming = mp4::priming_frames(&bytes, first.src_rate);
            let seeking = Seeking::Native { priming };
            run_decode(first, seeking, priming, keepalive, out).map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::decode::{drop_leading, extend_planar};
    use symphonia::core::io::MediaSource;

    #[test]
    fn generation_matches_are_fresh_mismatches_are_stale() {
        assert!(!generation_is_stale(5, 5));
        assert!(generation_is_stale(4, 5));
        assert!(generation_is_stale(6, 5));
    }

    fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    /// ftyp, a moov of `moov_len` bytes, an index of `count` fragments of
    /// `size` bytes, then the fragments.
    fn indexed_file(moov_len: usize, count: usize, size: u32) -> Vec<u8> {
        let mut file = bx(b"ftyp", b"dash");
        file.extend(bx(b"moov", &vec![0; moov_len]));
        let mut p = vec![0, 0, 0, 0];
        p.extend_from_slice(&1u32.to_be_bytes());
        p.extend_from_slice(&44_100u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(&(count as u16).to_be_bytes());
        for _ in 0..count {
            p.extend_from_slice(&size.to_be_bytes());
            p.extend_from_slice(&441_000u32.to_be_bytes());
            p.extend_from_slice(&0u32.to_be_bytes());
        }
        file.extend(bx(b"sidx", &p));
        file.extend(std::iter::repeat_n(0u8, count * size as usize));
        file
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ttspotify_player_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_indexed_file_is_played_by_fragment() {
        let dir = scratch("head_indexed");
        let file = indexed_file(16, 3, 5000);
        let store = BlockStore::filled_for_test(&dir.join("t.part"), &file);
        match read_head(&store).unwrap() {
            Head::Indexed(layout, bytes) => {
                assert_eq!(layout.segments.len(), 3);
                assert!(bytes.len() as u64 >= layout.init_len);
            }
            Head::Unindexed(why, _) => panic!("expected an index: {why}"),
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_header_running_past_the_first_block_is_still_read() {
        // An index alone cannot outgrow a block (16-bit entry count), but a large moov can push it past.
        let dir = scratch("head_big");
        let file = indexed_file(900_000, 20_000, 1);
        assert!(file.len() - 20_000 > ranged::BLOCK as usize);
        let store = BlockStore::filled_for_test(&dir.join("t.part"), &file);
        match read_head(&store).unwrap() {
            Head::Indexed(layout, _) => assert_eq!(layout.segments.len(), 20_000),
            Head::Unindexed(why, _) => panic!("expected an index: {why}"),
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_without_an_index_is_played_whole() {
        let dir = scratch("head_plain");
        let mut file = bx(b"ftyp", b"M4A ");
        file.extend(bx(b"moov", &[0; 16]));
        file.extend(bx(b"mdat", &[0; 4000]));
        let store = BlockStore::filled_for_test(&dir.join("t.part"), &file);
        assert!(matches!(read_head(&store).unwrap(), Head::Unindexed(..)));
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn live_metadata() -> Option<Arc<YouTubeMetadata>> {
        crate::youtube::metadata::for_tests().map(Arc::new)
    }

    fn live_store(dir: &std::path::Path, info: &StreamInfo, coverage: Coverage) -> Arc<BlockStore> {
        let store = BlockStore::create(&dir.join("t.part"), info.content_length, coverage).unwrap();
        let renewer: Renewer = Box::new(|| Box::pin(async { Err("no renewal in this test".to_string()) }));
        let source: Arc<dyn RangeSource> = Arc::new(HttpSource::new(
            reqwest::Client::new(),
            info.url.clone(),
            info.content_length,
            renewer,
        ));
        ranged::spawn_workers(store.clone(), source, ranged::WORKERS);
        store
    }

    /// `count` frames of the left channel, after discarding `skip`.
    fn decode_frames(source: Box<dyn MediaSource>, skip: u64, count: usize) -> Vec<f32> {
        let mut dec = open_decoding(source, Some("m4a")).expect("open");
        let (mut l, mut r) = (Vec::new(), Vec::new());
        let mut skip = skip;
        while l.len() < count {
            let packet = match dec.format.next_packet() {
                Ok(p) => p,
                Err(_) => break,
            };
            if packet.track_id() != dec.track_id {
                continue;
            }
            let before = l.len();
            let decoded = dec.decoder.decode(&packet).expect("decode");
            extend_planar(&decoded, &mut l, &mut r);
            skip = drop_leading(&mut l, &mut r, before, skip);
        }
        l.truncate(count);
        l
    }

    async fn live_stream(meta: &Arc<YouTubeMetadata>, id: &'static str) -> StreamInfo {
        let m = meta.clone();
        tokio::task::spawn_blocking(move || resolve_stream(&m, id, None))
            .await
            .unwrap()
            .expect("the sidecar found no stream")
            .expect("not stopped")
    }

    /// Jumping to a fragment gives the same audio the whole file gives at that
    /// moment. `cargo test --lib -- --ignored a_fragment_decodes --nocapture`
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "hits the network and needs Deno"]
    async fn a_fragment_decodes_to_the_same_audio_as_the_whole_file() {
        let Some(meta) = live_metadata() else {
            println!("skipped: no Deno found");
            return;
        };
        // A "- Topic" upload: its header declares encoder priming.
        let info = live_stream(&meta, "5oWyMakvQew").await;
        let dir = scratch("live_same_audio");
        let store = live_store(&dir, &info, Coverage::Full);
        let reader_store = store.clone();
        let worst = tokio::task::spawn_blocking(move || {
            let Head::Indexed(layout, head) = read_head(&reader_store).unwrap() else {
                panic!("expected an index");
            };
            assert!(layout.priming > 0, "this track was chosen for its priming");
            let init: Arc<[u8]> = Arc::from(&head[..layout.init_len as usize]);
            let later = layout.units_to_ms(layout.segments[4].start) + 3_000;
            let mut worst = 0.0f32;
            for ms in [3_000u64, later] {
                let (index, into) = layout.locate(ms).unwrap();
                // The whole-file decode includes the priming.
                let target_frame = (layout.ms_to_units(ms) + layout.priming) as usize;
                let count = 44_100;
                let whole = decode_frames(Box::new(StoreReader::new(reader_store.clone(), 0)), 0, target_frame + count);
                let fragment = layout.segments[index];
                let jumped = decode_frames(
                    Box::new(SegmentReader::new(init.clone(), reader_store.clone(), fragment.offset)),
                    into,
                    count,
                );
                assert_eq!(jumped.len(), count);
                let diff = whole[target_frame..]
                    .iter()
                    .zip(&jumped)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0f32, f32::max);
                println!("{ms}ms: fragment {index}, largest difference {diff}");
                worst = worst.max(diff);
            }
            worst
        })
        .await
        .unwrap();
        assert!(worst < 1e-3, "jumping to a fragment gave different audio (largest difference {worst})");
        store.close();
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "hits the network and needs Deno"]
    async fn a_seek_an_hour_in_fetches_only_that_part() {
        let Some(meta) = live_metadata() else {
            println!("skipped: no Deno found");
            return;
        };
        let info = live_stream(&meta, "HSOtku1j600").await;
        let dir = scratch("live_hour_in");
        let store = live_store(&dir, &info, Coverage::Window(2));
        let reader_store = store.clone();
        let started = Instant::now();
        let frames = tokio::task::spawn_blocking(move || {
            let Head::Indexed(layout, head) = read_head(&reader_store).unwrap() else {
                panic!("expected an index");
            };
            let init: Arc<[u8]> = Arc::from(&head[..layout.init_len as usize]);
            let (index, into) = layout.locate(3_600_000).expect("an hour is inside a two-hour video");
            let fragment = layout.segments[index];
            reader_store.set_playhead((fragment.offset / ranged::BLOCK) as usize);
            decode_frames(Box::new(SegmentReader::new(init, reader_store.clone(), fragment.offset)), into, 44_100)
        })
        .await
        .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(frames.len(), 44_100);
        let blocks = ranged::block_count(info.content_length);
        let fetched = (0..blocks).filter(|&b| store.has_block(b)).count();
        println!("one second at 1:00:00 after {elapsed:?}, {fetched} of {blocks} blocks fetched");
        assert!(fetched <= 8, "fetched {fetched} blocks to play one second an hour in");
        store.close();
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "hits the network and needs Deno"]
    async fn the_player_seeks_forward_and_back_while_downloading() {
        let Some(meta) = live_metadata() else {
            println!("skipped: no Deno found");
            return;
        };
        let (audio_tx, audio_rx) = crossbeam_channel::bounded::<Vec<i16>>(256);
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let state: SharedState = Arc::new(Mutex::new(crate::bot::state::PlayerState::new()));
        let pipeline_pos = Arc::new(AtomicU32::new(0));
        let received = Arc::new(AtomicU64::new(0));
        let drain_count = received.clone();
        std::thread::spawn(move || {
            while let Ok(frame) = audio_rx.recv() {
                drain_count.fetch_add(frame.len() as u64, Ordering::Relaxed);
            }
        });
        let player = YouTubePlayer::new(audio_tx, meta, cmd_tx, state.clone(), pipeline_pos);

        async fn until(what: &str, mut done: impl FnMut() -> bool) -> Duration {
            let started = Instant::now();
            while !done() {
                assert!(started.elapsed() < Duration::from_secs(60), "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            started.elapsed()
        }

        let started = Instant::now();
        player.load("HSOtku1j600");
        until("audio", || received.load(Ordering::Relaxed) > 0).await;
        println!("first audio after {:?}", started.elapsed());

        for target in [3_600_000u32, 600_000] {
            assert!(player.seek(target));
            let took = until("the seek to land", || state.lock().position_ms == target).await;
            let at = received.load(Ordering::Relaxed);
            until("audio after the seek", || received.load(Ordering::Relaxed) > at + 88_200).await;
            println!("seek to {target}ms landed after {took:?}");
        }
        player.stop();
    }

    /// A stand-in for Deno: `windows` is a batch body, `unix` a shell body.
    fn fake_runtime(dir: &std::path::Path, windows: &str, unix: &str) -> Arc<YouTubeMetadata> {
        let deno = if cfg!(windows) { dir.join("deno.cmd") } else { dir.join("deno") };
        std::fs::write(&deno, if cfg!(windows) { windows } else { unix }).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&deno, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Arc::new(crate::youtube::metadata::with_runtime(deno, dir.join("lib")))
    }

    /// Writes `started` beside itself, then runs until killed.
    fn hanging_runtime(dir: &std::path::Path) -> Arc<YouTubeMetadata> {
        fake_runtime(
            dir,
            "@echo off\r\necho started> \"%~dp0started\"\r\n:spin\r\ngoto spin\r\n",
            "#!/bin/sh\ntouch \"$(dirname \"$0\")/started\"\nexec sleep 60\n",
        )
    }

    #[test]
    fn a_sidecar_that_prints_junk_is_an_error() {
        let dir = scratch("sidecar_junk");
        let meta = fake_runtime(&dir, "@echo off\r\necho this is not json\r\n", "#!/bin/sh\necho 'this is not json'\n");
        let err = resolve_stream(&meta, "dQw4w9WgXcQ", None).unwrap_err();
        assert!(err.contains("not valid"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sidecar_that_prints_nothing_is_an_error() {
        let dir = scratch("sidecar_silent");
        let meta = fake_runtime(&dir, "@echo off\r\nexit /b 0\r\n", "#!/bin/sh\nexit 0\n");
        let err = resolve_stream(&meta, "dQw4w9WgXcQ", None).unwrap_err();
        assert!(err.contains("no stream info"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_sidecar_reports_what_it_said() {
        let dir = scratch("sidecar_fails");
        let meta = fake_runtime(
            &dir,
            "@echo off\r\necho {\"client\":\"X\",\"url\":\"https://a\",\"contentLength\":5}\r\necho [sidecar] all clients failed: VISIONOS refused 1>&2\r\nexit /b 3\r\n",
            "#!/bin/sh\necho '{\"client\":\"X\",\"url\":\"https://a\",\"contentLength\":5}'\necho '[sidecar] all clients failed: VISIONOS refused' >&2\nexit 3\n",
        );
        let err = resolve_stream(&meta, "dQw4w9WgXcQ", None).unwrap_err();
        assert_eq!(err, "all clients failed: VISIONOS refused");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_client_that_answered_is_hinted_next_time_and_forgotten_after_a_failure() {
        let dir = scratch("sidecar_hint");
        let meta = fake_runtime(
            &dir,
            "@echo off\r\necho %*> \"%~dp0args.txt\"\r\necho [%TTSPOTIFY_SIDECAR_HINT%]> \"%~dp0hint.txt\"\r\necho {\"client\":\"WEB_CREATOR\",\"url\":\"https://a\",\"contentLength\":5,\"signedIn\":true}\r\n",
            "#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/args.txt\"\necho \"[$TTSPOTIFY_SIDECAR_HINT]\" > \"$(dirname \"$0\")/hint.txt\"\necho '{\"client\":\"WEB_CREATOR\",\"url\":\"https://a\",\"contentLength\":5,\"signedIn\":true}'\n",
        );
        let said = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap().trim().to_string();

        resolve_stream(&meta, "dQw4w9WgXcQ", None).unwrap();
        assert_eq!(said("hint.txt"), "[]", "nothing has answered yet");
        assert!(said("args.txt").contains("--v8-flags=--max-semi-space-size=1,--lite-mode"), "{}", said("args.txt"));

        resolve_stream(&meta, "dQw4w9WgXcQ", None).unwrap();
        assert_eq!(said("hint.txt"), "[WEB_CREATOR:signed]");

        let deno = if cfg!(windows) { dir.join("deno.cmd") } else { dir.join("deno") };
        let failing = if cfg!(windows) { "@echo off\r\nexit /b 1\r\n" } else { "#!/bin/sh\nexit 1\n" };
        std::fs::write(&deno, failing).unwrap();
        assert!(resolve_stream(&meta, "dQw4w9WgXcQ", None).is_err());
        assert_eq!(meta.client_hint(), None, "a failed run must not keep steering the next one");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sidecar_that_fails_silently_names_its_exit() {
        let dir = scratch("sidecar_fails_silently");
        let meta = fake_runtime(&dir, "@echo off\r\nexit /b 3\r\n", "#!/bin/sh\nexit 3\n");
        let err = resolve_stream(&meta, "dQw4w9WgXcQ", None).unwrap_err();
        assert!(err.starts_with("the sidecar failed"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_runtime_is_an_error() {
        let dir = scratch("sidecar_no_runtime");
        let meta = crate::youtube::metadata::with_runtime(dir.join("no-such-deno"), dir.join("lib"));
        let err = resolve_stream(&meta, "dQw4w9WgXcQ", None).unwrap_err();
        assert!(err.starts_with("sidecar spawn"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for_file(path: &std::path::Path) {
        let started = Instant::now();
        while !path.exists() {
            assert!(started.elapsed() < Duration::from_secs(20), "{} never appeared", path.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_stop_kills_a_sidecar_that_is_still_working() {
        let dir = scratch("sidecar_stop");
        let meta = hanging_runtime(&dir);
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = {
            let (meta, stop) = (meta.clone(), stop.clone());
            std::thread::spawn(move || resolve_stream(&meta, "dQw4w9WgXcQ", Some(&stop)))
        };
        wait_for_file(&dir.join("started"));
        let stopped_at = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let found = waiting.join().unwrap();
        assert!(matches!(found, Ok(None)), "{found:?}");
        assert!(stopped_at.elapsed() < Duration::from_secs(5), "took {:?}", stopped_at.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Serves `body` over plain HTTP: ranges starting below `serve_below` get
    /// a 206, the rest a 403, as an address that expired mid-track does.
    async fn expiring_server(body: Arc<Vec<u8>>, serve_below: u64) -> String {
        range_server(body, serve_below, 0, Arc::new(AtomicUsize::new(0))).await
    }

    use std::sync::atomic::AtomicUsize;

    /// As `expiring_server`, and the next `cuts` answers for the range at
    /// `cut_at` promise the whole range but end halfway.
    async fn range_server(body: Arc<Vec<u8>>, serve_below: u64, cut_at: u64, cuts: Arc<AtomicUsize>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = body.clone();
                let cuts = cuts.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&req).to_ascii_lowercase();
                    let range = text
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .and_then(|r| r.trim().split_once('-'))
                        .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)));
                    // fetch_update is deprecated on newer Rust, and try_update is past the MSRV.
                    fn take_one(n: &std::sync::atomic::AtomicUsize) -> bool {
                        let mut cur = n.load(Ordering::Relaxed);
                        while cur > 0 {
                            match n.compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed) {
                                Ok(_) => return true,
                                Err(now) => cur = now,
                            }
                        }
                        false
                    }
                    let reply = match range {
                        Some((a, b)) if a < serve_below => {
                            let mut chunk = &body[a as usize..=b as usize];
                            let len = chunk.len();
                            if a == cut_at
                                && take_one(&cuts)
                            {
                                chunk = &chunk[..len / 2];
                            }
                            let mut out = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                                len,
                                body.len()
                            )
                            .into_bytes();
                            out.extend_from_slice(chunk);
                            out
                        }
                        _ => b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    };
                    let _ = sock.write_all(&reply).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        format!("http://{addr}/audio")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stop_during_a_mid_track_renewal_ends_the_download_promptly() {
        let dir = scratch("renew_stop");
        let meta = hanging_runtime(&dir);
        let total = 3 * ranged::BLOCK;
        let url = expiring_server(Arc::new(vec![7u8; total as usize]), ranged::BLOCK).await;
        let ctrl = Arc::new(TrackControl::default());
        let renewer = sidecar_renewer(meta, "dQw4w9WgXcQ".to_string(), ctrl.clone());
        let store = BlockStore::create(&dir.join("t.part"), total, Coverage::Full).unwrap();
        let source: Arc<dyn RangeSource> =
            Arc::new(HttpSource::new(reqwest::Client::new(), url, total, renewer));
        let workers = ranged::spawn_workers(store.clone(), source, ranged::WORKERS);

        let marker = dir.join("started");
        tokio::task::spawn_blocking(move || wait_for_file(&marker)).await.unwrap();
        assert!(store.has_block(0), "the first block is served before the address expires");
        // What `abort_current` does: set the flag, and the aborted task's guard closes the store.
        let stopped_at = Instant::now();
        ctrl.stopped.store(true, Ordering::Relaxed);
        store.close();
        for worker in workers {
            tokio::time::timeout(Duration::from_secs(5), worker)
                .await
                .expect("a worker kept waiting on the renewal after the stop")
                .unwrap();
        }
        println!("workers ended {:?} after the stop", stopped_at.elapsed());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn no_renewal() -> Renewer {
        Box::new(|| Box::pin(async { Err("no renewal in this test".to_string()) }))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_range_cut_short_is_fetched_again() {
        let dir = scratch("cut_once");
        let total = 3 * ranged::BLOCK;
        let body: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let cuts = Arc::new(AtomicUsize::new(1));
        let url = range_server(Arc::new(body.clone()), total, ranged::BLOCK, cuts.clone()).await;
        let store = BlockStore::create(&dir.join("t.part"), total, Coverage::Full).unwrap();
        let source: Arc<dyn RangeSource> =
            Arc::new(HttpSource::new(reqwest::Client::new(), url, total, no_renewal()));
        ranged::spawn_workers(store.clone(), source, ranged::WORKERS);
        let got = read_whole(store.clone()).await.expect("the download after a cut");
        assert_eq!(cuts.load(Ordering::Relaxed), 0, "the cut was served");
        assert!(got == body, "the download differs from the file");
        store.close();
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_range_always_cut_short_fails_the_reader() {
        let dir = scratch("cut_always");
        let total = 3 * ranged::BLOCK;
        let cuts = Arc::new(AtomicUsize::new(usize::MAX));
        let url = range_server(Arc::new(vec![1u8; total as usize]), total, ranged::BLOCK, cuts).await;
        let store = BlockStore::create(&dir.join("t.part"), total, Coverage::Full).unwrap();
        let source: Arc<dyn RangeSource> =
            Arc::new(HttpSource::new(reqwest::Client::new(), url, total, no_renewal()));
        ranged::spawn_workers(store.clone(), source, ranged::WORKERS);
        let err = read_whole(store.clone()).await.unwrap_err();
        assert!(err.to_string().contains(&format!("byte {}", ranged::BLOCK)), "{err}");
        assert!(!store.is_complete());
        store.close();
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every byte of the store, waiting for the download; an error if it fails.
    async fn read_whole(store: Arc<BlockStore>) -> std::io::Result<Vec<u8>> {
        tokio::task::spawn_blocking(move || {
            let mut out = vec![0u8; store.total() as usize];
            let mut pos = 0;
            while pos < out.len() {
                let n = store.read_at(pos as u64, &mut out[pos..])?;
                assert!(n > 0, "short read at {pos}");
                pos += n;
            }
            Ok(out)
        })
        .await
        .unwrap()
    }

    /// An address refused mid-track is renewed by the real sidecar and the
    /// download completes with the same bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "hits the network and needs Deno"]
    async fn an_address_that_expires_mid_track_is_renewed_by_the_sidecar() {
        let Some(meta) = live_metadata() else {
            println!("skipped: no Deno found");
            return;
        };
        const TOPIC: &str = "5oWyMakvQew";
        let info = live_stream(&meta, TOPIC).await;
        let dir = scratch("live_renew");
        let reference = live_store(&dir, &info, Coverage::Full);
        let body = read_whole(reference.clone()).await.expect("the reference download");
        reference.close();
        drop(reference);
        assert!(ranged::block_count(info.content_length) > 2, "the track must span several blocks");

        let url = expiring_server(Arc::new(body.clone()), ranged::BLOCK).await;
        let ctrl = Arc::new(TrackControl::default());
        let renewer = sidecar_renewer(meta, TOPIC.to_string(), ctrl);
        let store = BlockStore::create(&dir.join("r.part"), info.content_length, Coverage::Full).unwrap();
        let source: Arc<dyn RangeSource> =
            Arc::new(HttpSource::new(reqwest::Client::new(), url, info.content_length, renewer));
        ranged::spawn_workers(store.clone(), source, ranged::WORKERS);
        let got = read_whole(store.clone()).await.expect("the download after renewal");
        assert!(store.is_complete());
        assert!(got == body, "the renewed download differs from the file");
        store.close();
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playing_keeps_a_finished_download_from_looking_abandoned() {
        // A track under the full-download size is fetched in seconds and then
        // nothing writes to its .part for as long as it plays. Another bot's
        // sweep reaps a .part idle for an hour, so a long mix lost its cached
        // copy unless playback itself kept the file fresh.
        let dir = scratch("keepalive_playing");
        let part = dir.join("t.part");
        let store = BlockStore::filled_for_test(&part, include_bytes!("testdata/silence.m4a"));
        let hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&part)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(hours_ago))
            .unwrap();

        let (audio_tx, _audio_rx) = crossbeam_channel::unbounded::<Vec<i16>>();
        let state: SharedState = Arc::new(Mutex::new(crate::bot::state::PlayerState::new()));
        let ctrl = Arc::new(TrackControl::default());
        let out = Output { audio_tx, ctrl, state, pipeline_pos_ms: Arc::new(AtomicU32::new(0)) };
        decode_ranged(store.clone(), out)
            .expect("the fixture plays");

        let last = crate::audio_cache::last_used(&part).expect("timestamp");
        assert!(
            last.elapsed().unwrap_or_default() < Duration::from_secs(60),
            "a track that is playing left its download looking idle"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
