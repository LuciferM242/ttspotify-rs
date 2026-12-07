use teamtalk::Client;
use teamtalk::client::ffi;

/// Inject a PCM audio block into the TeamTalk mixer.
///
/// Never flush (insert a NULL or empty block). A flushed input stream, once
/// drained, schedules its stop timer from its own thread under the SDK's
/// reactor lock; an insert landing then resets that stream under the same
/// lock and joins the thread, deadlocking the whole client. A new stream id
/// retires the old stream safely instead.
pub fn inject_audio_block(
    client: &Client,
    samples: &[i16],
    sample_rate: i32,
    channels: i32,
    stream_id: i32,
    sample_index: u32,
) -> bool {
    let mut block: ffi::AudioBlock = unsafe { std::mem::zeroed() };
    block.nStreamID = stream_id;
    block.nSampleRate = sample_rate;
    block.nChannels = channels;
    block.lpRawAudio = samples.as_ptr() as *mut std::ffi::c_void;
    block.nSamples = (samples.len() / channels as usize) as i32;
    block.uSampleIndex = sample_index;
    block.uStreamTypes = ffi::StreamType::STREAMTYPE_VOICE as u32;

    client.insert_audio_block(&block)
}
