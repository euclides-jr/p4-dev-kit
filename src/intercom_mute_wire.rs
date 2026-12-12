//! Shared with the NanoPi PCM bridge. Spare bytes must be zero.

pub(crate) const LEN: usize = 16;
pub(crate) const MIC: u32 = 1;
pub(crate) const SPEAKER: u32 = 2;
pub(crate) const FLAGS: u32 = MIC | SPEAKER;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Update {
    pub session: u32,
    /// The low two bits are mute flags. The rest are the change counter.
    pub state: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    Set = 1,
    Ack = 2,
}

impl Update {
    pub(crate) fn encode(self, kind: Kind) -> [u8; LEN] {
        let mut bytes = *b"IMUT\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        bytes[5] = kind as u8;
        bytes[8..12].copy_from_slice(&self.session.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.state.to_le_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8], kind: Kind) -> Option<Self> {
        if bytes.len() != LEN || bytes[..8] != [b'I', b'M', b'U', b'T', 1, kind as u8, 0, 0] {
            return None;
        }
        Some(Self {
            session: u32::from_le_bytes(bytes[8..12].try_into().ok()?),
            state: u32::from_le_bytes(bytes[12..16].try_into().ok()?),
        })
    }
}
