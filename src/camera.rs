//! Fetches the latest compressed display frame while the Camera tab is open.

use alloc::{format, vec::Vec};
use core::net::Ipv4Addr;
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::Stack;
#[cfg(feature = "camera-h264")]
use embassy_sync::channel::Channel;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Instant, Timer, with_timeout};

use crate::lan_http;

pub(crate) const PORT: u16 = 8101;
pub(crate) const WIDTH: usize = 480;
pub(crate) const HEIGHT: usize = 270;
pub(crate) const FRAME_BYTES: usize = WIDTH * HEIGHT * 2;
const MAX_COMPRESSED_BYTES: usize = FRAME_BYTES + 1024;
#[cfg(has_camera_relay_token)]
const LOCAL_TOKEN: Option<&str> = Some(include_str!("../.cargo/camera-relay-token"));
#[cfg(not(has_camera_relay_token))]
const LOCAL_TOKEN: Option<&str> = None;

pub(crate) enum Frame {
    Image(Vec<u8>),
    #[cfg(feature = "camera-h264")]
    H264Start,
    #[cfg(feature = "camera-h264")]
    H264(Vec<u8>),
    #[cfg(feature = "camera-mjpeg")]
    Jpeg(alloc::boxed::Box<[u8]>),
    Waiting,
    Offline,
    Unreachable,
    Unauthorized,
}

static VIEW: Signal<CriticalSectionRawMutex, Option<u32>> = Signal::new();
/// Whether the open view fills the whole panel; read when the stream connects.
static FULLSCREEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
#[cfg(not(feature = "camera-h264"))]
static FRAME: Signal<CriticalSectionRawMutex, (u32, Frame)> = Signal::new();
#[cfg(feature = "camera-h264")]
static FRAME: Channel<CriticalSectionRawMutex, (u32, Frame), 3> = Channel::new();

fn settings() -> Option<(Ipv4Addr, &'static str)> {
    let address = option_env!("CAMERA_RELAY_IP")?.parse().ok()?;
    let token = option_env!("CAMERA_RELAY_TOKEN").or(LOCAL_TOKEN)?.trim();
    (!token.is_empty()
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then_some((address, token))
}

pub(crate) fn configured() -> bool {
    settings().is_some()
}

/// Zoom percentage and the view centre in ten-thousandths of the camera picture.
#[cfg(feature = "camera-mjpeg")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Zoom {
    pub(crate) level: u16,
    pub(crate) x: u16,
    pub(crate) y: u16,
}

#[cfg(feature = "camera-mjpeg")]
impl Zoom {
    pub(crate) const NONE: Self = Self {
        level: 100,
        x: 5000,
        y: 5000,
    };
}

#[cfg(feature = "camera-mjpeg")]
static ZOOM: embassy_sync::blocking_mutex::Mutex<
    CriticalSectionRawMutex,
    core::cell::Cell<Zoom>,
> = embassy_sync::blocking_mutex::Mutex::new(core::cell::Cell::new(Zoom::NONE));
/// Wakes the open stream to send the new zoom to the relay.
#[cfg(feature = "camera-mjpeg")]
pub(crate) static ZOOM_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

#[cfg(feature = "camera-mjpeg")]
pub(crate) fn zoom() -> Zoom {
    ZOOM.lock(core::cell::Cell::get)
}

#[cfg(feature = "camera-mjpeg")]
pub(crate) fn set_zoom(zoom: Zoom) {
    if ZOOM.lock(|current| current.replace(zoom)) != zoom {
        ZOOM_CHANGED.signal(());
    }
}

pub(crate) fn fullscreen() -> bool {
    FULLSCREEN.load(core::sync::atomic::Ordering::Relaxed)
}

/// Open (or close, with `None`) a view; a new view id restarts the stream.
pub(crate) fn set_view(view: Option<u32>, fullscreen: bool) {
    FULLSCREEN.store(fullscreen, core::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "camera-h264"))]
    FRAME.reset();
    #[cfg(feature = "camera-h264")]
    FRAME.clear();
    VIEW.signal(view);
}

pub(crate) fn take_frame() -> Option<(u32, Frame)> {
    #[cfg(feature = "camera-h264")]
    return FRAME.try_receive().ok();
    #[cfg(not(feature = "camera-h264"))]
    FRAME.try_take()
}

pub(crate) fn start(spawner: Spawner, stack: Stack<'static>) {
    if let Some((address, token)) = settings() {
        spawner.spawn(run(stack, address, token).unwrap());
    }
}

#[embassy_executor::task]
async fn run(stack: Stack<'static>, address: Ipv4Addr, token: &'static str) {
    let request = format!(
        "GET /frame.rgb565.zlib HTTP/1.0\r\nHost: {address}:{PORT}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    let mut view = VIEW.wait().await;
    loop {
        view = match view {
            Some(id) => {
                match select(
                    VIEW.wait(),
                    stream(stack, address, token, request.as_bytes(), id),
                )
                .await
                {
                    Either::First(next) => next,
                    Either::Second(()) => None,
                }
            }
            None => VIEW.wait().await,
        };
    }
}

async fn stream(stack: Stack<'_>, address: Ipv4Addr, _token: &str, request: &[u8], view: u32) {
    #[cfg(not(any(feature = "camera-h264", feature = "camera-mjpeg")))]
    stream_rgb(stack, address, request, view).await;

    #[cfg(feature = "camera-mjpeg")]
    loop {
        crate::camera_mjpeg::receive(stack, address, _token, view).await;
        // Keep the existing preview usable if the experiment cannot connect.
        let _ = with_timeout(
            Duration::from_secs(5),
            stream_rgb(stack, address, request, view),
        )
        .await;
    }

    #[cfg(feature = "camera-h264")]
    loop {
        crate::camera_h264::receive(stack, address, PORT, _token, view).await;
        // Keep the existing preview usable if the experiment cannot connect.
        let _ = with_timeout(
            Duration::from_secs(5),
            stream_rgb(stack, address, request, view),
        )
        .await;
    }
}

pub(crate) async fn publish(view: u32, frame: Frame) {
    #[cfg(not(feature = "camera-h264"))]
    FRAME.signal((view, frame));
    #[cfg(feature = "camera-h264")]
    FRAME.send((view, frame)).await;
}

#[cfg(feature = "camera-h264")]
pub(crate) fn try_publish(view: u32, frame: Frame) -> bool {
    FRAME.try_send((view, frame)).is_ok()
}

async fn stream_rgb(stack: Stack<'_>, address: Ipv4Addr, request: &[u8], view: u32) {
    loop {
        let next = Instant::now() + Duration::from_millis(333);
        let frame = if !stack.is_config_up() {
            Frame::Offline
        } else {
            match with_timeout(
                Duration::from_secs(2),
                lan_http::exchange(stack, (address, PORT), request, MAX_COMPRESSED_BYTES),
            )
            .await
            {
                Ok(Ok(response)) => match response.status {
                    200 => Frame::Image(response.body),
                    401 => Frame::Unauthorized,
                    503 => Frame::Waiting,
                    _ => Frame::Unreachable,
                },
                _ => Frame::Unreachable,
            }
        };
        publish(view, frame).await;
        Timer::at(next).await;
    }
}
