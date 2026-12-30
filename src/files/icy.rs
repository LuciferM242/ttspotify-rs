//! The song titles radio servers mix into the audio, and the old servers that
//! answer `ICY 200 OK` in place of HTTP.

/// Splits a radio stream into audio and titles. `every` is the server's
/// `icy-metaint`: a title block follows that many bytes of audio.
pub struct Demux {
    every: usize,
    audio_left: usize,
    /// The title block being collected and its full length.
    block: Option<(Vec<u8>, usize)>,
}

impl Demux {
    pub fn new(every: usize) -> Self {
        Self { every, audio_left: every, block: None }
    }

    /// Append the audio in `data` to `audio`; returns the last title in it.
    pub fn push(&mut self, mut data: &[u8], audio: &mut Vec<u8>) -> Option<String> {
        let mut title = None;
        while !data.is_empty() {
            if let Some((block, len)) = &mut self.block {
                let take = (*len - block.len()).min(data.len());
                block.extend_from_slice(&data[..take]);
                data = &data[take..];
                if block.len() == *len {
                    title = parse_title(block).or(title);
                    self.block = None;
                    self.audio_left = self.every;
                }
            } else if self.audio_left == 0 {
                let len = data[0] as usize * 16;
                data = &data[1..];
                if len == 0 {
                    self.audio_left = self.every;
                } else {
                    self.block = Some((Vec::with_capacity(len), len));
                }
            } else {
                let take = self.audio_left.min(data.len());
                audio.extend_from_slice(&data[..take]);
                self.audio_left -= take;
                data = &data[take..];
            }
        }
        title
    }
}

/// `StreamTitle='...';` out of a title block. Titles may hold apostrophes.
fn parse_title(block: &[u8]) -> Option<String> {
    let text = match std::str::from_utf8(block) {
        Ok(text) => text.to_string(),
        Err(_) => block.iter().map(|&b| b as char).collect(),
    };
    let rest = text.split_once("StreamTitle='")?.1;
    let end = rest.find("';").or_else(|| rest.rfind('\''))?;
    let title = super::types::clean_title(&rest[..end]);
    (!title.is_empty()).then_some(title)
}

/// Header lines of an `ICY 200 OK` answer and how many bytes they took.
/// `None` while the end of the headers has not arrived.
pub fn parse_answer(data: &[u8]) -> Option<(Vec<(String, String)>, usize)> {
    let end = data.windows(4).position(|w| w == b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&data[..end])
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
        .collect();
    Some((headers, end + 4))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> Vec<u8> {
        let mut out = b"AAAA".to_vec();
        let mut block = b"StreamTitle='Don't Stop';StreamUrl='';".to_vec();
        block.resize(48, 0);
        out.push(3);
        out.extend(block);
        out.extend(b"BBBB\0CCCC");
        out
    }

    #[test]
    fn titles_are_taken_out_wherever_the_data_is_cut() {
        for size in 1..=stream().len() {
            let mut demux = Demux::new(4);
            let (mut audio, mut titles) = (Vec::new(), Vec::new());
            for piece in stream().chunks(size) {
                titles.extend(demux.push(piece, &mut audio));
            }
            assert_eq!(audio, b"AAAABBBBCCCC", "pieces of {size}");
            assert_eq!(titles, vec!["Don't Stop"], "pieces of {size}");
        }
    }

    #[test]
    fn an_old_servers_answer_is_read() {
        let data = b"ICY 200 OK\r\nicy-name: My Radio\r\nIcy-MetaInt:8192\r\n\r\n\xFF\xFB";
        let (headers, used) = parse_answer(data).unwrap();
        assert_eq!(headers, vec![
            ("icy-name".to_string(), "My Radio".to_string()),
            ("icy-metaint".to_string(), "8192".to_string()),
        ]);
        assert_eq!(&data[used..], b"\xFF\xFB");
        assert!(parse_answer(b"ICY 200 OK\r\nicy-na").is_none());
    }
}
