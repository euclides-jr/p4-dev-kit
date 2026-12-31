//! MJPEG camera stream for the ESP32-P4 hardware JPEG decoder.
//!
//! The relay sends length-prefixed baseline 4:2:0 JPEGs that are already rotated
//! into scanout orientation; the decoder writes them 1:1 into the framebuffer.
//! Zoom changes go back up the same connection as `zoom LEVEL X Y` lines.

use alloc::{boxed::Box, format};
use core::net::Ipv4Addr;
use embassy_futures::select::{Either, select};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::{Read as _, Write as _};
use esp_alloc::MemoryCapability;

use crate::camera::{self, Frame, PORT};

/// Windowed picture size in scanout orientation (960 x 544 on screen; 544 is a
/// multiple of the 16-pixel 4:2:0 MCU, so the decoder writes no padding).
/// Full screen streams the whole panel, which the decoder fills directly.
pub(crate) const WIDTH: usize = 544;
pub(crate) const HEIGHT: usize = 960;
pub(crate) const MAX_FRAME_BYTES: usize = 256 * 1024;
const TCP_RX: usize = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// A drag moves the view many times a second; the relay applies one change per frame.
const ZOOM_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) async fn receive(stack: Stack<'_>, address: Ipv4Addr, token: &str, view: u32) {
    let status = if stack.is_config_up() {
        receive_stream(stack, address, token, view).await
    } else {
        Frame::Offline
    };
    camera::publish(view, status).await;
}

async fn receive_stream(stack: Stack<'_>, address: Ipv4Addr, token: &str, view: u32) -> Frame {
    let Some(mut buffers) =
        crate::board::allocate_buffer(TCP_RX + 1024, MemoryCapability::External)
    else {
        return Frame::Unreachable;
    };
    let (rx, tx) = buffers.split_at_mut(TCP_RX);
    let mut socket = TcpSocket::new(stack, rx, tx);
    camera::ZOOM_CHANGED.reset();
    let zoom = camera::zoom();
    let request = format!(
        "GET /stream.mjpeg?size={}&zoom={}&x={}&y={} HTTP/1.0\r\nHost: {address}:{PORT}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
        if camera::fullscreen() {
            "full"
        } else {
            "window"
        },
        zoom.level,
        zoom.x,
        zoom.y,
    );
    let status = with_timeout(IO_TIMEOUT, async {
        socket.connect((address, PORT)).await.ok()?;
        socket.write_all(request.as_bytes()).await.ok()?;
        let mut header = [0; 512];
        for end in 1..=header.len() {
            socket.read_exact(&mut header[end - 1..end]).await.ok()?;
            if header[..end].ends_with(b"\r\n\r\n") {
                let status = core::str::from_utf8(&header[..end]).ok()?;
                return status.split_whitespace().nth(1)?.parse::<u16>().ok();
            }
        }
        None
    })
    .await;
    match status {
        Ok(Some(200)) => (),
        Ok(Some(401)) => return Frame::Unauthorized,
        Ok(Some(503)) => return Frame::Waiting,
        _ => return Frame::Unreachable,
    }

    let (mut reader, mut writer) = socket.split();
    let send_zoom = async {
        let mut sent = zoom;
        loop {
            camera::ZOOM_CHANGED.wait().await;
            let zoom = camera::zoom();
            if zoom == sent {
                continue;
            }
            let line = format!("zoom {} {} {}\n", zoom.level, zoom.x, zoom.y);
            let written = with_timeout(IO_TIMEOUT, async {
                writer.write_all(line.as_bytes()).await?;
                writer.flush().await
            })
            .await;
            if !matches!(written, Ok(Ok(()))) {
                return;
            }
            if zoom.level != sent.level {
                log::info!("Camera: zoom {}% at ({}, {})", zoom.level, zoom.x, zoom.y);
            }
            sent = zoom;
            Timer::after(ZOOM_INTERVAL).await;
        }
    };
    let receive_frames = async {
        let mut report_at = Instant::now() + IO_TIMEOUT;
        let mut frames = 0_u32;
        let mut bytes_received = 0_usize;
        loop {
            let jpeg: Option<Box<[u8]>> = with_timeout(IO_TIMEOUT, async {
                let mut size = [0; 4];
                reader.read_exact(&mut size).await.ok()?;
                let size = u32::from_be_bytes(size) as usize;
                if !(4..=MAX_FRAME_BYTES).contains(&size) {
                    return None;
                }
                let mut bytes = crate::board::allocate_buffer(size, MemoryCapability::External)?;
                reader.read_exact(&mut bytes).await.ok()?;
                Some(bytes)
            })
            .await
            .ok()
            .flatten();
            let Some(jpeg) = jpeg else {
                return Frame::Unreachable;
            };
            frames += 1;
            bytes_received += jpeg.len();
            let now = Instant::now();
            if now >= report_at {
                let elapsed_ms = (now - report_at + IO_TIMEOUT).as_millis().max(1);
                log::info!(
                    "Camera MJPEG network: {frames} frames in {elapsed_ms} ms, mean {} B, {} kbit/s",
                    bytes_received / frames as usize,
                    bytes_received as u64 * 8 / elapsed_ms,
                );
                frames = 0;
                bytes_received = 0;
                report_at = now + IO_TIMEOUT;
            }
            // Each JPEG is independent: the display keeps only the newest one.
            camera::publish(view, Frame::Jpeg(jpeg)).await;
        }
    };
    match select(receive_frames, send_zoom).await {
        Either::First(status) => status,
        Either::Second(()) => Frame::Unreachable,
    }
}
