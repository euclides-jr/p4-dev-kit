//! Receives room audio over UDP from one fixed sender (the Intercom PCM bridge
//! on the NanoPi) and mixes it over Sendspin into the I²S output. The wire
//! format and jitter buffer are in `esp_audio_common::speaker_stream`.
use core::{
    alloc::Layout,
    cell::RefCell,
    net::Ipv4Addr,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};
use critical_section::Mutex;
use embassy_executor::Spawner;
use embassy_net::{
    IpAddress, Stack,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_time::Instant;
use esp_audio_common::{
    mic_packet::PACKET_BYTES,
    speaker_stream::{self, JitterBuffer, Stats},
};

const DEFAULT_PORT: u16 = 5516;
/// Lowest and starting buffer target; it grows after underruns.
const DEFAULT_BUFFER_MS: usize = 60;
const MIN_BUFFER_MS: usize = 10;
const MAX_BUFFER_MS: usize = 250;
/// 500 ms of stereo PCM16, in PSRAM: twice the largest target.
const RING_FRAMES: usize = speaker_stream::SAMPLE_RATE as usize / 2;
const RING_BYTES: usize = RING_FRAMES * 4;
/// Datagrams queued in smoltcp between task wakeups, about 80 ms of mono.
const SOCKET_PACKETS: usize = 8;

static BUFFER: Mutex<RefCell<Option<JitterBuffer<'static>>>> = Mutex::new(RefCell::new(None));
/// Mirrors `JitterBuffer::is_playing` for the amplifier, without a lock.
static PLAYING: AtomicBool = AtomicBool::new(false);

/// Packets that were not from the configured sender or not valid `XSPK`.
static REJECTED: AtomicU32 = AtomicU32::new(0);
/// Longest time between accepted packets since the last `diagnostics` call,
/// in µs: network jitter as seen by the board.
static MAX_GAP_US: AtomicU32 = AtomicU32::new(0);

/// Adds room audio to an output block (stereo PCM16), if enabled.
pub fn mix(block: &mut [u8]) {
    critical_section::with(|cs| {
        if let Some(buffer) = BUFFER.borrow_ref_mut(cs).as_mut() {
            buffer.mix(block);
            PLAYING.store(buffer.is_playing(), Ordering::Relaxed);
        }
    });
}

/// Room audio is being played (a call is active).
pub fn is_playing() -> bool {
    PLAYING.load(Ordering::Relaxed)
}

pub struct Diagnostics {
    pub stats: Stats,
    pub level: usize,
    pub target: usize,
    pub rejected: u32,
    /// Longest gap between packets since the previous call.
    pub max_gap_us: u32,
}

/// Receiver statistics, if enabled.
pub fn diagnostics() -> Option<Diagnostics> {
    let (stats, level, target) = critical_section::with(|cs| {
        BUFFER
            .borrow_ref(cs)
            .as_ref()
            .map(|b| (b.stats, b.level(), b.target()))
    })?;
    Some(Diagnostics {
        stats,
        level,
        target,
        rejected: REJECTED.load(Ordering::Relaxed),
        max_gap_us: MAX_GAP_US.swap(0, Ordering::Relaxed),
    })
}

/// Starts the receiver if `SPEAKER_STREAM_SOURCE` is set.
pub fn start(spawner: Spawner, stack: Stack<'static>) {
    let Some(source) = option_env!("SPEAKER_STREAM_SOURCE") else {
        return;
    };
    let Ok(source) = source.parse::<Ipv4Addr>() else {
        log::warn!("SPEAKER_STREAM_SOURCE must be an IPv4 address; room audio disabled");
        return;
    };
    if !crate::sendspin::pcm::enabled() {
        log::warn!("Room audio needs the audio output (Sendspin buffers); disabled");
        return;
    }
    let port = option_env!("SPEAKER_STREAM_PORT")
        .and_then(|port| port.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    let buffer_ms = option_env!("SPEAKER_STREAM_BUFFER_MS")
        .and_then(|ms| ms.parse().ok())
        .unwrap_or(DEFAULT_BUFFER_MS)
        .clamp(MIN_BUFFER_MS, MAX_BUFFER_MS);
    let layout = Layout::from_size_align(RING_BYTES, 4).expect("fixed ring layout");
    // SAFETY: the allocation is checked for null, never freed, and only
    // reachable through the slice below.
    let ring = unsafe {
        let pointer =
            esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout);
        if pointer.is_null() {
            log::error!("Room audio: no PSRAM for the {RING_BYTES}-byte buffer");
            return;
        }
        pointer.write_bytes(0, RING_BYTES);
        core::slice::from_raw_parts_mut(pointer, RING_BYTES)
    };
    let frames = |ms: usize| ms * speaker_stream::SAMPLE_RATE as usize / 1000;
    let buffer = JitterBuffer::new(ring, frames(buffer_ms), frames(MAX_BUFFER_MS));
    critical_section::with(|cs| BUFFER.borrow_ref_mut(cs).replace(buffer));
    spawner.spawn(receive(stack, source, port, buffer_ms).expect("speaker task is spawned once"));
}

#[embassy_executor::task]
async fn receive(stack: Stack<'static>, source: Ipv4Addr, port: u16, buffer_ms: usize) {
    let mut rx_meta = [PacketMetadata::EMPTY; SOCKET_PACKETS];
    let mut rx_bytes = [0; SOCKET_PACKETS * PACKET_BYTES];
    let mut tx_meta = [PacketMetadata::EMPTY; 1];
    let mut tx_bytes = [0; 16];
    let mut socket = UdpSocket::new(
        stack,
        &mut rx_meta,
        &mut rx_bytes,
        &mut tx_meta,
        &mut tx_bytes,
    );
    if socket.bind(port).is_err() {
        log::error!("Room audio: cannot bind UDP port {port}");
        return;
    }
    log::info!(
        "Room audio: listening on UDP {port} for {source}, buffer {buffer_ms}-{MAX_BUFFER_MS} ms"
    );
    let mut reported = false;
    let mut last: Option<Instant> = None;
    loop {
        // Waiting has no bound: the sender is idle between calls.
        let accepted = socket
            .recv_from_with(|datagram, meta| {
                if meta.endpoint.addr != IpAddress::Ipv4(source) {
                    return false;
                }
                let Some(packet) = speaker_stream::parse(datagram) else {
                    return false;
                };
                critical_section::with(|cs| {
                    if let Some(buffer) = BUFFER.borrow_ref_mut(cs).as_mut() {
                        buffer.write(&packet);
                    }
                });
                true
            })
            .await;
        if !accepted {
            REJECTED.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let now = Instant::now();
        if let Some(last) = last {
            let gap = (now - last).as_micros().min(u64::from(u32::MAX)) as u32;
            MAX_GAP_US.fetch_max(gap, Ordering::Relaxed);
        }
        last = Some(now);
        if !reported {
            log::info!("Room audio: receiving from {source}");
            reported = true;
        }
    }
}
