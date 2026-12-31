//! Satellite calling through the NanoPi's existing Intercom control API.

use alloc::{format, string::String, vec::Vec};
use core::net::Ipv4Addr;

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::Stack;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Timer, with_timeout};
use serde::Deserialize;
use serde_json::json;

use crate::lan_http;

pub(crate) const LOCAL_ID: &str = env!("INTERCOM_DEVICE_ID");
const API_ROOT: &str = "/api/satellites";
const PORT: u16 = 8098;
const MAX_RESPONSE: usize = 32 * 1024;

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Device {
    pub id: String,
    display_name: Option<String>,
    pub online: bool,
    room: Option<String>,
    active_room: Option<String>,
    #[serde(default)]
    pending: bool,
    #[serde(default)]
    audio_error: bool,
}

impl Device {
    pub(crate) fn label(&self) -> &str {
        self.display_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.id)
    }

    pub(crate) fn available(&self) -> bool {
        self.online && self.room.is_none() && self.active_room.is_none() && !self.pending
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Call {
    pub room: String,
    pub ids: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Directory {
    pub devices: Vec<Device>,
    calls: Vec<Call>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallProgress {
    Connecting,
    Connected,
    AudioIssue,
}

impl Directory {
    fn device(&self, id: &str) -> Option<&Device> {
        self.devices.iter().find(|device| device.id == id)
    }

    pub(crate) fn device_label<'a>(&'a self, id: &'a str) -> &'a str {
        self.device(id).map_or(id, Device::label)
    }

    pub(crate) fn local_device(&self) -> Option<&Device> {
        self.device(LOCAL_ID)
    }

    pub(crate) fn local_call(&self) -> Option<&Call> {
        self.calls
            .iter()
            .find(|call| call.ids.iter().any(|id| id == LOCAL_ID))
    }

    pub(crate) fn call_progress(&self, call: &Call) -> CallProgress {
        let participants = || call.ids.iter().map(|id| self.device(id));
        if participants()
            .any(|device| device.is_none_or(|device| !device.online || device.audio_error))
        {
            CallProgress::AudioIssue
        } else if participants().all(|device| {
            device.is_some_and(|device| device.active_room.as_deref() == Some(call.room.as_str()))
        }) {
            CallProgress::Connected
        } else {
            CallProgress::Connecting
        }
    }

    fn can_dial(&self, target: &str) -> bool {
        target != LOCAL_ID
            && valid_id(target)
            && self.local_call().is_none()
            && self.local_device().is_some_and(Device::available)
            && self.device(target).is_some_and(Device::available)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidConfiguration,
    Offline,
    Unreachable,
    InvalidResponse,
    Unavailable,
    CallChanged,
}

impl Error {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::InvalidConfiguration => "Check the Intercom configuration",
            Self::Offline => "Wi-Fi is offline",
            Self::Unreachable => "Could not reach Intercom",
            Self::InvalidResponse => "Intercom returned an invalid response",
            Self::Unavailable => "A satellite is offline or busy",
            Self::CallChanged => "That call has already ended",
        }
    }
}

pub(crate) enum Action {
    Dial(String),
    HangUp(String),
}

type DirectoryUpdate = Result<Directory, Error>;
static ACTION: Signal<CriticalSectionRawMutex, Action> = Signal::new();
static DIRECTORY: Signal<CriticalSectionRawMutex, DirectoryUpdate> = Signal::new();
static ACTION_RESULT: Signal<CriticalSectionRawMutex, Result<(), Error>> = Signal::new();

pub(crate) fn request(action: Action) {
    ACTION.signal(action);
}

pub(crate) fn take_directory() -> Option<DirectoryUpdate> {
    DIRECTORY.try_take()
}

pub(crate) fn take_action_result() -> Option<Result<(), Error>> {
    ACTION_RESULT.try_take()
}

fn valid_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub(crate) fn start(spawner: Spawner, stack: Stack<'static>) {
    let Some(address) = option_env!("INTERCOM_IP")
        .or(option_env!("MIC_STREAM_IP"))
        .and_then(|value| value.parse::<Ipv4Addr>().ok())
        .filter(|_| valid_id(LOCAL_ID))
    else {
        DIRECTORY.signal(Err(Error::InvalidConfiguration));
        return;
    };
    spawner.spawn(run(stack, address).unwrap());
}

#[embassy_executor::task]
async fn run(stack: Stack<'static>, address: Ipv4Addr) {
    let mut previous = None;
    let mut action_result = None;
    loop {
        let next = read_directory(stack, address).await;
        if previous.as_ref() != Some(&next) {
            DIRECTORY.signal(next.clone());
            previous = Some(next);
        }
        if let Some(result) = action_result.take() {
            ACTION_RESULT.signal(result);
        }
        if let Either::First(action) = select(ACTION.wait(), Timer::after_secs(2)).await {
            let result = match &previous {
                Some(Ok(directory)) => control_call(stack, address, directory, action).await,
                Some(Err(error)) => Err(*error),
                None => Err(Error::Unavailable),
            };
            action_result = Some(result);
        }
    }
}

async fn read_directory(stack: Stack<'_>, address: Ipv4Addr) -> DirectoryUpdate {
    let response = exchange(stack, address, "GET", API_ROOT, "").await?;
    if response.status != 200 {
        return Err(Error::Unreachable);
    }
    serde_json::from_slice(&response.body).map_err(|_| Error::InvalidResponse)
}

async fn control_call(
    stack: Stack<'_>,
    address: Ipv4Addr,
    directory: &Directory,
    action: Action,
) -> Result<(), Error> {
    match action {
        Action::Dial(target) => {
            if !directory.can_dial(&target) {
                return Err(Error::Unavailable);
            }
            let body = dial_body(&target, directory.device_label(&target));
            let path = "/api/satellites/calls";
            match exchange(stack, address, "POST", path, &body).await?.status {
                201 => Ok(()),
                409 => Err(Error::Unavailable),
                _ => Err(Error::Unreachable),
            }
        }
        Action::HangUp(room) => {
            let active_call = directory.local_call().filter(|call| call.room == room);
            if active_call.is_none() || !room.starts_with("sat-call-") || !valid_id(&room) {
                return Err(Error::CallChanged);
            }
            let path = format!("{API_ROOT}/calls/{room}");
            match exchange(stack, address, "DELETE", &path, "").await?.status {
                204 => Ok(()),
                404 => Err(Error::CallChanged),
                _ => Err(Error::Unreachable),
            }
        }
    }
}

fn dial_body(target: &str, name: &str) -> String {
    use alloc::string::ToString as _;
    json!({
        "name": name,
        "ids": [LOCAL_ID, target],
        "includeOperator": false,
    })
    .to_string()
}

async fn exchange(
    stack: Stack<'_>,
    address: Ipv4Addr,
    method: &str,
    path: &str,
    body: &str,
) -> Result<lan_http::Response, Error> {
    if !stack.is_config_up() {
        return Err(Error::Offline);
    }
    let request = format!(
        "{method} {path} HTTP/1.0\r\nHost: {address}:{PORT}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    with_timeout(
        Duration::from_secs(8),
        lan_http::exchange(stack, (address, PORT), request.as_bytes(), MAX_RESPONSE),
    )
    .await
    .map_err(|_| Error::Unreachable)?
    .map_err(|error| match error {
        lan_http::Error::Connection => Error::Unreachable,
        lan_http::Error::InvalidResponse | lan_http::Error::ResponseTooLarge => {
            Error::InvalidResponse
        }
    })
}
