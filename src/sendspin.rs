//! Fixed-address transport for the Sendspin client.
#[path = "sendspin/clock.rs"]
mod clock;
#[path = "sendspin/controller.rs"]
pub(crate) mod controller;
#[path = "sendspin/framing.rs"]
mod framing;
#[path = "sendspin/noise.rs"]
mod noise;
#[path = "sendspin/pcm.rs"]
pub(crate) mod pcm;
#[path = "sendspin/playback.rs"]
mod playback;
pub(crate) use playback::SAMPLE_RATE;
#[path = "sendspin/timebase.rs"]
mod timebase;

use crate::websocket;
use core::net::Ipv4Addr;
use embassy_executor::Spawner;
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_time::{Duration, Timer, with_timeout};

const PORT: u16 = 8927;

pub fn start(spawner: Spawner, stack: Stack<'static>) {
    let Some(address) = option_env!("SENDSPIN_SERVER_IP").filter(|_| pcm::enabled()) else {
        return;
    };
    match address.parse() {
        Ok(address) => spawner.spawn(probe(stack, address).unwrap()),
        Err(_) => log::info!("SENDSPIN_SERVER_IP must be an IPv4 address"),
    }
}

#[embassy_executor::task]
async fn probe(stack: Stack<'static>, address: Ipv4Addr) {
    let Some(buffers) = pcm::take_buffers() else {
        return;
    };
    stack.wait_config_up().await;
    let Some(identity) = noise::identity() else {
        log::info!("Set SENDSPIN_IDENTITY_KEY to a base64url-encoded 32-byte private key");
        return;
    };
    // Retain Music Assistant's volume and mute across transport/session failures.
    let mut settings = (25u8, false);
    let heartbeat = &crate::watchdog::SENDSPIN;
    loop {
        heartbeat.pause();
        stack.wait_config_up().await;
        heartbeat.beat();
        {
            let mut socket = TcpSocket::new(stack, &mut *buffers.tcp_rx, &mut *buffers.tcp_tx);
            socket.set_nagle_enabled(false);
            let handshake = async {
                websocket::upgrade(&mut socket, address, PORT, "/sendspin").await?;
                noise::handshake(&mut socket, &identity, buffers.frame, buffers.plaintext).await
            };
            match with_timeout(Duration::from_secs(10), handshake).await {
                Ok(Ok((transport, legacy))) => {
                    controller::set_connected(true);
                    let session = noise::run_session(
                        &mut socket,
                        transport,
                        legacy,
                        buffers.frame,
                        buffers.plaintext,
                        buffers.tx_frame,
                        &mut settings,
                    )
                    .await;
                    controller::set_connected(false);
                    pcm::reset();
                    if let Err(reason) = session {
                        log::info!(
                            "Sendspin session ended: {reason}, TCP state={:?}, RX={} bytes, TX={} bytes",
                            socket.state(),
                            socket.recv_queue(),
                            socket.send_queue()
                        );
                        socket.abort();
                        let _ = with_timeout(Duration::from_millis(250), socket.flush()).await;
                    }
                }
                Ok(Err(reason)) => log::info!("Sendspin probe failed: {}", reason),
                Err(_) => log::info!("Sendspin probe timed out"),
            }
        }
        Timer::after_secs(5).await;
    }
}
