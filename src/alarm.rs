//! Timer alarm state and PCM tone generation.
use core::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn start() {
    ACTIVE.store(true, Ordering::Release);
}

pub fn stop() {
    ACTIVE.store(false, Ordering::Release);
}

pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Generate a repeating three-note chime with a gentle attack and decay.
pub struct Tone {
    frame: u32,
}

impl Tone {
    pub const fn new() -> Self {
        Self { frame: 0 }
    }

    pub fn mix(&mut self, pcm: &mut [u8], enabled: bool) {
        if !enabled {
            self.frame = 0;
            return;
        }
        const NOTE_FRAMES: u32 = 19_200;
        const CYCLE_FRAMES: u32 = 120_000;
        const ATTACK_FRAMES: u32 = 480;
        // C5, E5, and G5 expressed as 32-bit phase increments at 48 kHz.
        const NOTES: [u32; 3] = [46_819_617, 58_988_691, 70_150_238];
        const SINE: [i16; 64] = [
            0, 803, 1598, 2378, 3135, 3862, 4551, 5197, 5793, 6333, 6811, 7225, 7568, 7839, 8035,
            8153, 8192, 8153, 8035, 7839, 7568, 7225, 6811, 6333, 5793, 5197, 4551, 3862, 3135,
            2378, 1598, 803, 0, -803, -1598, -2378, -3135, -3862, -4551, -5197, -5793, -6333,
            -6811, -7225, -7568, -7839, -8035, -8153, -8192, -8153, -8035, -7839, -7568, -7225,
            -6811, -6333, -5793, -5197, -4551, -3862, -3135, -2378, -1598, -803,
        ];
        for frame in pcm.as_chunks_mut::<4>().0 {
            let note = (self.frame / NOTE_FRAMES) as usize;
            let tone = if let Some(increment) = NOTES.get(note) {
                let elapsed = self.frame % NOTE_FRAMES;
                let phase = elapsed.wrapping_mul(*increment);
                let fundamental = i32::from(SINE[(phase >> 26) as usize]);
                let overtone = i32::from(SINE[(phase.wrapping_mul(2) >> 26) as usize]);
                let attack = elapsed.min(ATTACK_FRAMES);
                let envelope = attack * (NOTE_FRAMES - elapsed) / NOTE_FRAMES;
                (fundamental * 5 / 8 + overtone / 8) * envelope as i32 / ATTACK_FRAMES as i32
            } else {
                0
            };
            for sample in frame.as_chunks_mut::<2>().0 {
                let music = i32::from(i16::from_le_bytes(*sample));
                *sample =
                    ((music + tone).clamp(i16::MIN.into(), i16::MAX.into()) as i16).to_le_bytes();
            }
            self.frame = (self.frame + 1) % CYCLE_FRAMES;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Tone;

    #[test]
    fn tone_mixes_into_stereo_and_stops_without_changing_pcm() {
        let mut tone = Tone::new();
        let mut pcm = [0; 4 * 480];
        tone.mix(&mut pcm, true);
        assert!(pcm.iter().any(|byte| *byte != 0));
        assert!(
            pcm.as_chunks::<4>()
                .0
                .iter()
                .all(|frame| frame[..2] == frame[2..])
        );
        let mut unchanged = [0x12; 64];
        tone.mix(&mut unchanged, false);
        assert_eq!(unchanged, [0x12; 64]);
        assert_eq!(tone.frame, 0);
    }

    #[test]
    fn tone_saturates_when_mixed_with_loud_audio() {
        let mut tone = Tone::new();
        let mut pcm = [0; 4 * 480];
        for sample in pcm.as_chunks_mut::<2>().0 {
            *sample = i16::MAX.to_le_bytes();
        }
        tone.mix(&mut pcm, true);
        assert!(
            pcm.as_chunks::<2>()
                .0
                .iter()
                .all(|sample| i16::from_le_bytes(*sample) >= 26_000)
        );
    }
}
