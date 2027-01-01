//! Streams the ES8311 microphone (left) and the speaker reference for echo
//! cancellation (right) as PCM16 over UDP to a fixed receiver (the Intercom
//! PCM bridge). The wire format is `esp_audio_common::mic_packet`.
//!
//! I²S RX is clocked by TX (signal loopback), so capture only advances while
//! the playback task runs; with the intercom configured it always does.
use crate::sendspin::SAMPLE_RATE;
use core::{
    cell::RefCell,
    net::Ipv4Addr,
    sync::atomic::{AtomicU32, Ordering},
};
use critical_section::Mutex;
use embassy_executor::Spawner;
use embassy_net::{
    Stack,
    udp::{PacketMetadata, UdpSocket},
};
use esp_firmware_common::intercom_hello::{self, BoardHello};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_audio_common::mic_packet::{self, Layout, PACKET_BYTES, Packetizer};
use esp_hal::{Blocking, i2s::master::I2sRx};

const DEFAULT_PORT: u16 = 5515;
const DEFAULT_SPEAKER_PORT: u16 = 5516;
/// One I²S frame from the ES8311: two 16-bit slots, microphone and reference.
const FRAME_BYTES: usize = 4;
/// 5 ms of frames per DMA descriptor.
const CHUNK_BYTES: usize = SAMPLE_RATE as usize / 200 * FRAME_BYTES;
/// 80 ms of capture, as for playback, so a busy executor does not overrun.
const DMA_BYTES: usize = 16 * CHUNK_BYTES;
const POLL: Duration = Duration::from_millis(4);
/// No new samples for this long means the DMA ring overran or TX (and with
/// it the RX clocks) restarted; either way the transfer is restarted.
const STALL: Duration = Duration::from_millis(100);
/// Datagrams buffered in smoltcp: 320 ms of stereo audio, enough to ride out
/// Wi-Fi transmit stalls of about 200 ms.
const SOCKET_PACKETS: usize = 64;
/// Do not wait for room in a full queue: packets are 5 ms apart, so waiting
/// would let the DMA ring overrun. The packet is dropped instead.
const SEND_TIMEOUT: Duration = Duration::from_ticks(0);

static RX: Mutex<RefCell<Option<I2sRx<'static, Blocking>>>> = Mutex::new(RefCell::new(None));
static SENT: AtomicU32 = AtomicU32::new(0);
static DROPPED: AtomicU32 = AtomicU32::new(0);
static RESTARTS: AtomicU32 = AtomicU32::new(0);

/// Packets sent, packets dropped, and capture restarts since boot.
pub fn diagnostics() -> (u32, u32, u32) {
    (
        SENT.load(Ordering::Relaxed),
        DROPPED.load(Ordering::Relaxed),
        RESTARTS.load(Ordering::Relaxed),
    )
}

/// Hand over I²S RX at boot; [`start`] takes it once the network is up.
pub fn provide(rx: I2sRx<'static, Blocking>) {
    critical_section::with(|cs| RX.borrow_ref_mut(cs).replace(rx));
}

/// Starts streaming if `MIC_STREAM_IP` is set and RX was provided.
pub fn start(spawner: Spawner, stack: Stack<'static>) {
    let Some(ip) = option_env!("MIC_STREAM_IP") else {
        return;
    };
    let Ok(address) = ip.parse::<Ipv4Addr>() else {
        log::warn!("MIC_STREAM_IP must be an IPv4 address; microphone streaming disabled");
        return;
    };
    let port = option_env!("MIC_STREAM_PORT")
        .and_then(|port| port.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    let Some(rx) = critical_section::with(|cs| RX.borrow_ref_mut(cs).take()) else {
        log::warn!("Microphone streaming needs the audio codec; disabled");
        return;
    };
    spawner.spawn(stream(stack, rx, address, port).expect("mic task is spawned once"));
}

#[embassy_executor::task]
async fn stream(
    stack: Stack<'static>,
    mut rx: I2sRx<'static, Blocking>,
    address: Ipv4Addr,
    port: u16,
) {
    let mut buffer = esp_hal::dma_rx_stream_buffer!(DMA_BYTES, CHUNK_BYTES);
    // Room for the Intercom bridge's discovery replies.
    let mut rx_meta = [PacketMetadata::EMPTY; intercom_hello::RX_PACKETS];
    let mut rx_bytes = [0; intercom_hello::RX_BYTES];
    let mut tx_meta = [PacketMetadata::EMPTY; SOCKET_PACKETS];
    let Some(mut tx_bytes) = crate::board::allocate_buffer(
        SOCKET_PACKETS * PACKET_BYTES,
        esp_alloc::MemoryCapability::External,
    ) else {
        log::error!("Microphone streaming: no PSRAM for the UDP queue");
        return;
    };
    let mut socket = UdpSocket::new(
        stack,
        &mut rx_meta,
        &mut rx_bytes,
        &mut tx_meta,
        &mut tx_bytes,
    );
    if socket.bind(0).is_err() {
        return;
    }
    // `audio` has the codec put the DAC input in the right slot.
    let mut packetizer = Packetizer::new(Layout::Stereo, SAMPLE_RATE);
    stack.wait_config_up().await;
    let speaker_port = option_env!("SPEAKER_STREAM_PORT")
        .and_then(|port| port.parse().ok())
        .unwrap_or(DEFAULT_SPEAKER_PORT);
    let mut hello = BoardHello::new(
        option_env!("SENDSPIN_IDENTITY_KEY"),
        "p4-dev-kit",
        speaker_port,
        (address, port),
    );
    log::info!("Microphone streaming to {address}:{port}: mic + speaker reference, {SAMPLE_RATE} Hz, PCM16");
    let heartbeat = &crate::watchdog::MIC;
    let mut reported_progress = false;
    loop {
        let mut transfer = rx
            .read(buffer)
            .map_err(|(error, _, _)| error)
            .expect("fixed ES8311 RX DMA configuration");
        packetizer.restart();
        // A 16-bit stereo frame split across DMA descriptors.
        let mut carry = [0u8; FRAME_BYTES];
        let mut carry_len = 0;
        let mut last_data = Instant::now();
        while last_data.elapsed() < STALL {
            heartbeat.beat();
            loop {
                let consumed = {
                    let data = transfer.peek();
                    if data.is_empty() {
                        break;
                    }
                    let mut taken = 0;
                    while taken < data.len() && !packetizer.is_full() {
                        let take = (FRAME_BYTES - carry_len).min(data.len() - taken);
                        carry[carry_len..carry_len + take]
                            .copy_from_slice(&data[taken..taken + take]);
                        carry_len += take;
                        taken += take;
                        if carry_len == FRAME_BYTES {
                            carry_len = 0;
                            // The packetizer takes PCM16 in the upper half of 32-bit slots.
                            let slots = [0, 0, carry[0], carry[1], 0, 0, carry[2], carry[3]];
                            let fed = packetizer.feed(&slots);
                            debug_assert_eq!(fed, mic_packet::FRAME_BYTES);
                        }
                    }
                    taken
                };
                transfer.consume(consumed);
                last_data = Instant::now();
                if !reported_progress {
                    log::info!("Microphone I2S DMA is advancing");
                    reported_progress = true;
                }
                if packetizer.is_full() {
                    let pending = transfer.available_bytes() / FRAME_BYTES;
                    let captured = packetizer.first_frame_us(last_data.as_micros(), pending);
                    let packet = packetizer.take(captured);
                    if crate::intercom_audio::mic_muted() {
                        packetizer.restart();
                        continue;
                    }
                    let sent =
                        with_timeout(SEND_TIMEOUT, socket.send_to(packet, (address, port))).await;
                    let counter = if matches!(sent, Ok(Ok(()))) {
                        &SENT
                    } else {
                        &DROPPED
                    };
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            }
            if let Some(hello) = &mut hello {
                hello.service(&socket).await;
            }
            Timer::after(POLL).await;
        }
        (rx, buffer) = transfer.stop();
        // Recreate the buffer to reset the HAL's read cursor, as for playback.
        let (descriptors, data) = buffer.split();
        buffer = esp_hal::dma::DmaRxStreamBuf::new(descriptors, data)
            .expect("rebuild ES8311 RX DMA ring after stop");
        RESTARTS.fetch_add(1, Ordering::Relaxed);
        heartbeat.beat();
    }
}
