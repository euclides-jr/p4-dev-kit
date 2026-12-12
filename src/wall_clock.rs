//! Keep the display clock synchronized over SNTP and advance it with monotonic time.

use core::cell::Cell;

use embassy_futures::select::select;
use embassy_net::{
    IpEndpoint, Stack,
    dns::DnsQueryType,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_hal::rng::Rng;
use static_cell::ConstStaticCell;

const NTP_SERVER: &str = env!("NTP_SERVER");
const NTP_PACKET_LEN: usize = 48;
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
// Unfold the 32-bit NTP seconds field into the era starting at 2020-01-01.
const NTP_2020: u64 = NTP_UNIX_OFFSET + 1_577_836_800;

#[derive(Clone, Copy)]
struct TimeSample {
    unix_ms: u64,
    received_at: Instant,
}

static TIME_SAMPLE: critical_section::Mutex<Cell<Option<TimeSample>>> =
    critical_section::Mutex::new(Cell::new(None));

pub(crate) fn unix_minute() -> Option<i64> {
    let sync = critical_section::with(|cs| TIME_SAMPLE.borrow(cs).get())?;
    Some(((sync.unix_ms + sync.received_at.elapsed().as_millis()) / 60_000) as i64)
}

struct Buffers {
    rx_meta: [PacketMetadata; 2],
    tx_meta: [PacketMetadata; 1],
    rx: [u8; 256],
    tx: [u8; NTP_PACKET_LEN],
    reply: [u8; 256],
}

#[embassy_executor::task]
pub(crate) async fn synchronize(stack: Stack<'static>) {
    static BUFFERS: ConstStaticCell<Buffers> = ConstStaticCell::new(Buffers {
        rx_meta: [PacketMetadata::EMPTY; 2],
        tx_meta: [PacketMetadata::EMPTY; 1],
        rx: [0; 256],
        tx: [0; NTP_PACKET_LEN],
        reply: [0; 256],
    });
    let buffers = BUFFERS.take();
    loop {
        stack.wait_config_up().await;
        let result = with_timeout(Duration::from_secs(8), async {
            let target = time_server(stack).await?;
            request_time(stack, target, buffers).await
        })
        .await
        .map_err(|_| "timeout")
        .flatten();
        let interval = match result {
            Ok(sync) => {
                critical_section::with(|cs| TIME_SAMPLE.borrow(cs).set(Some(sync)));
                Duration::from_secs(3600)
            }
            Err(reason) => {
                log::debug!("Wall clock sync with {NTP_SERVER} failed: {reason}");
                Duration::from_secs(30)
            }
        };
        // Refresh promptly after connectivity returns, even if an hourly sync was pending.
        select(Timer::after(interval), stack.wait_config_down()).await;
    }
}

async fn time_server(stack: Stack<'_>) -> Result<IpEndpoint, &'static str> {
    let addresses = stack
        .dns_query(NTP_SERVER, DnsQueryType::A)
        .await
        .map_err(|_| "DNS lookup failed")?;
    let address = *addresses.first().ok_or("no server address")?;
    Ok(IpEndpoint::new(address, 123))
}

async fn request_time(
    stack: Stack<'_>,
    target: IpEndpoint,
    buffers: &mut Buffers,
) -> Result<TimeSample, &'static str> {
    let mut socket = UdpSocket::new(
        stack,
        &mut buffers.rx_meta,
        &mut buffers.rx,
        &mut buffers.tx_meta,
        &mut buffers.tx,
    );
    socket.bind(0).map_err(|_| "bind failed")?;

    let mut request = [0; NTP_PACKET_LEN];
    request[0] = 0x23; // NTP version 4, client mode.
    let mut nonce = [0; 8];
    Rng::new().read(&mut nonce);
    request[40..48].copy_from_slice(&nonce);
    let sent_at = Instant::now();
    socket
        .send_to(&request, target)
        .await
        .map_err(|_| "request send failed")?;

    loop {
        let (size, from) = socket
            .recv_from(&mut buffers.reply)
            .await
            .map_err(|_| "response truncated")?;
        let received_at = Instant::now();
        if from.endpoint == target
            && let Some(unix_ms) = transmit_time_ms(&buffers.reply[..size], nonce)
        {
            // Adjust for approximately half the round-trip time.
            let delay_ms = (received_at - sent_at).as_millis() / 2;
            return Ok(TimeSample {
                unix_ms: unix_ms + delay_ms,
                received_at,
            });
        }
    }
}

fn transmit_time_ms(reply: &[u8], nonce: [u8; 8]) -> Option<u64> {
    let reply: &[u8; NTP_PACKET_LEN] = reply.get(..NTP_PACKET_LEN)?.try_into().ok()?;
    let leap = reply[0] >> 6;
    let version = (reply[0] >> 3) & 7;
    let mode = reply[0] & 7;
    if leap == 3
        || !matches!(version, 3 | 4)
        || mode != 4
        || !(1..=15).contains(&reply[1])
        || reply[24..32] != nonce
        || reply[40..48] == [0; 8]
    {
        return None;
    }
    let mut seconds = u64::from(u32::from_be_bytes(reply[40..44].try_into().ok()?));
    if seconds < NTP_2020 {
        seconds += 1 << 32;
    }
    let fraction = u64::from(u32::from_be_bytes(reply[44..48].try_into().ok()?));
    Some((seconds - NTP_UNIX_OFFSET) * 1000 + ((fraction * 1000) >> 32))
}
