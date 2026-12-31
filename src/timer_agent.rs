//! The timers of this satellite in the NanoPi's satellite-agent, over its WebSocket
//! `/ws/timers/<id>`: it sends all of them after every change, and takes what is touched here. It also
//! says when to light up the display: at the wake word and at the reply.

use alloc::vec::Vec;
use core::{cell::RefCell, fmt::Write as _, net::Ipv4Addr};

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};
use embassy_time::{Duration, Instant, Timer as Delay, with_timeout};
use serde::Deserialize;

use crate::{
    timer::{Timer, Timers},
    websocket::{self, FixedText},
};

const SATELLITE: &str = env!("INTERCOM_DEVICE_ID");
const DEFAULT_PORT: u16 = 8099;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// The agent pings every 20 s, so a longer silence means that it is gone.
const SILENCE: Duration = Duration::from_secs(45);

#[derive(Clone, Copy)]
pub(crate) enum Command {
    Start { seconds: u32 },
    Cancel { id: u32 },
    Pause { id: u32 },
    Resume { id: u32 },
    StopAlarm,
}

static TIMERS: critical_section::Mutex<RefCell<Timers>> =
    critical_section::Mutex::new(RefCell::new(Timers::new()));
static COMMANDS: Channel<CriticalSectionRawMutex, Command, 4> = Channel::new();

pub(crate) fn with_timers<R>(f: impl FnOnce(&mut Timers) -> R) -> R {
    critical_section::with(|cs| f(&mut TIMERS.borrow(cs).borrow_mut()))
}

pub(crate) fn request(command: Command) {
    if COMMANDS.try_send(command).is_err() {
        log::warn!("Timers: too many touches at once");
    }
}

pub(crate) fn start(spawner: Spawner, stack: Stack<'static>) {
    let address = option_env!("TIMER_AGENT_IP").unwrap_or_default().trim();
    if address.is_empty() {
        return;
    }
    let port = option_env!("TIMER_AGENT_PORT").map_or(Ok(DEFAULT_PORT), str::parse);
    match (address.parse(), port) {
        (Ok(address), Ok(port)) => spawner.spawn(run(stack, address, port).unwrap()),
        _ => log::warn!("TIMER_AGENT_IP or TIMER_AGENT_PORT is invalid: the Timer tab is off"),
    }
}

#[embassy_executor::task]
async fn run(stack: Stack<'static>, address: Ipv4Addr, port: u16) {
    const TCP_RX: usize = 2048;
    const TCP_TX: usize = 512;
    let Some(mut buffers) =
        crate::board::allocate_buffer(TCP_RX + TCP_TX, esp_alloc::MemoryCapability::External)
    else {
        log::error!("Timers: no PSRAM for the TCP buffer");
        return;
    };
    let (rx, tx) = buffers.split_at_mut(TCP_RX);
    let mut message = Vec::new();
    loop {
        stack.wait_config_up().await;
        let mut socket = TcpSocket::new(stack, rx, tx);
        socket.set_timeout(Some(SILENCE));
        if let Err(reason) = session(&mut socket, address, port, &mut message).await {
            log::info!("Timers: {reason}");
        }
        with_timers(Timers::disconnect);
        socket.abort();
        let _ = with_timeout(Duration::from_millis(250), socket.flush()).await;
        drop(socket);
        Delay::after_secs(5).await;
    }
}

async fn session(
    socket: &mut TcpSocket<'_>,
    address: Ipv4Addr,
    port: u16,
    message: &mut Vec<u8>,
) -> Result<(), &'static str> {
    let mut path = FixedText::new();
    write!(path, "/ws/timers/{SATELLITE}").map_err(|_| "satellite id too long")?;
    let path = core::str::from_utf8(path.as_bytes()).map_err(|_| "satellite id")?;
    with_timeout(IO_TIMEOUT, websocket::upgrade(socket, address, port, path))
        .await
        .map_err(|_| "handshake timed out")??;
    // Touches from before the connection would act on timers that may be gone.
    while COMMANDS.try_receive().is_ok() {}
    loop {
        let mut first = [0];
        let next = with_timeout(SILENCE, select(socket.read(&mut first), COMMANDS.receive()));
        match next.await.map_err(|_| "the agent went silent")? {
            Either::First(Ok(1)) => {
                let text = with_timeout(
                    IO_TIMEOUT,
                    websocket::receive_text(socket, first[0], message),
                )
                .await
                .map_err(|_| "message timed out")??;
                if text {
                    receive(message)?;
                }
            }
            Either::First(_) => return Err("connection closed"),
            Either::Second(command) => send(socket, command).await?,
        }
    }
}

#[derive(Deserialize)]
struct State {
    timers: Vec<Entry>,
    ringing: bool,
    finished: u32,
    /// Someone is talking to the agent through this panel, or it answered.
    #[serde(default)]
    wake: bool,
}

#[derive(Deserialize)]
struct Entry {
    id: u32,
    seconds: u32,
    left_ms: u32,
    paused: bool,
}

fn receive(message: &[u8]) -> Result<(), &'static str> {
    let state: State = serde_json::from_slice(message).map_err(|_| "invalid timer state")?;
    let now = Instant::now().as_millis();
    if state.wake {
        crate::gt911::wake();
    } else {
        log::info!(
            "Timers: {} set, ringing={}",
            state.timers.len(),
            state.ringing
        );
    }
    with_timers(|timers| {
        timers.receive(
            state.timers.iter().map(|entry| Timer {
                id: entry.id,
                seconds: entry.seconds,
                left_ms: entry.left_ms,
                paused: entry.paused,
            }),
            state.ringing.then_some(state.finished),
            now,
        );
    });
    Ok(())
}

async fn send(socket: &mut TcpSocket<'_>, command: Command) -> Result<(), &'static str> {
    let mut text = FixedText::new();
    match command {
        Command::Start { seconds } => write!(text, r#"{{"action":"start","seconds":{seconds}}}"#),
        Command::Cancel { id } => write!(text, r#"{{"action":"cancel","id":{id}}}"#),
        Command::Pause { id } => write!(text, r#"{{"action":"pause","id":{id}}}"#),
        Command::Resume { id } => write!(text, r#"{{"action":"resume","id":{id}}}"#),
        Command::StopAlarm => write!(text, r#"{{"action":"stop"}}"#),
    }
    .map_err(|_| "command too long")?;
    with_timeout(
        IO_TIMEOUT,
        websocket::send_frame_timed(socket, 1, text.as_bytes_mut()),
    )
    .await
    .map_err(|_| "send timed out")??;
    Ok(())
}
