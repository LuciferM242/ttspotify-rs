//! The decoding engine behind every player that is not librespot: symphonia
//! turns a source into PCM, which is resampled to 44.1k stereo and fed to the
//! audio pipeline.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use rubato::{Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction};
use symphonia::core::audio::{AudioBuffer, AudioBufferRef, Channels, Signal};
use symphonia::core::codecs::{CodecRegistry, Decoder, DecoderOptions};
use symphonia::core::conv::IntoSample;
use symphonia::core::errors::{Error as SymphoniaError, SeekErrorKind};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey};
use symphonia::core::probe::Hint;
use symphonia::core::sample::Sample;
use symphonia::core::units::{Time, TimeBase};

use crate::bot::state::SharedState;
use crate::youtube::mp4::Layout;
use crate::youtube::ranged::{self, BlockStore, SegmentReader};

const PIPELINE_RATE: u32 = 44_100;

const CHANNELS: usize = 2;

const CHUNK_IN: usize = 1024;

/// The cache sweep deletes a partial file untouched for an hour. A download
/// that finished long before playback did, or a long pause, is not abandoned.
const KEEPALIVE: Duration = Duration::from_secs(10 * 60);

/// Marks the file being read as in use.
pub(crate) type Touch = Box<dyn Fn() + Send>;

/// Mark the file in use, at most once per `KEEPALIVE`.
fn keep_alive(touch: &Option<Touch>, last: &mut Option<Instant>) {
    if let Some(touch) = touch {
        if last.is_none_or(|t| t.elapsed() >= KEEPALIVE) {
            touch();
            *last = Some(Instant::now());
        }
    }
}

/// Per-track control flags. Recreated on every `load`.
#[derive(Default)]
pub(crate) struct TrackControl {
    pub paused: AtomicBool,
    pub stopped: AtomicBool,
    pub position_ms: AtomicU32,
    pub seek_requested: AtomicBool,
    pub seek_to_ms: AtomicU32,
}

pub(crate) struct Decoding {
    pub format: Box<dyn FormatReader>,
    pub decoder: Box<dyn Decoder>,
    pub track_id: u32,
    pub src_rate: u32,
    time_base: Option<TimeBase>,
    /// From the file's tags.
    pub title: Option<String>,
    /// 0 when unknown.
    pub duration_ms: u32,
}

impl Decoding {
    /// Follow the format reader onto the track it moved to.
    fn restart_track(&mut self) -> Result<(), String> {
        (self.track_id, self.src_rate, self.time_base, self.decoder) = start_decoder(self.format.as_ref())?;
        Ok(())
    }

    /// A duration in the track's timestamps, as decoded frames.
    fn ts_to_frames(&self, ts: u64) -> u64 {
        match self.time_base {
            Some(tb) if tb.denom > 0 => {
                (ts as u128 * self.src_rate as u128 * tb.numer as u128 / tb.denom as u128) as u64
            }
            _ => ts,
        }
    }
}

/// Open the first track symphonia can decode. `extension` is a hint only.
pub(crate) fn open_decoding(source: Box<dyn MediaSource>, extension: Option<&str>) -> Result<Decoding, String> {
    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = extension {
        hint.with_extension(extension);
    }
    let mut probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("probe: {e}"))?;
    let (track_id, src_rate, time_base, decoder) = start_decoder(probed.format.as_ref())?;
    // Tags sit before the audio or inside the container, depending on the format.
    let before = probed.metadata.get().and_then(|m| m.current().and_then(tag_title));
    let title = before.or_else(|| probed.format.metadata().current().and_then(tag_title));
    let duration_ms = duration_ms(probed.format.as_ref(), src_rate);
    Ok(Decoding { format: probed.format, decoder, track_id, src_rate, time_base, title, duration_ms })
}

/// `Artist - Title`, or the title alone.
fn tag_title(tags: &MetadataRevision) -> Option<String> {
    let find = |key: StandardTagKey| {
        let tag = tags.tags().iter().find(|t| t.std_key == Some(key))?;
        let text = crate::files::types::clean_title(&tag.value.to_string());
        (!text.is_empty()).then_some(text)
    };
    let title = find(StandardTagKey::TrackTitle)?;
    Some(match find(StandardTagKey::Artist) {
        Some(artist) => crate::files::types::clean_title(&format!("{artist} - {title}")),
        None => title,
    })
}

/// 0 when the container does not say.
fn duration_ms(format: &dyn FormatReader, src_rate: u32) -> u32 {
    let Some(params) = format.default_track().map(|t| &t.codec_params) else { return 0 };
    let Some(frames) = params.n_frames else { return 0 };
    let time = params.time_base.unwrap_or(TimeBase::new(1, src_rate)).calc_time(frames);
    (time.seconds as f64 * 1000.0 + time.frac * 1000.0).min(u32::MAX as f64) as u32
}

/// Symphonia's own codecs and Opus, which it does not have.
fn codecs() -> &'static CodecRegistry {
    static CODECS: std::sync::OnceLock<CodecRegistry> = std::sync::OnceLock::new();
    CODECS.get_or_init(|| {
        let mut codecs = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
        codecs.register_all::<symphonia_adapter_libopus::OpusDecoder>();
        codecs
    })
}

/// Track id, sample rate, time base and decoder.
type Started = (u32, u32, Option<TimeBase>, Box<dyn Decoder>);

fn start_decoder(format: &dyn FormatReader) -> Result<Started, String> {
    let track = format.default_track().ok_or_else(|| "no default track".to_string())?;
    let params = &track.codec_params;
    let src_rate = params.sample_rate.ok_or_else(|| "missing sample_rate".to_string())?;
    // Resampling makes a very low rate many times larger in memory.
    if !(4_000..=768_000).contains(&src_rate) {
        return Err(format!("unlikely sample rate {src_rate}"));
    }
    let decoder = codecs()
        .make(params, &DecoderOptions::default())
        .map_err(|e| format!("decoder make: {e}"))?;
    Ok((track.id, src_rate, params.time_base, decoder))
}

pub(crate) enum Seeking {
    /// One seekable file. `priming` is in decoded frames: symphonia's timeline
    /// includes it, positions do not.
    Native { priming: u64 },
    /// A fragmented stream: reopen at the fragment holding the target.
    Segments { layout: Layout, init: Arc<[u8]>, store: Arc<BlockStore> },
    /// Playing in order from an unseekable source; the first seek opens it
    /// again as a seekable one.
    Reopen { open: Box<dyn Fn() -> Result<Decoding, String> + Send> },
    /// A stream with no beginning or end.
    Live,
}

/// How `run_decode` finished without failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The track ended or was stopped.
    Done,
    /// A paused live stream was resumed and has to be opened again.
    Resumed,
}

/// Where decoded audio and the position go.
#[derive(Clone)]
pub(crate) struct Output {
    pub audio_tx: Sender<Vec<i16>>,
    pub ctrl: Arc<TrackControl>,
    pub state: SharedState,
    pub pipeline_pos_ms: Arc<AtomicU32>,
}

fn make_resampler(src_rate: u32) -> Result<Option<SincFixedIn<f32>>, String> {
    if src_rate == PIPELINE_RATE {
        return Ok(None);
    }
    let params = SincInterpolationParameters {
        sinc_len: 128,
        f_cutoff: 0.95,
        interpolation: SincInterpolationType::Linear,
        oversampling_factor: 128,
        window: WindowFunction::BlackmanHarris2,
    };
    SincFixedIn::<f32>::new(PIPELINE_RATE as f64 / src_rate as f64, 2.0, params, CHUNK_IN, CHANNELS)
        .map(Some)
        .map_err(|e| format!("resampler new: {e}"))
}

fn output_buffers(resampler: Option<&SincFixedIn<f32>>) -> (Vec<f32>, Vec<f32>) {
    let cap = resampler.map(|rs| rs.output_frames_max()).unwrap_or(0);
    (vec![0.0; cap], vec![0.0; cap])
}

/// Discard up to `skip` frames of what was appended after index `from`.
/// Returns how many are still to discard.
pub(crate) fn drop_leading(buf_l: &mut Vec<f32>, buf_r: &mut Vec<f32>, from: usize, skip: u64) -> u64 {
    if skip == 0 {
        return 0;
    }
    let added = buf_l.len().saturating_sub(from);
    let dropped = skip.min(added as u64) as usize;
    buf_l.drain(from..from + dropped);
    buf_r.drain(from..from + dropped);
    skip - dropped as u64
}

/// Decode, resample and send until the track ends, fails or is stopped.
/// `start_skip` decoded frames are discarded first.
pub(crate) fn run_decode(
    mut dec: Decoding,
    mut seeking: Seeking,
    start_skip: u64,
    keepalive: Option<Touch>,
    out: Output,
) -> Result<Ended, String> {
    let Output { audio_tx, ctrl, state, pipeline_pos_ms } = out;
    let mut resampler = make_resampler(dec.src_rate)?;
    let mut buf_l: Vec<f32> = Vec::with_capacity(CHUNK_IN * 4);
    let mut buf_r: Vec<f32> = Vec::with_capacity(CHUNK_IN * 4);
    let mut in_l: Vec<f32> = Vec::with_capacity(CHUNK_IN);
    let mut in_r: Vec<f32> = Vec::with_capacity(CHUNK_IN);
    let (mut out_l, mut out_r) = output_buffers(resampler.as_ref());
    let mut base_ms: u64 = 0;
    let mut skip_frames = start_skip;
    // Only this thread knows audio is really playing; `p` answered "loading" forever without it.
    let mut reported_playing = false;
    let mut last_touch = None;
    let mut was_paused = false;

    loop {
        if ctrl.stopped.load(Ordering::Relaxed) {
            return Ok(Ended::Done);
        }
        keep_alive(&keepalive, &mut last_touch);
        while ctrl.paused.load(Ordering::Relaxed) {
            if ctrl.stopped.load(Ordering::Relaxed) {
                return Ok(Ended::Done);
            }
            // A seek while paused applies now: the runner has already reported it.
            if ctrl.seek_requested.load(Ordering::Relaxed) {
                break;
            }
            keep_alive(&keepalive, &mut last_touch);
            std::thread::sleep(Duration::from_millis(50));
            was_paused = true;
        }
        // What a live stream buffered is old by now; the caller reconnects.
        if was_paused && matches!(seeking, Seeking::Live) {
            return Ok(Ended::Resumed);
        }

        if ctrl.seek_requested.swap(false, Ordering::Relaxed) {
            let target = ctrl.seek_to_ms.load(Ordering::Relaxed);
            if let Seeking::Reopen { open } = &seeking {
                match open() {
                    Ok(next) => {
                        dec = next;
                        seeking = Seeking::Native { priming: 0 };
                    }
                    Err(_) if ctrl.stopped.load(Ordering::Relaxed) => return Ok(Ended::Done),
                    Err(e) => tracing::warn!("Opening the file again to seek failed: {e}"),
                }
            }
            let landed = match &seeking {
                Seeking::Live | Seeking::Reopen { .. } => false,
                Seeking::Native { priming } => {
                    let rate = dec.src_rate as u64;
                    let frames = target as u64 * rate / 1000 + priming;
                    let time = Time { seconds: frames / rate, frac: (frames % rate) as f64 / rate as f64 };
                    match dec.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(dec.track_id) }) {
                        Ok(seeked) => {
                            dec.decoder.reset();
                            // The seek lands on a packet boundary before the target.
                            skip_frames = dec.ts_to_frames(seeked.required_ts.saturating_sub(seeked.actual_ts));
                            true
                        }
                        Err(SymphoniaError::IoError(ref e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                            tracing::debug!("Seek to {target}ms is past the end; ending track");
                            return Ok(Ended::Done);
                        }
                        Err(SymphoniaError::SeekError(SeekErrorKind::OutOfRange)) => {
                            tracing::debug!("Seek to {target}ms is past the end; ending track");
                            return Ok(Ended::Done);
                        }
                        Err(_) if ctrl.stopped.load(Ordering::Relaxed) => return Ok(Ended::Done),
                        Err(e) => {
                            tracing::warn!("Seek to {target}ms failed: {e}");
                            false
                        }
                    }
                }
                Seeking::Segments { layout, init, store } => match layout.locate(target as u64) {
                    None => {
                        tracing::debug!("Seek to {target}ms is past the end; ending track");
                        return Ok(Ended::Done);
                    }
                    Some((index, into)) => {
                        let fragment = layout.segments[index];
                        // Before opening, so the fragment's own block is fetched first.
                        store.set_playhead((fragment.offset / ranged::BLOCK) as usize);
                        let reader = SegmentReader::new(init.clone(), store.clone(), fragment.offset);
                        match open_decoding(Box::new(reader), Some("m4a")) {
                            Ok(next) => {
                                skip_frames = into.saturating_mul(next.src_rate as u64) / layout.timescale as u64;
                                dec = next;
                                tracing::debug!("Seek to {target}ms: fragment {index}, skipping {skip_frames} frames");
                                true
                            }
                            Err(_) if ctrl.stopped.load(Ordering::Relaxed) => return Ok(Ended::Done),
                            Err(e) => {
                                tracing::warn!("Seek to {target}ms failed: {e}");
                                false
                            }
                        }
                    }
                },
            };
            if landed {
                buf_l.clear();
                buf_r.clear();
                // The old resampler holds audio from before the seek.
                resampler = make_resampler(dec.src_rate)?;
                (out_l, out_r) = output_buffers(resampler.as_ref());
                base_ms = target as u64;
                pipeline_pos_ms.store(0, Ordering::Relaxed);
                ctrl.position_ms.store(target, Ordering::Relaxed);
                state.lock().position_ms = target;
            } else {
                // The runner already wrote the target; decoding carries on from
                // the old position, so the position must too.
                let cur = ctrl.position_ms.load(Ordering::Relaxed);
                base_ms = cur as u64;
                state.lock().position_ms = cur;
            }
        }

        let packet = match dec.format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(ref e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                flush_remaining(resampler.as_mut(), &mut buf_l, &mut buf_r, &audio_tx, CHUNK_IN, &ctrl);
                return Ok(Ended::Done);
            }
            // Ogg radio starts a new stream for every song.
            Err(SymphoniaError::ResetRequired) => {
                dec.restart_track()?;
                resampler = make_resampler(dec.src_rate)?;
                (out_l, out_r) = output_buffers(resampler.as_ref());
                continue;
            }
            // A stop closes the download, which fails the read waiting on it.
            Err(_) if ctrl.stopped.load(Ordering::Relaxed) => return Ok(Ended::Done),
            Err(e) => return Err(format!("next_packet: {e}")),
        };

        if packet.track_id() != dec.track_id {
            continue;
        }

        let before = buf_l.len();
        {
            let decoded = match dec.decoder.decode(&packet) {
                Ok(d) => d,
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(e) => return Err(format!("decode: {e}")),
            };
            extend_planar(&decoded, &mut buf_l, &mut buf_r);
        }
        skip_frames = drop_leading(&mut buf_l, &mut buf_r, before, skip_frames);

        while buf_l.len() >= CHUNK_IN {
            in_l.clear();
            in_r.clear();
            in_l.extend_from_slice(&buf_l[..CHUNK_IN]);
            in_r.extend_from_slice(&buf_r[..CHUNK_IN]);
            buf_l.drain(..CHUNK_IN);
            buf_r.drain(..CHUNK_IN);

            let frame = if let Some(ref mut rs) = resampler {
                let (_, written) = rs
                    .process_into_buffer(
                        &[&in_l, &in_r],
                        &mut [out_l.as_mut_slice(), out_r.as_mut_slice()],
                        None,
                    )
                    .map_err(|e| format!("resample: {e}"))?;
                interleave_to_i16(&out_l[..written], &out_r[..written])
            } else {
                interleave_to_i16(&in_l, &in_r)
            };

            // Serve a seek before sending more audio from the old position.
            if ctrl.seek_requested.load(Ordering::Relaxed) {
                buf_l.clear();
                buf_r.clear();
                break;
            }

            // Never block on the bounded channel, so a stop is noticed within ~10ms.
            let mut frame = Some(frame);
            loop {
                if ctrl.stopped.load(Ordering::Relaxed) {
                    return Ok(Ended::Done);
                }
                match audio_tx.try_send(frame.take().expect("set in this loop")) {
                    Ok(()) => break,
                    Err(crossbeam_channel::TrySendError::Full(returned)) => {
                        frame = Some(returned);
                        was_paused |= ctrl.paused.load(Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(crossbeam_channel::TrySendError::Disconnected(_)) => return Ok(Ended::Done),
                }
            }

            let pos = (base_ms + pipeline_pos_ms.load(Ordering::Relaxed) as u64)
                .min(u32::MAX as u64) as u32;
            ctrl.position_ms.store(pos, Ordering::Relaxed);
            {
                let mut s = state.lock();
                s.position_ms = pos;
                if !reported_playing {
                    // Never overwrite a user's pause or a stop.
                    if s.status == crate::bot::state::PlaybackStatus::Loading {
                        s.status = crate::bot::state::PlaybackStatus::Playing;
                    }
                    reported_playing = true;
                }
            }
        }
    }
}

fn flush_remaining(
    resampler: Option<&mut SincFixedIn<f32>>,
    buf_l: &mut Vec<f32>,
    buf_r: &mut Vec<f32>,
    audio_tx: &Sender<Vec<i16>>,
    chunk_in: usize,
    ctrl: &TrackControl,
) {
    if buf_l.is_empty() {
        return;
    }
    let frame = if let Some(rs) = resampler {
        if buf_l.len() < chunk_in {
            buf_l.resize(chunk_in, 0.0);
            buf_r.resize(chunk_in, 0.0);
        }
        let in_l: Vec<f32> = buf_l.drain(..chunk_in).collect();
        let in_r: Vec<f32> = buf_r.drain(..chunk_in).collect();
        match rs.process(&[in_l, in_r], None) {
            Ok(out) => interleave_to_i16(&out[0], &out[1]),
            Err(_) => return,
        }
    } else {
        let out = interleave_to_i16(buf_l, buf_r);
        buf_l.clear();
        buf_r.clear();
        out
    };
    // Never block: a pause right at the end would park this thread indefinitely.
    let mut frame = Some(frame);
    loop {
        if ctrl.stopped.load(Ordering::Relaxed) {
            return;
        }
        match audio_tx.try_send(frame.take().expect("set before loop")) {
            Ok(()) => return,
            Err(crossbeam_channel::TrySendError::Full(returned)) => {
                frame = Some(returned);
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
        }
    }
}

/// Append a decoded buffer to the planar accumulators, mono on both sides.
/// With more than two channels the centre, where voices sit, goes to both.
///
/// The channel count must come from the buffer: `codec_params.channels` is
/// `None` for AAC in MP4, and assuming stereo aborted the process on mono.
pub(crate) fn extend_planar(decoded: &AudioBufferRef<'_>, buf_l: &mut Vec<f32>, buf_r: &mut Vec<f32>) {
    fn extend<S: Sample + IntoSample<f32>>(buf: &AudioBuffer<S>, buf_l: &mut Vec<f32>, buf_r: &mut Vec<f32>) {
        let n = buf.frames();
        let channels = buf.spec().channels;
        let l = &buf.chan(0)[..n];
        let r = if channels.count() >= 2 { &buf.chan(1)[..n] } else { l };
        if channels.count() > 2 && channels.contains(Channels::FRONT_CENTRE) {
            const CENTRE: f32 = std::f32::consts::FRAC_1_SQRT_2;
            let below = Channels::FRONT_CENTRE.bits() - 1;
            let c = &buf.chan((channels.bits() & below).count_ones() as usize)[..n];
            let mix = |side: S, c: S| (side.into_sample() + CENTRE * c.into_sample()) / (1.0 + CENTRE);
            buf_l.extend(l.iter().zip(c).map(|(&s, &c)| mix(s, c)));
            buf_r.extend(r.iter().zip(c).map(|(&s, &c)| mix(s, c)));
        } else {
            buf_l.extend(l.iter().map(|&s| s.into_sample()));
            buf_r.extend(r.iter().map(|&s| s.into_sample()));
        }
    }
    match decoded {
        AudioBufferRef::U8(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::U16(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::U24(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::U32(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::S8(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::S16(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::S24(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::S32(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::F32(buf) => extend(buf, buf_l, buf_r),
        AudioBufferRef::F64(buf) => extend(buf, buf_l, buf_r),
    }
}

fn interleave_to_i16(l: &[f32], r: &[f32]) -> Vec<i16> {
    let n = l.len().min(r.len());
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        out.push((l[i].clamp(-1.0, 1.0) * 32767.0) as i16);
        out.push((r[i].clamp(-1.0, 1.0) * 32767.0) as i16);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleave_pairs_left_and_right() {
        let l = [0.5, -0.5, 0.0];
        let r = [-0.5, 0.5, 1.0];
        let out = interleave_to_i16(&l, &r);
        assert_eq!(out.len(), 6);
        assert_eq!(out[0], (0.5 * 32767.0) as i16);
        assert_eq!(out[1], (-0.5 * 32767.0) as i16);
        assert_eq!(out[2], (-0.5 * 32767.0) as i16);
        assert_eq!(out[3], (0.5 * 32767.0) as i16);
        assert_eq!(out[4], 0);
        assert_eq!(out[5], 32767);
    }

    #[test]
    fn interleave_clamps_overflow() {
        let out = interleave_to_i16(&[2.0, -2.0], &[-2.0, 2.0]);
        assert_eq!(out, vec![32767, -32767, -32767, 32767]);
    }

    #[test]
    fn interleave_truncates_to_shorter_channel() {
        assert_eq!(interleave_to_i16(&[0.1, 0.2, 0.3], &[0.4]).len(), 2);
    }

    #[test]
    fn interleave_empty_returns_empty() {
        assert!(interleave_to_i16(&[], &[]).is_empty());
    }

    use symphonia::core::audio::{AudioBuffer, Channels, SignalSpec};

    fn f32_buffer(channels: Channels, frames: &[&[f32]]) -> AudioBuffer<f32> {
        let spec = SignalSpec::new(44_100, channels);
        let n = frames[0].len();
        let mut buf = AudioBuffer::<f32>::new(n as u64, spec);
        buf.render_reserved(Some(n));
        for (ch, samples) in frames.iter().enumerate() {
            buf.chan_mut(ch).copy_from_slice(samples);
        }
        buf
    }

    #[test]
    fn mono_buffer_duplicates_the_single_channel_instead_of_panicking() {
        let buf = f32_buffer(Channels::FRONT_LEFT, &[&[0.1, 0.2, 0.3]]);
        let decoded = AudioBufferRef::F32(std::borrow::Cow::Owned(buf));
        let (mut l, mut r) = (Vec::new(), Vec::new());
        extend_planar(&decoded, &mut l, &mut r);
        assert_eq!(l, vec![0.1, 0.2, 0.3]);
        assert_eq!(r, l);
    }

    #[test]
    fn stereo_buffer_keeps_left_and_right_separate() {
        let buf = f32_buffer(
            Channels::FRONT_LEFT | Channels::FRONT_RIGHT,
            &[&[0.1, 0.2], &[0.3, 0.4]],
        );
        let decoded = AudioBufferRef::F32(std::borrow::Cow::Owned(buf));
        let (mut l, mut r) = (Vec::new(), Vec::new());
        extend_planar(&decoded, &mut l, &mut r);
        assert_eq!(l, vec![0.1, 0.2]);
        assert_eq!(r, vec![0.3, 0.4]);
    }

    #[test]
    fn extend_planar_accumulates_across_calls() {
        let (mut l, mut r) = (Vec::new(), Vec::new());
        for _ in 0..2 {
            let buf = f32_buffer(Channels::FRONT_LEFT, &[&[0.5]]);
            let decoded = AudioBufferRef::F32(std::borrow::Cow::Owned(buf));
            extend_planar(&decoded, &mut l, &mut r);
        }
        assert_eq!(l.len(), 2);
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn leading_frames_are_dropped_from_new_audio_only() {
        let mut l = vec![1.0, 2.0, 10.0, 11.0, 12.0];
        let mut r = vec![-1.0, -2.0, -10.0, -11.0, -12.0];
        assert_eq!(drop_leading(&mut l, &mut r, 2, 2), 0);
        assert_eq!(l, vec![1.0, 2.0, 12.0]);
        assert_eq!(r, vec![-1.0, -2.0, -12.0]);
    }

    #[test]
    fn a_skip_longer_than_one_packet_carries_over() {
        let mut l = vec![0.0; 1024];
        let mut r = vec![0.0; 1024];
        assert_eq!(drop_leading(&mut l, &mut r, 0, 3000), 1976);
        assert!(l.is_empty() && r.is_empty());
        let mut l2 = vec![7.0; 8];
        let mut r2 = vec![7.0; 8];
        assert_eq!(drop_leading(&mut l2, &mut r2, 0, 0), 0);
        assert_eq!(l2.len(), 8);
    }

    #[test]
    fn every_sample_format_comes_out_at_the_same_level() {
        use symphonia::core::sample::{i24, u24};
        fn half<S: Sample>(value: S) -> AudioBuffer<S> {
            let spec = SignalSpec::new(44_100, Channels::FRONT_LEFT | Channels::FRONT_RIGHT);
            let mut buf = AudioBuffer::<S>::new(4, spec);
            buf.render(Some(4), |planes, frame| {
                planes.planes()[0][frame] = value;
                planes.planes()[1][frame] = value;
                Ok(())
            })
            .unwrap();
            buf
        }
        fn check(decoded: AudioBufferRef<'_>, what: &str) {
            let (mut l, mut r) = (Vec::new(), Vec::new());
            extend_planar(&decoded, &mut l, &mut r);
            assert_eq!((l.len(), r.len()), (4, 4), "{what}");
            assert!(l.iter().chain(&r).all(|s| (s - 0.5).abs() < 0.01), "{what}: {l:?}");
        }
        use std::borrow::Cow;
        check(AudioBufferRef::U8(Cow::Owned(half(192u8))), "u8");
        check(AudioBufferRef::U24(Cow::Owned(half(u24::from(0xC0_0000u32)))), "u24");
        check(AudioBufferRef::S16(Cow::Owned(half(0x4000i16))), "s16");
        check(AudioBufferRef::S24(Cow::Owned(half(i24::from(0x40_0000i32)))), "s24");
        check(AudioBufferRef::S32(Cow::Owned(half(0x4000_0000i32))), "s32");
        check(AudioBufferRef::F64(Cow::Owned(half(0.5f64))), "f64");
    }

    #[test]
    fn the_centre_channel_is_heard_on_both_sides() {
        let layout = Channels::FRONT_LEFT | Channels::FRONT_RIGHT | Channels::FRONT_CENTRE | Channels::LFE1;
        let buf = f32_buffer(layout, &[&[0.0; 3], &[0.0; 3], &[0.8; 3], &[0.0; 3]]);
        let (mut l, mut r) = (Vec::new(), Vec::new());
        extend_planar(&AudioBufferRef::F32(std::borrow::Cow::Owned(buf)), &mut l, &mut r);
        assert!(l.iter().chain(&r).all(|s| *s > 0.3), "{l:?} {r:?}");
    }

    /// Broken files may stop their own playback, never the process.
    #[rstest::rstest]
    #[case("mp3", include_bytes!("../files/testdata/tone.mp3"))]
    #[case("flac", include_bytes!("../files/testdata/tone.flac"))]
    #[case("wav", include_bytes!("../files/testdata/tone.wav"))]
    #[case("ogg", include_bytes!("../files/testdata/tone.ogg"))]
    #[case("opus", include_bytes!("../files/testdata/tone.opus"))]
    #[case("aac", include_bytes!("../files/testdata/tone.aac"))]
    #[case("m4a", include_bytes!("../files/testdata/tone.m4a"))]
    #[case("aiff", include_bytes!("../files/testdata/tone.aiff"))]
    #[ignore = "half a minute of random damage, run by hand after a symphonia update"]
    #[tokio::test]
    async fn damaged_files_do_not_end_the_process(#[case] name: &'static str, #[case] data: &'static [u8]) {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        let (mut runs, mut broke) = (0, std::collections::BTreeMap::<String, u32>::new());
        std::panic::set_hook(Box::new(|_| {}));
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(30) {
            let mut bytes = data.to_vec();
            for _ in 0..rng.gen_range(1..12) {
                // Headers matter most, so half the damage lands there.
                let end = if rng.gen() { bytes.len().min(400) } else { bytes.len() };
                let at = rng.gen_range(0..end);
                bytes[at] = if rng.gen() { rng.gen() } else { [0, 1, 0x7f, 0x80, 0xff][rng.gen_range(0..5)] };
            }
            let work = crate::audio::contain::run(move || {
                let Ok(mut dec) = open_decoding(Box::new(std::io::Cursor::new(bytes)), Some(name)) else {
                    return Ok(());
                };
                let (mut l, mut r) = (Vec::new(), Vec::new());
                for _ in 0..500 {
                    let Ok(packet) = dec.format.next_packet() else { break };
                    if let Ok(decoded) = dec.decoder.decode(&packet) {
                        extend_planar(&decoded, &mut l, &mut r);
                    }
                }
                Ok(())
            });
            runs += 1;
            match tokio::time::timeout(Duration::from_secs(5), work).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => *broke.entry(e).or_default() += 1,
                Err(_) => *broke.entry("still busy after 5s".into()).or_default() += 1,
            }
        }
        println!("{name}: {runs} files, {broke:?}");
    }
}
