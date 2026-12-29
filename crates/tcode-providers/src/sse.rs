use tcode_core::ProviderError;

const MAX_SSE_BUFFER: usize = 1024 * 1024;

#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    /// Scan cursor: bytes before this offset have already been searched and
    /// are known not to contain an event boundary. Without it every chunk
    /// rescanned the whole buffer from index 0.
    scanned: usize,
    /// Read cursor: start of the first not-yet-consumed byte.
    consumed: usize,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Accepts an arbitrary byte chunk and returns complete SSE `data` payloads.
    /// Partial UTF-8 and partial event boundaries are buffered until complete.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>, ProviderError> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();

        loop {
            let Some((boundary, separator_len)) = find_boundary(&self.buffer, self.scanned) else {
                // Back up a few bytes so a boundary split across the chunk
                // edge (`\r\n` + `\r\n`) is still found on the next push.
                self.scanned = self.buffer.len().saturating_sub(3).max(self.consumed);
                break;
            };
            let event = self.buffer[self.consumed..boundary].to_vec();
            let next = boundary + separator_len;
            self.consumed = next;
            self.scanned = next;
            if let Some(data) = parse_event(&event)? {
                events.push(data);
            }
        }

        // Compact consumed bytes once per push instead of draining per event.
        if self.consumed > 0 {
            self.buffer.drain(..self.consumed);
            self.scanned -= self.consumed;
            self.consumed = 0;
        }

        if self.buffer.len() > MAX_SSE_BUFFER {
            return Err(ProviderError::Sse(
                "SSE event exceeded the 1 MiB buffer cap".to_string(),
            ));
        }
        Ok(events)
    }
}

/// Finds the next event boundary at or after `from`.
fn find_boundary(buffer: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while index < buffer.len() {
        if index + 4 <= buffer.len() && &buffer[index..index + 4] == b"\r\n\r\n" {
            return Some((index, 4));
        }
        if index + 2 <= buffer.len() && &buffer[index..index + 2] == b"\n\n" {
            return Some((index, 2));
        }
        index += 1;
    }
    None
}

fn parse_event(bytes: &[u8]) -> Result<Option<String>, ProviderError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| ProviderError::Sse(format!("invalid UTF-8: {error}")))?;
    let mut data_lines = Vec::new();

    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if line == "data" {
            data_lines.push(String::new());
        }
    }

    if data_lines.is_empty() {
        Ok(None)
    } else {
        Ok(Some(data_lines.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_chunk_boundaries_and_crlf() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: hel").unwrap().is_empty());
        assert_eq!(
            decoder.push(b"lo\r\n\r\n").unwrap(),
            vec!["hello".to_string()]
        );
    }

    #[test]
    fn handles_boundary_split_across_three_chunks_and_large_streams() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push(b"data: a\r\n").unwrap().is_empty());
        assert!(decoder.push(b"\r").unwrap().is_empty());
        assert_eq!(decoder.push(b"\n").unwrap(), vec!["a".to_string()]);
        // Many events in one push and one event per push both decode in order.
        let mut events = Vec::new();
        for index in 0..2000 {
            let chunk = format!("data: {index}\n\n");
            events.extend(decoder.push(chunk.as_bytes()).unwrap());
        }
        assert_eq!(events.len(), 2000);
        assert_eq!(events[0], "0");
        assert_eq!(events[1999], "1999");
        let bulk: String = (0..500).map(|i| format!("data: {i}\n\n")).collect();
        let decoded = decoder.push(bulk.as_bytes()).unwrap();
        assert_eq!(decoded.len(), 500);
        assert_eq!(decoded[499], "499");
    }

    #[test]
    fn handles_multi_line_data_and_comments() {
        let mut decoder = SseDecoder::new();
        let events = decoder
            .push(b": keepalive\nevent: message\ndata: one\ndata: two\n\n")
            .unwrap();
        assert_eq!(events, vec!["one\ntwo".to_string()]);
    }

    #[test]
    fn handles_utf8_split_across_chunks() {
        let mut decoder = SseDecoder::new();
        let payload = "data: héllo\n\n".as_bytes();
        let split = 8;
        assert!(decoder.push(&payload[..split]).unwrap().is_empty());
        assert_eq!(
            decoder.push(&payload[split..]).unwrap(),
            vec!["héllo".to_string()]
        );
    }

    #[test]
    fn rejects_invalid_utf8() {
        let mut decoder = SseDecoder::new();
        let error = decoder.push(&[0xff, 0xfe, b'\n', b'\n']).unwrap_err();
        assert!(error.to_string().contains("invalid UTF-8"));
    }
}
