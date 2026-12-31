use core::cell::RefCell;

use super::{
    playback::{Playback, Volume},
    timebase::Transform,
};

pub use super::playback::FRAME_BYTES;

const CAPACITY: usize = 3 * 1024 * 1024;
pub const ADVERTISED_CAPACITY: usize = 576_000;
const TCP_RX_BYTES: usize = 64 * 1024;
const TCP_TX_BYTES: usize = 4 * 1024;
const MESSAGE_BYTES: usize = 16 * 1024;
const TX_FRAME_BYTES: usize = 1024;
pub const PSRAM_BYTES: usize = CAPACITY + TCP_RX_BYTES + TCP_TX_BYTES + TX_FRAME_BYTES;
pub const CRYPTO_BYTES: usize = 2 * MESSAGE_BYTES;

pub struct Buffers {
    pub tcp_rx: &'static mut [u8],
    pub tcp_tx: &'static mut [u8],
    pub frame: &'static mut [u8],
    pub plaintext: &'static mut [u8],
    pub tx_frame: &'static mut [u8],
}

struct Queue {
    playback: Playback,
    clock: Option<Transform>,
    gain: i32,
    volume: Volume,
    generation: u32,
}

static BUFFERS: critical_section::Mutex<RefCell<Option<Buffers>>> =
    critical_section::Mutex::new(RefCell::new(None));

static QUEUE: critical_section::Mutex<RefCell<Option<Queue>>> =
    critical_section::Mutex::new(RefCell::new(None));

pub fn init(memory: &'static mut [u8], crypto: &'static mut [u8]) {
    let (bytes, buffers) = memory.split_at_mut(CAPACITY);
    let (tcp_rx, buffers) = buffers.split_at_mut(TCP_RX_BYTES);
    let (tcp_tx, tx_frame) = buffers.split_at_mut(TCP_TX_BYTES);
    let (frame, plaintext) = crypto.split_at_mut(MESSAGE_BYTES);
    let queue = Queue {
        playback: Playback::new(bytes),
        clock: None,
        gain: 2048,
        volume: Volume::new(2048),
        generation: 0,
    };
    critical_section::with(|cs| {
        BUFFERS.borrow_ref_mut(cs).replace(Buffers {
            tcp_rx,
            tcp_tx,
            frame,
            plaintext,
            tx_frame,
        });
        QUEUE.borrow_ref_mut(cs).replace(queue);
    });
}

pub fn take_buffers() -> Option<Buffers> {
    critical_section::with(|cs| BUFFERS.borrow_ref_mut(cs).take())
}

pub fn enabled() -> bool {
    critical_section::with(|cs| QUEUE.borrow_ref(cs).is_some())
}

fn update<R>(f: impl FnOnce(&mut Queue) -> R) -> R {
    critical_section::with(|cs| {
        // Both tasks are started only after the board initializes the queue.
        f(QUEUE
            .borrow_ref_mut(cs)
            .as_mut()
            .expect("Sendspin PCM initialized"))
    })
}

pub fn reset() {
    update(|q| {
        q.playback.reset();
        q.generation = q.generation.wrapping_add(1);
        q.clock = None;
    });
}

pub fn clear() {
    update(|q| {
        q.playback.reset();
        q.generation = q.generation.wrapping_add(1);
    });
}

pub fn cut(timestamp: i64) {
    update(|q| q.playback.cut(timestamp));
}

pub fn set_clock(clock: Option<Transform>) {
    update(|q| q.clock = clock);
}

pub fn push(data: &[u8], timestamp: i64) -> bool {
    if !update(|q| q.playback.can_push(data.len())) {
        return false;
    }
    // These operations are synchronous and the session is the only producer.
    // The consumer can release published bytes without moving the write tail.
    for (index, part) in data.chunks(384).enumerate() {
        update(|q| q.playback.write_unpublished(index * 384, part));
    }
    update(|q| q.playback.publish(data.len(), timestamp));
    true
}

pub fn set_volume(volume: u8, muted: bool) {
    update(|q| {
        q.gain = if muted {
            0
        } else {
            i32::from(volume).pow(2) * 32768 / 10_000
        };
    });
}

pub struct Status {
    pub first_time: Option<i64>,
    pub len: usize,
    pub generation: u32,
    pub gain: i32,
}

pub fn status() -> Status {
    update(|q| Status {
        first_time: q
            .clock
            .and_then(|clock| clock.client_time(q.playback.first_timestamp()?)),
        len: q.playback.len(),
        generation: q.generation,
        gain: q.gain,
    })
}

pub fn realign() {
    update(|q| q.playback.realign());
}

pub fn render(target: &mut [u8], play_at: i64) {
    update(|q| {
        if let Some(clock) = q.clock {
            q.playback.render_mapped(target, play_at, |server| {
                clock.client_time(server).unwrap_or(play_at)
            });
            q.volume.apply_mono(target, q.gain);
        } else {
            target.fill(0);
        }
    });
}
