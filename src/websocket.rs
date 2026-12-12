//! WebSocket upgrade and masked client frames shared by the LAN clients.

use base64::{Engine, engine::general_purpose::STANDARD};
use core::{fmt::Write as _, net::Ipv4Addr};
use embassy_net::tcp::TcpSocket;
use embassy_time::Instant;
use embedded_io_async::Write as _;
use esp_hal::rng::Rng;
use sha1::{Digest, Sha1};

const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub(crate) async fn upgrade(
    socket: &mut TcpSocket<'_>,
    address: Ipv4Addr,
    port: u16,
    path: &str,
) -> Result<(), &'static str> {
    let mut nonce = [0; 16];
    Rng::new().read(&mut nonce);
    let mut key = [0; 24];
    STANDARD.encode_slice(nonce, &mut key).unwrap();
    let key = core::str::from_utf8(&key).unwrap();
    let mut request = FixedText::new();
    write!(
        request,
        "GET {path} HTTP/1.1\r\nHost: {}:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {}\r\n\r\n",
        address, port, key
    )
    .map_err(|_| "request too large")?;
    socket
        .connect((address, port))
        .await
        .map_err(|_| "TCP connect")?;
    socket
        .write_all(request.as_bytes())
        .await
        .map_err(|_| "request write")?;

    let mut headers = [0; 1024];
    let mut used = 0;
    let end = loop {
        if used == headers.len() {
            return Err("response headers too large");
        }
        let count = socket
            .read(&mut headers[used..used + 1])
            .await
            .map_err(|_| "response read")?;
        if count == 0 {
            return Err("server closed during upgrade");
        }
        used += count;
        if let Some(end) = headers[..used]
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
        {
            break end;
        }
    };
    let mut hash = Sha1::new();
    hash.update(key);
    hash.update(GUID);
    let mut accept = [0; 28];
    STANDARD.encode_slice(hash.finalize(), &mut accept).unwrap();
    validate_headers(&headers[..end], &accept)
}

fn validate_headers(headers: &[u8], accept: &[u8]) -> Result<(), &'static str> {
    let headers = core::str::from_utf8(headers).map_err(|_| "invalid HTTP response")?;
    let mut lines = headers.split("\r\n");
    let mut status = lines.next().unwrap_or_default().split_ascii_whitespace();
    if status.next() != Some("HTTP/1.1") || status.next() != Some("101") {
        return Err("server refused WebSocket upgrade");
    }
    let mut websocket = false;
    let mut connection = false;
    let mut accepted = false;
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        let value = value.trim();
        if name.eq_ignore_ascii_case("upgrade") {
            websocket |= value.eq_ignore_ascii_case("websocket");
        } else if name.eq_ignore_ascii_case("connection") {
            connection |= value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
        } else if name.eq_ignore_ascii_case("sec-websocket-accept") {
            accepted |= value.as_bytes() == accept;
        }
    }
    if websocket && connection && accepted {
        Ok(())
    } else {
        Err("invalid WebSocket upgrade headers")
    }
}

pub(crate) struct FixedText {
    bytes: [u8; 256],
    len: usize,
}
impl FixedText {
    pub(crate) const fn new() -> Self {
        Self {
            bytes: [0; 256],
            len: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    pub(crate) fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[..self.len]
    }
}

impl core::fmt::Write for FixedText {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let end = self.len + text.len();
        self.bytes
            .get_mut(self.len..end)
            .ok_or(core::fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

pub(crate) async fn send_frame_timed(
    socket: &mut TcpSocket<'_>,
    opcode: u8,
    data: &mut [u8],
) -> Result<i64, &'static str> {
    let mut header = [0; 8];
    header[0] = 0x80 | opcode;
    let mask_offset = if data.len() < 126 {
        header[1] = 0x80 | data.len() as u8;
        2
    } else {
        header[1] = 0xfe;
        header[2..4].copy_from_slice(&(data.len() as u16).to_be_bytes());
        4
    };
    let mask = &mut header[mask_offset..mask_offset + 4];
    Rng::new().read(mask);
    for (index, byte) in data.iter_mut().enumerate() {
        *byte ^= mask[index % 4];
    }
    socket.wait_write_ready().await;
    let written_at = Instant::now().as_micros() as i64;
    socket
        .write_all(&header[..mask_offset + 4])
        .await
        .map_err(|_| "WebSocket frame write")?;
    socket
        .write_all(data)
        .await
        .map_err(|_| "WebSocket payload write")?;
    Ok(written_at)
}
