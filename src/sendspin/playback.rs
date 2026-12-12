extern crate alloc;
use alloc::collections::VecDeque;

pub const SAMPLE_RATE: u32 = 48_000;
const RATE: usize = SAMPLE_RATE as usize;
pub const FRAME_BYTES: usize = 4;
const MAX_SEGMENTS: usize = 128;

#[derive(Clone, Copy)]
struct Segment {
    timestamp: i64,
    frames: usize,
    used: usize,
    started: bool,
}

pub struct Playback {
    bytes: &'static mut [u8],
    read: usize,
    len: usize,
    segments: VecDeque<Segment>,
    align: bool,
    repeat: usize,
    last: [u8; FRAME_BYTES],
    blend_next: bool,
    pub dropped: u64,
    pub inserted: u64,
    pub underruns: u64,
}

pub fn frame_time(frames: usize) -> i64 {
    (frames as i64 * 1_000_000) / RATE as i64
}

impl Playback {
    pub fn new(bytes: &'static mut [u8]) -> Self {
        Self {
            bytes,
            read: 0,
            len: 0,
            segments: VecDeque::with_capacity(MAX_SEGMENTS),
            align: true,
            repeat: 0,
            last: [0; 4],
            blend_next: false,
            dropped: 0,
            inserted: 0,
            underruns: 0,
        }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn can_push(&self, count: usize) -> bool {
        count != 0
            && count.is_multiple_of(4)
            && count <= self.bytes.len() - self.len
            && self.segments.len() < MAX_SEGMENTS
    }
    pub fn first_timestamp(&self) -> Option<i64> {
        self.segments
            .front()
            .map(|s| s.timestamp.saturating_add(frame_time(s.used)))
    }

    // Only the producer writes unpublished bytes. Consumer reads published segments.
    // The caller serializes these small copies; no allocation occurs here.
    pub fn write_unpublished(&mut self, offset: usize, data: &[u8]) {
        let write = (self.read + self.len + offset) % self.bytes.len();
        let first = data.len().min(self.bytes.len() - write);
        self.bytes[write..write + first].copy_from_slice(&data[..first]);
        self.bytes[..data.len() - first].copy_from_slice(&data[first..]);
    }
    pub fn publish(&mut self, count: usize, timestamp: i64) {
        assert!(self.can_push(count));
        self.segments.push_back(Segment {
            timestamp,
            frames: count / 4,
            used: 0,
            started: false,
        });
        self.len += count;
    }
    pub fn reset(&mut self) {
        self.len = 0;
        self.segments.clear();
        self.realign();
    }
    pub fn realign(&mut self) {
        self.align = true;
        self.repeat = 0;
        self.last = [0; 4];
        self.blend_next = false;
    }
    pub fn cut(&mut self, timestamp: i64) {
        while let Some(s) = self.segments.back().copied() {
            if s.timestamp.saturating_add(frame_time(s.frames)) <= timestamp {
                break;
            }
            let keep = ((timestamp.saturating_sub(s.timestamp).max(0) as u64)
                .saturating_mul(RATE as u64)
                / 1_000_000)
                .min(s.frames as u64) as usize;
            if keep <= s.used {
                self.len -= (s.frames - s.used) * 4;
                self.segments.pop_back();
            } else {
                self.len -= (s.frames - keep) * 4;
                self.segments.back_mut().unwrap().frames = keep;
                break;
            }
        }
        if self.len == 0 {
            self.reset();
        }
    }
    fn consume(&mut self, frames: usize) {
        let front = self.segments.front_mut().unwrap();
        assert!(frames <= front.frames - front.used);
        front.used += frames;
        self.read = (self.read + frames * 4) % self.bytes.len();
        self.len -= frames * 4;
        if front.used == front.frames {
            self.segments.pop_front();
        }
    }
    #[cfg(test)]
    pub fn render(&mut self, output: &mut [u8], play_at: i64) -> usize {
        self.render_mapped(output, play_at, |t| t)
    }

    pub fn render_mapped(
        &mut self,
        output: &mut [u8],
        play_at: i64,
        map: impl Fn(i64) -> i64,
    ) -> usize {
        output.fill(0);
        let mut consumed = 0;
        let mut index = 0;
        let frames = output.len() / 4;
        while index < frames {
            let at = play_at + frame_time(index);
            if self.repeat != 0 {
                let mut next = [0; 4];
                self.copy_queued(&mut next);
                let mixed = interpolate(self.last, next, (3 - self.repeat) as i32, 3);
                output[index * 4..index * 4 + 4].copy_from_slice(&mixed);
                self.repeat -= 1;
                self.inserted += 1;
                index += 1;
                continue;
            }
            let Some(head) = self.segments.front().copied() else {
                self.align = true;
                self.last = [0; 4];
                self.underruns += (frames - index) as u64;
                break;
            };
            if !head.started || self.align {
                let error =
                    map(head.timestamp.saturating_add(frame_time(head.used))).saturating_sub(at);
                if let Some(silence) = self.align_segment(head, error, frames - index) {
                    index += silence;
                    continue;
                }
            }
            let take = (head.frames - head.used).min(frames - index);
            let count = take * 4;
            let dest = &mut output[index * 4..index * 4 + count];
            self.copy_queued(dest);
            self.finish_block(dest);
            self.consume(take);
            consumed += count;
            index += take;
        }
        consumed
    }

    fn copy_queued(&self, target: &mut [u8]) {
        let count = target.len();
        let first = count.min(self.bytes.len() - self.read);
        target[..first].copy_from_slice(&self.bytes[self.read..self.read + first]);
        target[first..].copy_from_slice(&self.bytes[..count - first]);
    }

    fn finish_block(&mut self, output: &mut [u8]) {
        if self.blend_next {
            let next = output.first_chunk().copied().unwrap();
            output[..FRAME_BYTES].copy_from_slice(&interpolate(self.last, next, 1, 2));
            self.blend_next = false;
        }
        self.last = output.last_chunk().copied().unwrap();
    }

    // Some tells the caller to retry, after any silence inserted in this block.
    fn align_segment(&mut self, head: Segment, error: i64, remaining: usize) -> Option<usize> {
        let threshold = if self.align { 500 } else { 5_000 };
        if error > threshold {
            self.align = true;
            let silence = (error as u64)
                .saturating_mul(RATE as u64)
                .div_ceil(1_000_000)
                .min(remaining as u64) as usize;
            self.inserted += silence as u64;
            return Some(silence);
        }

        let available = head.frames - head.used;
        if error < -threshold {
            let skip = (error.unsigned_abs().saturating_mul(RATE as u64) / 1_000_000)
                .max(1)
                .min(available as u64) as usize;
            self.realign();
            self.consume(skip);
            self.dropped += skip as u64;
            return Some(0);
        }

        self.segments.front_mut().unwrap().started = true;
        if self.align {
            self.align = false;
        } else if error < -100 {
            let skip = 2.min(available);
            self.blend_next = true;
            self.consume(skip);
            self.dropped += skip as u64;
            return Some(0);
        } else if error > 100 {
            self.repeat = 2;
            return Some(0);
        }
        None
    }
}

fn interpolate(left: [u8; 4], right: [u8; 4], numerator: i32, denominator: i32) -> [u8; 4] {
    let mut out = [0; 4];
    for channel in 0..2 {
        let i = channel * 2;
        let a = i32::from(i16::from_le_bytes([left[i], left[i + 1]]));
        let b = i32::from(i16::from_le_bytes([right[i], right[i + 1]]));
        out[i..i + 2]
            .copy_from_slice(&((a + (b - a) * numerator / denominator) as i16).to_le_bytes());
    }
    out
}

pub struct Volume {
    current: i32,
}
impl Default for Volume {
    fn default() -> Self {
        Self { current: 2048 }
    }
}
impl Volume {
    pub fn apply_mono(&mut self, pcm: &mut [u8], target: i32) {
        if self.current == 0 && target == 0 {
            pcm.fill(0);
            return;
        }

        for frame in pcm.as_chunks_mut::<FRAME_BYTES>().0 {
            self.current += (target - self.current).clamp(-128, 128);
            let [l0, l1, r0, r1] = *frame;
            let left = i32::from(i16::from_le_bytes([l0, l1]));
            let right = i32::from(i16::from_le_bytes([r0, r1]));
            // Average at full precision before gain. Duplicate the result in
            // both I²S slots so the ES8311 can play either slot.
            let mixed = (((left + right) * self.current) >> 16) as i16;
            let [lo, hi] = mixed.to_le_bytes();
            *frame = [lo, hi, lo, hi];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn queue() -> Playback {
        Playback::new(alloc::boxed::Box::leak(
            alloc::vec![0;4096].into_boxed_slice(),
        ))
    }
    fn push(q: &mut Playback, value: i16, frames: usize, time: i64) {
        let mut data = alloc::vec![0;frames*4];
        for s in data.chunks_exact_mut(2) {
            s.copy_from_slice(&value.to_le_bytes());
        }
        assert!(q.can_push(data.len()));
        q.write_unpublished(0, &data);
        q.publish(data.len(), time);
    }
    fn value(b: &[u8]) -> i16 {
        i16::from_le_bytes([b[0], b[1]])
    }
    #[test]
    fn mono_mix_preserves_both_channels_without_overflow() {
        let mut volume = Volume { current: 32768 };
        for (left, right, expected) in [
            (20_000, 0, 10_000),
            (0, 20_000, 10_000),
            (i16::MAX, i16::MAX, i16::MAX),
            (i16::MIN, i16::MIN, i16::MIN),
            (20_000, -20_000, 0),
        ] {
            let [l0, l1] = left.to_le_bytes();
            let [r0, r1] = right.to_le_bytes();
            let mut frame = [l0, l1, r0, r1];
            volume.apply_mono(&mut frame, 32768);
            assert_eq!(value(&frame), expected);
            assert_eq!(value(&frame[2..]), expected);
        }
    }

    #[test]
    fn future_audio_waits() {
        let mut q = queue();
        push(&mut q, 100, 48, 1000);
        let mut out = [0; 192];
        assert_eq!(q.render(&mut out, 0), 0);
        assert_eq!(q.len(), 192);
        assert_eq!(q.render(&mut out, 1000), 192);
        assert_eq!(value(&out), 100);
    }
    #[test]
    fn late_prefix_keeps_following_chunk() {
        let mut q = queue();
        push(&mut q, 100, 96, 0);
        push(&mut q, 200, 48, 2000);
        let mut out = [0; 192];
        assert_eq!(q.render(&mut out, 1000), 192);
        assert_eq!(q.dropped, 48);
        assert_eq!(q.len(), 192);
        q.render(&mut out, 2000);
        assert_eq!(value(&out), 200);
    }
    #[test]
    fn timestamp_gap_does_not_flush_audio() {
        let mut q = queue();
        push(&mut q, 100, 48, 0);
        push(&mut q, 200, 48, 20000);
        let mut out = [0; 192];
        q.render(&mut out, 0);
        assert_eq!(q.render(&mut out, 1000), 0);
        assert_eq!(q.len(), 192);
        q.render(&mut out, 20000);
        assert_eq!(value(&out), 200);
    }
    #[test]
    fn underrun_recovers() {
        let mut q = queue();
        let mut out = [0; 192];
        q.render(&mut out, 0);
        push(&mut q, 123, 48, 1000);
        assert_eq!(q.render(&mut out, 1000), 192);
        assert_eq!(value(&out), 123);
    }
    #[test]
    fn unpublished_bytes_are_not_consumed() {
        let mut q = queue();
        q.write_unpublished(0, &[1; 192]);
        let mut out = [0; 192];
        assert_eq!(q.render(&mut out, 0), 0);
        assert!(out.iter().all(|v| *v == 0));
        q.publish(192, 1000);
        assert_eq!(q.render(&mut out, 1000), 192);
    }
    #[test]
    fn cut_keeps_prefix() {
        let mut q = queue();
        push(&mut q, 100, 96, 0);
        push(&mut q, 200, 48, 2000);
        q.cut(1000);
        assert_eq!(q.len(), 192);
        let mut out = [0; 192];
        q.render(&mut out, 0);
        assert_eq!(value(&out), 100);
        assert_eq!(q.len(), 0);
    }
    #[test]
    fn volume_changes_queued_samples_without_restart() {
        let mut v = Volume::default();
        let mut out = [0; 384 * 4];
        for s in out.chunks_exact_mut(2) {
            s.copy_from_slice(&12000i16.to_le_bytes());
        }
        v.apply_mono(&mut out, 0);
        assert_eq!(value(&out[out.len() - 4..]), 0);
        for s in out.chunks_exact_mut(2) {
            s.copy_from_slice(&12000i16.to_le_bytes());
        }
        v.apply_mono(&mut out, 32768);
        assert_eq!(value(&out[out.len() - 4..]), 12000);
    }
    #[test]
    fn publish_survives_consumer_during_copy() {
        let mut q = queue();
        push(&mut q, 100, 48, 0);
        let data = alloc::vec![2;384];
        q.write_unpublished(0, &data[..192]);
        let mut out = [0; 192];
        q.render(&mut out, 0);
        q.write_unpublished(192, &data[192..]);
        q.publish(384, 1000);
        q.render(&mut out, 1000);
        assert!(out.iter().all(|b| *b == 2));
        q.render(&mut out, 2000);
        assert!(out.iter().all(|b| *b == 2));
    }
    #[test]
    fn ring_wrap_preserves_frames() {
        let mut q = queue();
        let mut out = [0; 192];
        for n in 0..32 {
            push(&mut q, n, 48, n as i64 * 1000);
            assert_eq!(q.render(&mut out, n as i64 * 1000), 192);
            assert_eq!(value(&out), n);
        }
    }
    #[test]
    fn soft_drift_correction_is_bounded() {
        let mut q = queue();
        push(&mut q, 100, 48, 0);
        push(&mut q, 200, 48, 1250);
        let mut out = [0; 192];
        q.render(&mut out, 0);
        q.render(&mut out, 1000);
        assert_eq!(q.inserted, 2);
        assert_eq!(q.len(), 8);
        assert_eq!(q.dropped, 0);
    }
    #[test]
    fn future_hard_alignment_does_not_start_five_ms_early() {
        let mut q = queue();
        push(&mut q, 100, 48, 0);
        push(&mut q, 200, 48, 10000);
        let mut out = [0; 192];
        q.render(&mut out, 0);
        q.render(&mut out, 1000);
        assert_eq!(q.render(&mut out, 9000), 0);
        assert_eq!(q.len(), 192);
        assert_eq!(q.render(&mut out, 10000), 192);
    }
    #[test]
    fn queued_server_timestamps_use_latest_transform() {
        let mut q = queue();
        push(&mut q, 123, 48, 10000);
        let mut out = [0; 192];
        assert_eq!(q.render_mapped(&mut out, 0, |t| t - 5000), 0);
        assert_eq!(q.len(), 192);
        assert_eq!(q.render_mapped(&mut out, 1000, |t| t - 9000), 192);
        assert_eq!(value(&out), 123);
    }
    #[test]
    fn recovery_tolerates_sub_500us_error() {
        let mut q = queue();
        push(&mut q, 123, 48, 400);
        let mut out = [0; 192];
        assert_eq!(q.render(&mut out, 0), 192);
        assert_eq!(q.inserted, 0);
        assert_eq!(q.dropped, 0);
    }
    #[test]
    fn soft_insert_interpolates_instead_of_repeating() {
        let mut q = queue();
        push(&mut q, 0, 48, 0);
        push(&mut q, 3000, 48, 1250);
        let mut out = [0; 192];
        q.render(&mut out, 0);
        q.render(&mut out, 1000);
        assert_eq!(value(&out), 1000);
        assert_eq!(value(&out[4..]), 2000);
        assert_eq!(value(&out[8..]), 3000);
    }
    #[test]
    fn dma_restart_realigns_a_partly_consumed_segment() {
        let mut q = queue();
        push(&mut q, 100, 192, 0);
        let mut out = [0; 192];
        assert_eq!(q.render(&mut out, 0), 192);
        assert_eq!(q.first_timestamp(), Some(1000));
        q.realign();
        assert_eq!(q.render(&mut out, 3000), 192);
        assert_eq!(q.dropped, 96);
        assert_eq!(q.first_timestamp(), None);
    }

    #[test]
    fn multi_second_stall_recovers_without_erasing_future_audio() {
        let mut q = queue();
        push(&mut q, 100, 48, 0);
        let mut out = [0; 192];
        q.render(&mut out, 0);
        q.render(&mut out, 3_000_000);
        push(&mut q, 100, 48, 1_000_000);
        push(&mut q, 200, 48, 3_001_000);
        assert_eq!(q.render(&mut out, 3_001_000), 192);
        assert_eq!(value(&out), 200);
        assert_eq!(q.dropped, 48);
    }
}

#[cfg(test)]
mod reset_tests {
    use super::*;
    #[test]
    fn session_reset_discards_previous_stream_and_unpublished_audio() {
        let bytes = alloc::boxed::Box::leak(alloc::vec![0; 64].into_boxed_slice());
        let mut player = Playback::new(bytes);
        player.write_unpublished(0, &[1; 16]);
        player.publish(16, 0);
        player.reset();
        assert_eq!(player.len(), 0);
        assert!(player.can_push(64));
        let mut output = [0xff; 16];
        assert_eq!(player.render(&mut output, 0), 0);
        assert_eq!(output, [0; 16]);
    }
}
