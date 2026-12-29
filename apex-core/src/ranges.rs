/// HTTP Byte-Range parsing mirroring apex/apex_stream/ranges.py.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64, // inclusive
}

impl ByteRange {
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start) + 1
    }

    pub fn content_range_header(&self, total_size: u64) -> String {
        format!("bytes {}-{}/{}", self.start, self.end, total_size)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeError {
    NotSatisfiable,
}

/// Parses an HTTP `Range` header (e.g. `bytes=0-1023`, `bytes=500-`, `bytes=-500`).
pub fn parse_range(header: &str, total_size: u64) -> Result<ByteRange, RangeError> {
    if total_size == 0 {
        return Err(RangeError::NotSatisfiable);
    }
    let spec = header
        .trim()
        .strip_prefix("bytes=")
        .ok_or(RangeError::NotSatisfiable)?;
    let (start_s, end_s) = spec.split_once('-').ok_or(RangeError::NotSatisfiable)?;

    let (start, end) = if start_s.is_empty() {
        // Suffix range: bytes=-N
        let suffix = end_s.parse::<u64>().map_err(|_| RangeError::NotSatisfiable)?;
        if suffix == 0 {
            return Err(RangeError::NotSatisfiable);
        }
        let s = total_size.saturating_sub(suffix);
        (s, total_size - 1)
    } else if end_s.is_empty() {
        // Open-ended range: bytes=N-
        let s = start_s.parse::<u64>().map_err(|_| RangeError::NotSatisfiable)?;
        if s >= total_size {
            return Err(RangeError::NotSatisfiable);
        }
        (s, total_size - 1)
    } else {
        // Bounded range: bytes=N-M
        let s = start_s.parse::<u64>().map_err(|_| RangeError::NotSatisfiable)?;
        let e = end_s.parse::<u64>().map_err(|_| RangeError::NotSatisfiable)?;
        if s > e || s >= total_size {
            return Err(RangeError::NotSatisfiable);
        }
        (s, e.min(total_size - 1))
    };

    Ok(ByteRange { start, end })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bounded_open_and_suffix_ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Ok(ByteRange { start: 0, end: 99 }));
        assert_eq!(parse_range("bytes=500-", 1000), Ok(ByteRange { start: 500, end: 999 }));
        assert_eq!(parse_range("bytes=-100", 1000), Ok(ByteRange { start: 900, end: 999 }));
        assert_eq!(parse_range("bytes=1200-", 1000), Err(RangeError::NotSatisfiable));
        assert_eq!(
            ByteRange { start: 0, end: 99 }.content_range_header(1000),
            "bytes 0-99/1000"
        );
    }
}
