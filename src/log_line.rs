//! Fixed-size UTF-8 log records, with no allocation in producers.
use core::fmt::{self, Write};

/// Bytes per record, including the sequence/time prefix.
pub const CAPACITY: usize = 384;
#[derive(Clone)]
pub struct Record {
    pub bytes: [u8; CAPACITY],
    pub len: usize,
}
impl Default for Record {
    fn default() -> Self {
        Self::new()
    }
}
impl Record {
    pub fn new() -> Self {
        Self {
            bytes: [0; CAPACITY],
            len: 0,
        }
    }
}
impl Record {
    pub fn as_str(&self) -> &str {
        // write_str only copies whole characters.
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}
impl Write for Record {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut count = text.len().min(self.bytes.len() - self.len);
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        self.bytes[self.len..self.len + count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncation_preserves_utf8_and_bounds() {
        let mut record = Record::new();
        record.write_str(&"x".repeat(383)).unwrap();
        record.write_str("é").unwrap();
        assert_eq!(record.len, 383);
        assert!(core::str::from_utf8(&record.bytes[..record.len]).is_ok());
        record.write_str("zmore").unwrap();
        assert_eq!(record.len, 384);
    }
}
