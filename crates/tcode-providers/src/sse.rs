use tcode_core::ProviderError;

const MAX_SSE_BUFFER: usize = 1024 * 1024;

#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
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

        while let Some((boundary, separator_len)) = find_boundary(&self.buffer) {
            let event: Vec<u8> = self.buffer.drain(..boundary + separator_len).collect();
            if let Some(data) = parse_event(&event[..boundary])? {
                events.push(data);
            }
        }

        if self.buffer.len() > MAX_SSE_BUFFER {
            return Err(ProviderError::Sse(
                "SSE event exceeded the 1 MiB buffer cap".to_string(),
            ));
        }
        Ok(events)
    }
}

fn find_boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    let mut index = 0;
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
