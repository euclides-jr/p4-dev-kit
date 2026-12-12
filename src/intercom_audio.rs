//! Local Intercom audio controls and acknowledgement from the PCM bridge.

use core::{
    net::Ipv4Addr,
    sync::atomic::{AtomicU32, Ordering},
};

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::{
    IpEndpoint, Stack,
    udp::{PacketMetadata, UdpSocket},
};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Instant, Timer, with_timeout};

use crate::intercom_mute_wire::{FLAGS, Kind, LEN, MIC, SPEAKER, Update};

const NO_ACK: u32 = u32::MAX;
const RETRY: Duration = Duration::from_millis(300);
const REFRESH: Duration = Duration::from_secs(2);
const ACK_TTL: Duration = Duration::from_secs(5);

static STATE: AtomicU32 = AtomicU32::new(0);
static ACK: AtomicU32 = AtomicU32::new(NO_ACK);
static CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

pub(crate) fn mic_muted() -> bool {
    STATE.load(Ordering::Relaxed) & MIC != 0
}

pub(crate) fn speaker_muted() -> bool {
    STATE.load(Ordering::Relaxed) & SPEAKER != 0
}

pub(crate) fn toggle_mic() {
    toggle(MIC);
}

pub(crate) fn toggle_speaker() {
    toggle(SPEAKER);
}

fn toggle(flag: u32) {
    STATE.update(Ordering::Relaxed, Ordering::Relaxed, |state| {
        state.wrapping_add(FLAGS + 1) ^ flag
    });
    CHANGED.signal(());
}

pub(crate) fn bridge_synced() -> bool {
    STATE.load(Ordering::Relaxed) == ACK.load(Ordering::Relaxed)
}

pub(crate) fn start(spawner: Spawner, stack: Stack<'static>) {
    let address = option_env!("INTERCOM_IP")
        .or(option_env!("MIC_STREAM_IP"))
        .and_then(|value| value.parse::<Ipv4Addr>().ok());
    let port = option_env!("INTERCOM_AUDIO_CONTROL_PORT")
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port != 0);
    if let (Some(address), Some(port)) = (address, port) {
        spawner.spawn(synchronize(stack, IpEndpoint::new(address.into(), port)).unwrap());
    }
}

#[embassy_executor::task]
async fn synchronize(stack: Stack<'static>, bridge: IpEndpoint) {
    let session = esp_hal::rng::Rng::new().random();
    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; 1];
    let mut rx_bytes = [0; 2 * (LEN + 1)];
    let mut tx_bytes = [0; LEN];
    let mut socket = UdpSocket::new(
        stack,
        &mut rx_meta,
        &mut rx_bytes,
        &mut tx_meta,
        &mut tx_bytes,
    );
    if socket.bind(0).is_err() {
        log::warn!("Could not bind Intercom audio controls");
        return;
    }
    let mut last_ack: Option<Instant> = None;
    loop {
        if !stack.is_config_up() {
            ACK.store(NO_ACK, Ordering::Relaxed);
            last_ack = None;
            stack.wait_config_up().await;
        }
        let update = Update {
            session,
            state: STATE.load(Ordering::Relaxed),
        };
        let request = update.encode(Kind::Set);
        match select(
            CHANGED.wait(),
            with_timeout(RETRY, exchange(&socket, bridge, &request, update)),
        )
        .await
        {
            Either::First(()) => continue,
            Either::Second(Ok(true)) => {
                ACK.store(update.state, Ordering::Relaxed);
                last_ack = Some(Instant::now());
                select(CHANGED.wait(), Timer::after(REFRESH)).await;
            }
            Either::Second(_) => {
                if last_ack.is_none_or(|at| at.elapsed() >= ACK_TTL) {
                    ACK.store(NO_ACK, Ordering::Relaxed);
                }
                select(CHANGED.wait(), Timer::after(RETRY)).await;
            }
        }
    }
}

async fn exchange(
    socket: &UdpSocket<'_>,
    bridge: IpEndpoint,
    request: &[u8],
    update: Update,
) -> bool {
    if socket.send_to(request, bridge).await.is_err() {
        return false;
    }
    let mut reply = [0; LEN + 1];
    loop {
        let Ok((len, from)) = socket.recv_from(&mut reply).await else {
            return false;
        };
        if from.endpoint == bridge && Update::decode(&reply[..len], Kind::Ack) == Some(update) {
            return true;
        }
    }
}
