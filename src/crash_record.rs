//! Bounded, versioned crash records shared by RTC retention and flash storage.
//!
//! Layout (little endian):
//! `magic[4] checksum[4] build[8] uptime_us[8] frames[4] text_len[4] pcs[4 * MAX_FRAMES] text`.
//! The checksum covers everything after itself.
use core::fmt::{self, Write};

pub const RECORD_SIZE: usize = 1024;
pub const MAX_FRAMES: usize = 16;
pub const MAGIC: [u8; 4] = *b"XCR1";
const BUILD: usize = 8;
const UPTIME: usize = 16;
const FRAMES: usize = 24;
const TEXT_LEN: usize = 28;
const PCS: usize = 32;
const TEXT: usize = PCS + 4 * MAX_FRAMES;
pub const TEXT_CAPACITY: usize = RECORD_SIZE - TEXT;

// Flash programming needs word-aligned, internal-RAM source buffers.
#[repr(align(4))]
#[derive(Clone)]
pub struct Record {
    pub bytes: [u8; RECORD_SIZE],
}

impl Record {
    /// Build a record; frames beyond `MAX_FRAMES` and text beyond
    /// `TEXT_CAPACITY` are dropped (text at a UTF-8 boundary).
    pub const EMPTY: Self = Self {
        bytes: [0; RECORD_SIZE],
    };

    #[cfg(test)]
    pub fn new(
        build: u64,
        uptime_us: u64,
        frames: impl IntoIterator<Item = u32>,
        message: fmt::Arguments<'_>,
    ) -> Self {
        let mut record = Self::EMPTY;
        record.fill(build, uptime_us, frames, message);
        record
    }

    /// Overwrite this record in place, without a 1 KiB temporary: the panic
    /// handler may run with little stack left.
    pub fn fill(
        &mut self,
        build: u64,
        uptime_us: u64,
        frames: impl IntoIterator<Item = u32>,
        message: fmt::Arguments<'_>,
    ) {
        self.bytes.fill(0);
        self.bytes[..4].copy_from_slice(&MAGIC);
        self.bytes[BUILD..BUILD + 8].copy_from_slice(&build.to_le_bytes());
        self.bytes[UPTIME..UPTIME + 8].copy_from_slice(&uptime_us.to_le_bytes());
        let mut count = 0;
        for pc in frames.into_iter().take(MAX_FRAMES) {
            let at = PCS + 4 * count;
            self.bytes[at..at + 4].copy_from_slice(&pc.to_le_bytes());
            count += 1;
        }
        self.bytes[FRAMES..FRAMES + 4].copy_from_slice(&(count as u32).to_le_bytes());
        let _ = self.write_fmt(message);
        self.seal();
    }

    pub fn decode(bytes: [u8; RECORD_SIZE]) -> Option<Self> {
        let record = Self { bytes };
        if record.bytes[..4] != MAGIC
            || record.word(4) != checksum(&record.bytes[8..])
            || record.word(FRAMES) as usize > MAX_FRAMES
            || record.text_len() > TEXT_CAPACITY
            || core::str::from_utf8(&record.bytes[TEXT..TEXT + record.text_len()]).is_err()
        {
            return None;
        }
        Some(record)
    }

    pub fn build(&self) -> u64 {
        self.dword(BUILD)
    }

    pub fn uptime_us(&self) -> u64 {
        self.dword(UPTIME)
    }

    /// Program counters of the call chain at the panic, innermost first.
    pub fn frames(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.word(FRAMES) as usize).map(|index| self.word(PCS + 4 * index))
    }

    pub fn message(&self) -> &str {
        core::str::from_utf8(&self.bytes[TEXT..TEXT + self.text_len()])
            .expect("crash text is validated UTF-8")
    }

    fn seal(&mut self) {
        let checksum = checksum(&self.bytes[8..]);
        self.bytes[4..8].copy_from_slice(&checksum.to_le_bytes());
    }

    fn text_len(&self) -> usize {
        self.word(TEXT_LEN) as usize
    }

    fn word(&self, offset: usize) -> u32 {
        u32::from_le_bytes(
            self.bytes[offset..offset + 4]
                .try_into()
                .expect("fixed record field"),
        )
    }

    fn dword(&self, offset: usize) -> u64 {
        u64::from_le_bytes(
            self.bytes[offset..offset + 8]
                .try_into()
                .expect("fixed record field"),
        )
    }
}

impl Write for Record {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let length = self.text_len();
        let mut count = text.len().min(TEXT_CAPACITY - length);
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        self.bytes[TEXT + length..TEXT + length + count].copy_from_slice(&text.as_bytes()[..count]);
        self.bytes[TEXT_LEN..TEXT_LEN + 4]
            .copy_from_slice(&((length + count) as u32).to_le_bytes());
        if count < text.len() {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

// FNV-1a detects torn/corrupted records; this is not an authentication mechanism.
fn checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{string::String, vec::Vec};

    #[test]
    fn round_trip_retains_context_frames_and_utf8() {
        let record = Record::new(
            42,
            123_456,
            [0x4200_1000, 0x4200_2000],
            format_args!("panicked at src/x.rs:1:2: é failed"),
        );
        let decoded = Record::decode(record.bytes).unwrap();
        assert_eq!(decoded.build(), 42);
        assert_eq!(decoded.uptime_us(), 123_456);
        assert_eq!(
            decoded.frames().collect::<Vec<_>>(),
            [0x4200_1000, 0x4200_2000]
        );
        assert_eq!(decoded.message(), "panicked at src/x.rs:1:2: é failed");
    }

    #[test]
    fn bounds_frames_and_text() {
        let record = Record::new(0, 0, 0..100, format_args!("{}", "é".repeat(600)));
        let decoded = Record::decode(record.bytes).unwrap();
        assert_eq!(decoded.frames().count(), MAX_FRAMES);
        assert_eq!(decoded.message().len(), TEXT_CAPACITY);
        assert!(decoded.message().chars().all(|c| c == 'é'));
        let text: String = "x".repeat(TEXT_CAPACITY - 1);
        let record = Record::new(0, 0, [], format_args!("{text}é"));
        assert_eq!(Record::decode(record.bytes).unwrap().message(), text);
    }

    #[test]
    fn rejects_erased_torn_and_corrupted_records() {
        assert!(Record::decode([0xff; RECORD_SIZE]).is_none());
        assert!(Record::decode([0; RECORD_SIZE]).is_none());
        let original = Record::new(7, 9, [1, 2, 3], format_args!("read failed")).bytes;
        for index in 0..RECORD_SIZE {
            let mut corrupted = original;
            corrupted[index] ^= 0x80;
            assert!(Record::decode(corrupted).is_none(), "byte {index}");
        }
        for count in 0..RECORD_SIZE {
            let mut torn = [0xff; RECORD_SIZE];
            torn[..count].copy_from_slice(&original[..count]);
            assert!(Record::decode(torn).is_none(), "prefix {count}");
        }
    }

    #[test]
    fn rejects_invalid_fields_even_with_valid_checksum() {
        for (offset, value) in [(FRAMES, MAX_FRAMES as u32 + 1), (TEXT_LEN, 999)] {
            let mut record = Record::new(0, 0, [], format_args!("ok"));
            record.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            record.seal();
            assert!(Record::decode(record.bytes).is_none());
        }
        let mut record = Record::new(0, 0, [], format_args!("ok"));
        record.bytes[TEXT] = 0xff;
        record.seal();
        assert!(Record::decode(record.bytes).is_none());
    }
}
