//! Raw AAC, as radio stations and `.aac` files send it. Frames are marked as
//! MPEG-2 or MPEG-4 by one bit that changes nothing else, and symphonia finds
//! only the MPEG-4 ones. Many stations use the other, so the bit is changed.

use std::io::{self, Read, Seek, SeekFrom};

use symphonia::core::io::MediaSource;

pub struct AdtsReader<S> {
    inner: S,
    buf: Vec<u8>,
    pos: usize,
    /// Bytes at the end of `buf` that need the next read to be understood.
    held: usize,
    /// Profile, sample rate and part of the channels, the same in every frame.
    format: Option<u8>,
}

impl<S> AdtsReader<S> {
    pub fn new(inner: S) -> Self {
        Self { inner, buf: Vec::new(), pos: 0, held: 0, format: None }
    }

    fn correct(&mut self) {
        for i in 0..self.buf.len().saturating_sub(2) {
            let (is_frame, format) = (self.buf[i] == 0xFF && self.buf[i + 1] == 0xF9, self.buf[i + 2]);
            // Audio can hold the same two bytes, so the third has to match too.
            let sensible = (format >> 2) & 0xF < 13;
            if is_frame && sensible && *self.format.get_or_insert(format) == format {
                self.buf[i + 1] = 0xF1;
            }
        }
    }
}

impl<S: Read> Read for AdtsReader<S> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() - self.held {
            let keep = self.buf.len() - self.held;
            self.buf.drain(..keep);
            (self.pos, self.held) = (0, 0);
            let kept = self.buf.len();
            self.buf.resize(kept + 8192, 0);
            let read = self.inner.read(&mut self.buf[kept..]);
            self.buf.truncate(kept + *read.as_ref().unwrap_or(&0));
            let read = match read {
                Ok(n) => n,
                Err(e) => {
                    self.held = kept;
                    return Err(e);
                }
            };
            if read == 0 {
                if kept == 0 {
                    return Ok(0);
                }
                break;
            }
            self.correct();
            self.held = self.buf.len().min(2);
        }
        let ready = &self.buf[self.pos..self.buf.len() - self.held];
        let n = ready.len().min(out.len());
        out[..n].copy_from_slice(&ready[..n]);
        self.pos += n;
        Ok(n)
    }
}

impl<S: Seek> Seek for AdtsReader<S> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let to = match to {
            SeekFrom::Current(d) => SeekFrom::Current(d - (self.buf.len() - self.pos) as i64),
            other => other,
        };
        let at = self.inner.seek(to)?;
        self.buf.clear();
        (self.pos, self.held) = (0, 0);
        Ok(at)
    }
}

impl<S: MediaSource> MediaSource for AdtsReader<S> {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gives at most `1` bytes at a time.
    struct Slow(io::Cursor<Vec<u8>>, usize);

    impl Read for Slow {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.1);
            self.0.read(&mut buf[..n])
        }
    }

    #[test]
    fn frame_marks_are_corrected_wherever_reads_end() {
        let data = b"xx\xFF\xF9\x5Cabc\xFF\xF9\x5Cde\xFF\xF9\x00f\xFF\xF1\x5C\xFF\xF9".to_vec();
        let want = b"xx\xFF\xF1\x5Cabc\xFF\xF1\x5Cde\xFF\xF9\x00f\xFF\xF1\x5C\xFF\xF9".to_vec();
        for size in 1..=data.len() {
            let mut got = Vec::new();
            AdtsReader::new(Slow(io::Cursor::new(data.clone()), size)).read_to_end(&mut got).unwrap();
            assert_eq!(got, want, "reads of {size}");
        }
    }

    #[test]
    fn positions_stay_those_of_the_file() {
        let data: Vec<u8> = (0..200).collect();
        let mut reader = AdtsReader::new(io::Cursor::new(data));
        let mut four = [0; 4];
        reader.read_exact(&mut four).unwrap();
        assert_eq!(reader.stream_position().unwrap(), 4);
        reader.read_exact(&mut four).unwrap();
        assert_eq!(four, [4, 5, 6, 7]);
        reader.seek(SeekFrom::Start(100)).unwrap();
        reader.read_exact(&mut four).unwrap();
        assert_eq!(four, [100, 101, 102, 103]);
    }
}
