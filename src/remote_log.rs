//! `log` backend that prints to serial and copies each record to a best-effort
//! UDP queue. Producers on either core never await or allocate.
use crate::{log_line, sendspin::pcm};
use core::{
    fmt::{self, Write},
    net::Ipv4Addr,
    sync::atomic::{AtomicU32, Ordering},
};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::{
    Stack,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};
use embassy_time::{Duration, Ticker, with_timeout};
use log_line::Record;

const DEFAULT_PORT: u16 = 5514;
/// Boot logs ~40 records (more with a stored crash) before Wi-Fi is up; they wait here.
const QUEUE_RECORDS: usize = 48;
/// Datagrams buffered in smoltcp while ARP resolves the receiver.
const SOCKET_RECORDS: usize = 4;
const SEND_TIMEOUT: Duration = Duration::from_millis(20);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(1);
const METRICS_INTERVAL: Duration = Duration::from_secs(10);

static RECORDS: Channel<CriticalSectionRawMutex, Record, QUEUE_RECORDS> = Channel::new();
static SEQUENCE: AtomicU32 = AtomicU32::new(0);
static LOST: AtomicU32 = AtomicU32::new(0);
static LOGGER: Logger = Logger;

fn destination() -> Option<Ipv4Addr> {
    option_env!("REMOTE_LOG_IP").and_then(|ip| ip.parse().ok())
}

/// Install the logger. The level is the global part of `ESP_LOG`
/// (for example `info` in `info,esp_hosted=warn`); per-target filters are
/// ignored. Other crates log only warnings and errors.
pub fn init() {
    let level = option_env!("ESP_LOG")
        .unwrap_or("info")
        .split(',')
        .find(|part| !part.contains('='))
        .and_then(|level| level.trim().parse().ok())
        .unwrap_or(log::LevelFilter::Info);
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(level);
    }
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
            && (metadata.level() <= log::Level::Warn
                || metadata.target().starts_with("p4_dev_kit"))
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        esp_println::println!("{} - {}", record.level(), record.args());
        enqueue(record.level(), *record.args());
    }

    fn flush(&self) {}
}

fn enqueue(level: log::Level, args: fmt::Arguments<'_>) {
    if destination().is_none() {
        return;
    }
    let mut line = Record::new();
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    // The HAL clock works before the scheduler starts, unlike embassy-time.
    let uptime = esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros();
    let _ = write!(
        line,
        "seq={sequence} t_us={uptime} log_lost={} {level} ",
        LOST.load(Ordering::Relaxed)
    );
    let _ = line.write_fmt(args);
    if RECORDS.try_send(line).is_err() {
        LOST.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn start(spawner: Spawner, stack: Stack<'static>) {
    let Some(address) = destination() else {
        if option_env!("REMOTE_LOG_IP").is_some() {
            log::warn!("REMOTE_LOG_IP must be an IPv4 address; remote logging disabled");
        }
        return;
    };
    let port = option_env!("REMOTE_LOG_PORT")
        .and_then(|port| port.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    spawner.spawn(send(stack, address, port).expect("remote log task is spawned once"));
}

#[embassy_executor::task]
async fn send(stack: Stack<'static>, address: Ipv4Addr, port: u16) {
    let mut rx_meta = [PacketMetadata::EMPTY; 1];
    let mut rx_bytes = [0; 64];
    let mut tx_meta = [PacketMetadata::EMPTY; SOCKET_RECORDS];
    let mut tx_bytes = [0; SOCKET_RECORDS * log_line::CAPACITY];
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
    // Records queued before the address is up wait here; later ones count as lost.
    stack.wait_config_up().await;
    let heartbeat = &crate::watchdog::REMOTE_LOG;
    log::info!("Remote logging to {address}:{port}");
    let mut ticker = Ticker::every(METRICS_INTERVAL);
    let mut resolved = false;
    loop {
        heartbeat.beat();
        match select(RECORDS.receive(), ticker.next()).await {
            Either::First(line) => {
                // Never let logging wait on an unavailable network indefinitely.
                let limit = if resolved {
                    SEND_TIMEOUT
                } else {
                    RESOLVE_TIMEOUT
                };
                let sent = with_timeout(
                    limit,
                    socket.send_to(&line.bytes[..line.len], (address, port)),
                )
                .await;
                if !matches!(sent, Ok(Ok(()))) {
                    LOST.fetch_add(1, Ordering::Relaxed);
                } else if !resolved {
                    // The first datagram leaves once ARP has resolved the receiver;
                    // until then, keep boot records queued instead of dropping them.
                    resolved = with_timeout(RESOLVE_TIMEOUT, socket.flush()).await.is_ok();
                }
            }
            Either::Second(()) => metrics(),
        }
    }
}

/// Periodic status, sent only to the UDP receiver to keep the serial log quiet.
fn metrics() {
    use esp_alloc::MemoryCapability::{External, Internal};
    let internal = esp_alloc::HEAP.free_caps(Internal.into());
    let internal_min = crate::watchdog::internal_min_free().unwrap_or(internal as u32);
    let psram = esp_alloc::HEAP.free_caps(External.into());
    let stack_unused = crate::stack::unused_bytes();
    let pcm_queued = if pcm::enabled() {
        pcm::status().len
    } else {
        0
    };
    let (mic_sent, mic_dropped, mic_restarts) = crate::mic::diagnostics();
    if let Some(speaker) = crate::speaker::diagnostics() {
        let stats = speaker.stats;
        enqueue(
            log::Level::Info,
            format_args!(
                "metrics spk_packets={} spk_late={} spk_underruns={} spk_resets={} spk_level_frames={} spk_target_frames={} spk_max_gap_us={} spk_rejected={} mic_sent={mic_sent} mic_dropped={mic_dropped} mic_restarts={mic_restarts}",
                stats.packets,
                stats.late,
                stats.underruns,
                stats.resets,
                speaker.level,
                speaker.target,
                speaker.max_gap_us,
                speaker.rejected,
            ),
        );
    }
    enqueue(
        log::Level::Info,
        format_args!(
            "metrics pcm_q_bytes={pcm_queued} internal_free={internal} internal_min={internal_min} psram_free={psram} stack_unused={stack_unused} log_queued={}",
            RECORDS.len()
        ),
    );
}
