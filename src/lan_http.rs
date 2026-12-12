//! Bounded HTTP/1.0 requests to the local JSON services.

use alloc::vec::Vec;
use core::net::Ipv4Addr;

use embassy_net::{Stack, tcp::TcpSocket};
use embedded_io_async::{Read, Write as _};

const MAX_HEADERS: usize = 4096;
const TCP_RX: usize = 4096;
const TCP_TX: usize = 1024;
const READ_CHUNK: usize = 1024;

#[derive(Debug)]
pub(crate) enum Error {
    Connection,
    InvalidResponse,
    ResponseTooLarge,
}

pub(crate) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

pub(crate) async fn exchange(
    stack: Stack<'_>,
    endpoint: (Ipv4Addr, u16),
    request: &[u8],
    max_body: usize,
) -> Result<Response, Error> {
    let mut buffers = crate::board::allocate_buffer(
        TCP_RX + TCP_TX + READ_CHUNK,
        esp_alloc::MemoryCapability::External,
    )
    .ok_or(Error::ResponseTooLarge)?;
    let (rx, remaining) = buffers.split_at_mut(TCP_RX);
    let (tx, scratch) = remaining.split_at_mut(TCP_TX);
    let mut socket = TcpSocket::new(stack, rx, tx);
    socket
        .connect(endpoint)
        .await
        .map_err(|_| Error::Connection)?;
    socket
        .write_all(request)
        .await
        .map_err(|_| Error::Connection)?;
    read_response(&mut socket, scratch, max_body).await
}

async fn read_response(
    reader: &mut impl Read,
    scratch: &mut [u8],
    max_body: usize,
) -> Result<Response, Error> {
    let mut response = Vec::new();
    let header_end = loop {
        let len = reader.read(scratch).await.map_err(|_| Error::Connection)?;
        if len == 0 {
            return Err(Error::InvalidResponse);
        }
        let scan_from = response.len().saturating_sub(3);
        response.extend_from_slice(&scratch[..len]);
        if let Some(end) = response[scan_from..]
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
        {
            break scan_from + end + 4;
        }
        if response.len() >= MAX_HEADERS {
            return Err(Error::InvalidResponse);
        }
    };
    if header_end > MAX_HEADERS {
        return Err(Error::InvalidResponse);
    }
    let (status, body_len) = response_headers(&response[..header_end])?;
    if body_len > max_body {
        return Err(Error::ResponseTooLarge);
    }

    response.drain(..header_end);
    response.truncate(body_len);
    let received = response.len();
    response
        .try_reserve_exact(body_len - received)
        .map_err(|_| Error::ResponseTooLarge)?;
    response.resize(body_len, 0);
    reader
        .read_exact(&mut response[received..])
        .await
        .map_err(|_| Error::InvalidResponse)?;
    Ok(Response {
        status,
        body: response,
    })
}

fn response_headers(headers: &[u8]) -> Result<(u16, usize), Error> {
    let mut lines = core::str::from_utf8(headers)
        .map_err(|_| Error::InvalidResponse)?
        .lines();
    let mut status = lines
        .next()
        .ok_or(Error::InvalidResponse)?
        .split_ascii_whitespace();
    if !matches!(status.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return Err(Error::InvalidResponse);
    }
    let status = status
        .next()
        .and_then(|code| code.parse().ok())
        .filter(|code| (200..=599).contains(code))
        .ok_or(Error::InvalidResponse)?;
    if status == 204 || status == 304 {
        return Ok((status, 0));
    }
    let mut length = None;
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(Error::InvalidResponse);
        }
        if name.eq_ignore_ascii_case("content-length") {
            let value = value.trim().parse().map_err(|_| Error::InvalidResponse)?;
            if length
                .replace(value)
                .is_some_and(|previous| previous != value)
            {
                return Err(Error::InvalidResponse);
            }
        }
    }
    Ok((status, length.ok_or(Error::InvalidResponse)?))
}
