//! Home Assistant light controls and weather on the local network.

use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::{cell::RefCell, net::Ipv4Addr};

use embassy_executor::Spawner;
use embassy_futures::select::{Either3, select3};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_sync::{
    blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel, signal::Signal,
};
use embassy_time::{Duration, Ticker, Timer, with_timeout};
use embedded_io_async::Read as _;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use crate::weather::{EntityState, Weather, parse_forecast};
use crate::websocket;

const PORT: u16 = 8123;
const TOKEN: Option<&str> = option_env!("HOME_ASSISTANT_TOKEN");
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const LIGHT_SUBSCRIPTION: u32 = 1;
const WEATHER_STATE: u32 = 2;
const WEATHER_FORECAST: u32 = 3;
const FIRST_COMMAND: u32 = 4;

pub(crate) const LIGHTS: [(&str, &str); 4] = [
    ("light.kitchen", "Kitchen"),
    ("light.dining_room", "Dining room"),
    ("light.bedroom", "Bedroom"),
    ("light.living_room", "Living room"),
];

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LightState {
    On,
    Off,
    #[serde(other)]
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Connection {
    Unconfigured,
    Connecting,
    Ready,
    AuthRejected,
    ControlFailed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub connection: Connection,
    pub states: [LightState; LIGHTS.len()],
}

impl Snapshot {
    const fn new(connection: Connection) -> Self {
        Self {
            connection,
            states: [LightState::Unavailable; LIGHTS.len()],
        }
    }
}

struct Command {
    index: usize,
    service: &'static str,
}

static SNAPSHOT: critical_section::Mutex<RefCell<Snapshot>> =
    critical_section::Mutex::new(RefCell::new(Snapshot::new(Connection::Unconfigured)));
static COMMANDS: Channel<CriticalSectionRawMutex, Command, { LIGHTS.len() }> = Channel::new();
static WEATHER: Signal<CriticalSectionRawMutex, Option<Weather>> = Signal::new();

pub(crate) fn weather_entity() -> Option<&'static str> {
    let entity = option_env!("HOME_ASSISTANT_WEATHER")
        .unwrap_or("weather.forecast_home")
        .trim();
    entity
        .strip_prefix("weather.")
        .filter(|name| !name.is_empty())?;
    Some(entity)
}

pub(crate) fn take_weather() -> Option<Option<Weather>> {
    WEATHER.try_take()
}

pub(crate) fn snapshot() -> Snapshot {
    critical_section::with(|cs| *SNAPSHOT.borrow(cs).borrow())
}

pub(crate) fn request_toggle(index: usize) {
    critical_section::with(|cs| {
        let snapshot = SNAPSHOT.borrow(cs).borrow();
        let service = match snapshot.states.get(index) {
            Some(LightState::On) => "turn_off",
            Some(LightState::Off) => "turn_on",
            _ => return,
        };
        let _ = COMMANDS.try_send(Command { index, service });
    });
}

fn reset(connection: Connection) {
    critical_section::with(|cs| *SNAPSHOT.borrow(cs).borrow_mut() = Snapshot::new(connection));
    WEATHER.signal(None);
}

pub(crate) fn start(spawner: Spawner, stack: Stack<'static>) {
    let Some(token) = TOKEN.map(str::trim).filter(|token| !token.is_empty()) else {
        return;
    };
    let Some(address) = option_env!("HOME_ASSISTANT_IP") else {
        log::info!("Set HOME_ASSISTANT_IP to the server IPv4 address");
        return;
    };
    match address.parse() {
        Ok(address) => {
            reset(Connection::Connecting);
            spawner.spawn(run(stack, address, token).unwrap());
        }
        Err(_) => log::info!("HOME_ASSISTANT_IP must be an IPv4 address"),
    }
}

#[embassy_executor::task]
async fn run(stack: Stack<'static>, address: Ipv4Addr, token: &'static str) {
    const TCP_RX: usize = 4096;
    const TCP_TX: usize = 1024;
    let Some(mut buffers) =
        crate::board::allocate_buffer(TCP_RX + TCP_TX, esp_alloc::MemoryCapability::External)
    else {
        log::error!("Home Assistant: no PSRAM for the TCP buffer");
        reset(Connection::Unconfigured);
        return;
    };
    let (rx, tx) = buffers.split_at_mut(TCP_RX);
    let mut message = Vec::new();
    loop {
        stack.wait_config_up().await;
        let mut socket = TcpSocket::new(stack, rx, tx);
        socket.set_timeout(Some(Duration::from_secs(45)));
        if let Err(reason) = session(&mut socket, address, token, &mut message).await {
            log::info!("Home Assistant: {reason}");
        }
        if snapshot().connection == Connection::AuthRejected {
            return;
        }
        reset(Connection::Connecting);
        while COMMANDS.try_receive().is_ok() {}
        socket.abort();
        let _ = with_timeout(Duration::from_millis(250), socket.flush()).await;
        drop(socket);
        Timer::after_secs(5).await;
    }
}

async fn session(
    socket: &mut TcpSocket<'_>,
    address: Ipv4Addr,
    token: &str,
    message: &mut Vec<u8>,
) -> Result<(), &'static str> {
    with_timeout(IO_TIMEOUT, async {
        websocket::upgrade(socket, address, PORT, "/api/websocket").await?;
        if read_message(socket, message).await?.kind != "auth_required" {
            return Err("expected authentication challenge");
        }
        send_json(socket, json!({"type": "auth", "access_token": token})).await?;
        match read_message(socket, message).await?.kind {
            "auth_ok" => Ok(()),
            "auth_invalid" => {
                reset(Connection::AuthRejected);
                Err("authentication rejected")
            }
            _ => Err("unexpected authentication response"),
        }
    })
    .await
    .map_err(|_| "handshake timed out")??;

    send_json(
        socket,
        json!({
            "id": LIGHT_SUBSCRIPTION,
            "type": "subscribe_entities",
            "entity_ids": LIGHTS.map(|(id, _)| id),
        }),
    )
    .await?;
    let mut weather = WeatherFeed::default();
    // The first light event is a complete snapshot, even if no light is available.
    with_timeout(IO_TIMEOUT, async {
        loop {
            if handle_message(read_message(socket, message).await?, &mut weather)? {
                return Ok(());
            }
        }
    })
    .await
    .map_err(|_| "initial light states timed out")??;

    if let Some(entity_id) = weather_entity() {
        send_json(
            socket,
            json!({
                "id": WEATHER_STATE,
                "type": "subscribe_entities",
                "entity_ids": [entity_id],
            }),
        )
        .await?;
        send_json(
            socket,
            json!({
                "id": WEATHER_FORECAST,
                "type": "weather/subscribe_forecast",
                "entity_id": entity_id,
                "forecast_type": "daily",
            }),
        )
        .await?;
    }

    let mut next_id = FIRST_COMMAND;
    let mut ping = Ticker::every(Duration::from_secs(20));
    loop {
        let mut first = [0];
        let command = match select3(socket.read(&mut first), ping.next(), COMMANDS.receive()).await
        {
            Either3::First(Ok(1)) => {
                let message = with_timeout(IO_TIMEOUT, receive_text(socket, first[0], message))
                    .await
                    .map_err(|_| "message timed out")??;
                handle_message(message, &mut weather)?;
                continue;
            }
            Either3::First(_) => return Err("connection closed"),
            Either3::Second(()) => json!({"id": next_id, "type": "ping"}),
            Either3::Third(command) => {
                critical_section::with(|cs| {
                    SNAPSHOT.borrow(cs).borrow_mut().connection = Connection::Ready;
                });
                json!({
                    "id": next_id,
                    "type": "call_service",
                    "domain": "light",
                    "service": command.service,
                    "target": {"entity_id": LIGHTS[command.index].0},
                })
            }
        };
        send_json(socket, command).await?;
        next_id = next_id.wrapping_add(1).max(FIRST_COMMAND);
    }
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    id: Option<u32>,
    success: Option<bool>,
    event: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct EntityChanges {
    #[serde(rename = "a", default)]
    added: BTreeMap<String, StateChange>,
    #[serde(rename = "c", default)]
    changed: BTreeMap<String, EntityDiff>,
    #[serde(rename = "r", default)]
    removed: Vec<String>,
}

#[derive(Deserialize)]
struct StateChange {
    #[serde(rename = "s")]
    state: Option<LightState>,
}

#[derive(Deserialize)]
struct EntityDiff {
    #[serde(rename = "+")]
    added: Option<StateChange>,
}

impl EntityChanges {
    fn state(&self, id: &str) -> Option<LightState> {
        if self.removed.iter().any(|removed| removed == id) {
            return Some(LightState::Unavailable);
        }
        self.added
            .get(id)
            .or_else(|| self.changed.get(id)?.added.as_ref())
            .and_then(|change| change.state)
    }
}

#[derive(Default)]
struct WeatherFeed {
    entity: EntityState,
    snapshot: Weather,
}

impl WeatherFeed {
    fn handle(&mut self, message: Message<'_>, id: u32) {
        if message.kind == "result" && message.success == Some(false) {
            log::warn!("Home Assistant rejected weather subscription {id}");
        } else if let Some(event) = message.event
            && let Ok(event) = serde_json::from_str(event.get())
        {
            if id == WEATHER_STATE {
                if let Some(entity_id) = weather_entity() {
                    self.entity.apply(entity_id, &event);
                    self.snapshot.current = self.entity.current();
                    self.snapshot.temperature_unit = self.entity.unit("temperature_unit", "°");
                    self.snapshot.precipitation_unit = self.entity.unit("precipitation_unit", "mm");
                }
            } else {
                self.snapshot.days = parse_forecast(&event);
            }
        } else {
            return;
        }
        WEATHER.signal(Some(self.snapshot.clone()));
    }
}

fn handle_message(message: Message<'_>, weather: &mut WeatherFeed) -> Result<bool, &'static str> {
    if let Some(id @ (WEATHER_STATE | WEATHER_FORECAST)) = message.id {
        weather.handle(message, id);
        return Ok(false);
    }
    if message.kind == "result" && message.success == Some(false) {
        if message.id == Some(LIGHT_SUBSCRIPTION) {
            return Err("light subscription rejected");
        }
        if snapshot().connection != Connection::Connecting {
            critical_section::with(|cs| {
                SNAPSHOT.borrow(cs).borrow_mut().connection = Connection::ControlFailed;
            });
        }
    }
    let Some(event) = message
        .event
        .filter(|_| message.id == Some(LIGHT_SUBSCRIPTION))
    else {
        return Ok(false);
    };
    let changes: EntityChanges =
        serde_json::from_str(event.get()).map_err(|_| "invalid light event")?;
    let states = LIGHTS.map(|(id, _)| changes.state(id));
    critical_section::with(|cs| {
        let mut snapshot = SNAPSHOT.borrow(cs).borrow_mut();
        if snapshot.connection == Connection::Connecting {
            snapshot.connection = Connection::Ready;
        }
        for (current, update) in snapshot.states.iter_mut().zip(states) {
            if let Some(update) = update {
                *current = update;
            }
        }
    });
    Ok(true)
}

async fn send_json(socket: &mut TcpSocket<'_>, message: Value) -> Result<(), &'static str> {
    let mut bytes = serde_json::to_vec(&message).map_err(|_| "encode JSON")?;
    send_frame(socket, 1, &mut bytes).await
}

async fn send_frame(
    socket: &mut TcpSocket<'_>,
    opcode: u8,
    bytes: &mut [u8],
) -> Result<(), &'static str> {
    with_timeout(
        IO_TIMEOUT,
        websocket::send_frame_timed(socket, opcode, bytes),
    )
    .await
    .map_err(|_| "send timed out")??;
    Ok(())
}

async fn read_message<'a>(
    socket: &mut TcpSocket<'_>,
    message: &'a mut Vec<u8>,
) -> Result<Message<'a>, &'static str> {
    let mut first = [0];
    socket
        .read_exact(&mut first)
        .await
        .map_err(|_| "read frame")?;
    receive_text(socket, first[0], message).await
}

async fn receive_text<'a>(
    socket: &mut TcpSocket<'_>,
    first: u8,
    message: &'a mut Vec<u8>,
) -> Result<Message<'a>, &'static str> {
    const MAX_TEXT_BYTES: usize = 16 * 1024;
    message.clear();
    let mut fragmented = false;
    let mut header = [first, 0];
    loop {
        socket
            .read_exact(&mut header[1..])
            .await
            .map_err(|_| "read frame")?;
        if header[0] & 0x70 != 0 || header[1] & 0x80 != 0 {
            return Err("invalid server frame");
        }
        let final_frame = header[0] & 0x80 != 0;
        let opcode = header[0] & 0x0f;
        let len = match header[1] {
            126 => {
                let mut length = [0; 2];
                socket
                    .read_exact(&mut length)
                    .await
                    .map_err(|_| "read frame length")?;
                usize::from(u16::from_be_bytes(length))
            }
            127 => return Err("server frame too large"),
            length => usize::from(length),
        };
        match opcode {
            1 if !fragmented => fragmented = !final_frame,
            0 if fragmented => {}
            8 => return Err("server closed WebSocket"),
            9 | 10 if final_frame && len <= 125 => {
                let mut control = [0; 125];
                socket
                    .read_exact(&mut control[..len])
                    .await
                    .map_err(|_| "read control frame")?;
                if opcode == 9 {
                    send_frame(socket, 10, &mut control[..len]).await?;
                }
                // Yield between standalone controls so idle ping/pong frames can't
                // keep a text read pending until its deadline.
                if !fragmented {
                    return Ok(Message {
                        kind: "control",
                        id: None,
                        success: None,
                        event: None,
                    });
                }
                socket
                    .read_exact(&mut header[..1])
                    .await
                    .map_err(|_| "read frame")?;
                continue;
            }
            _ => return Err("unexpected WebSocket opcode"),
        }
        let offset = message.len();
        if offset + len > MAX_TEXT_BYTES {
            return Err("server message too large");
        }
        message.resize(offset + len, 0);
        socket
            .read_exact(&mut message[offset..])
            .await
            .map_err(|_| "read text payload")?;
        if final_frame {
            return serde_json::from_slice(message).map_err(|_| "invalid server JSON");
        }
        socket
            .read_exact(&mut header[..1])
            .await
            .map_err(|_| "read frame")?;
    }
}
