use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use aligned::{A4, Aligned};
use embassy_futures::join::join;
use embassy_net::{Config, Stack, StackResources};
use embassy_net_driver_channel::{
    self as channel,
    driver::{HardwareAddress, LinkState},
};
use embassy_time::{Delay, Duration, Instant, Timer, with_timeout};
use esp_hal::{Async, gpio::Output, rng::Rng, sdmmc::Slot};
use esp_hosted::{
    RpcIdP as RpcId, RpcP as Rpc, RpcTypeP as RpcType,
    proto::{self, Rpc_::Payload},
};
use micropb::{MessageDecode, PbDecoder};
use sdio::{MmcError, sdio::SdioCard};
use static_cell::{ConstStaticCell, StaticCell};

const SSID: &str = env!("P4_WIFI_SSID");
/// ESP Studio's own access point, so that the image does not hold the real passphrase.
#[cfg(feature = "simulator")]
const PASSWORD: &[u8] = b"esp-studio";
#[cfg(all(has_wifi_password, not(feature = "simulator")))]
const PASSWORD: &[u8] = include_bytes!("../.cargo/wifi-password");
#[cfg(not(any(has_wifi_password, feature = "simulator")))]
const PASSWORD: &[u8] = b"";
const FUNCTION: u8 = 1;
const BLOCK: usize = 512;
/// What frames to the C6 are padded to. Longer ones take a transfer of whole blocks and one of
/// the rest, which esp-emu 1.7.0 takes for two packets, so there it is whole blocks only.
const TX_UNIT: usize = if cfg!(feature = "simulator") {
    BLOCK
} else {
    4
};
const FRAME: usize = 1536;
const MTU: usize = 1514;
const TOKEN_REGISTER: u32 = 0x044;
const PACKET_LENGTH_REGISTER: u32 = 0x060;
const HOST_INTERRUPT_REGISTER: u32 = 0x08c;
const RX_MASK: u32 = 0x000f_ffff;
const TX_MASK: u32 = 0x0fff;
const FIFO_END: u32 = 0x1f800;
const HEADER: usize = 12;
const SERIAL_TLV: usize = 12;
/// With no data frame from the C6 for this long, ARP the gateway to provoke one.
const RX_PROBE_AFTER: Duration = Duration::from_secs(10);
const RX_PROBE_INTERVAL: Duration = Duration::from_secs(5);
/// The C6 can stay "associated" after losing the AP without sending
/// EventStaDisconnected. Past this much RX silence the link is declared dead
/// and the C6 is reset.
const RX_DEAD_AFTER: Duration = Duration::from_secs(30);
/// Joining can also fail over and over (WPA handshake timeouts) until the C6 is
/// reset. A slow but successful join was seen to take 27 s.
const JOIN_DEAD_AFTER: Duration = Duration::from_secs(60);

static CONNECTED: AtomicBool = AtomicBool::new(false);
/// Current DHCP address and gateway (big-endian octets), or 0 without a lease.
static LEASE_ADDRESS: AtomicU32 = AtomicU32::new(0);
static LEASE_GATEWAY: AtomicU32 = AtomicU32::new(0);

pub(crate) fn is_connected() -> bool {
    CONNECTED.load(Ordering::Relaxed)
}

fn publish_link(runner: &mut channel::Runner<'_, MTU>, associated: bool) {
    runner.set_link_state(if associated {
        LinkState::Up
    } else {
        LinkState::Down
    });
    CONNECTED.store(associated, Ordering::Relaxed);
}

type Card = SdioCard<Slot<'static, 1, Async>, Delay>;

#[derive(Debug)]
enum Error {
    Bus(MmcError),
    Timeout,
    Frame,
    Rpc(RpcId, i32),
    Credentials,
    /// Associated, but nothing received, even in reply to gateway ARP probes;
    /// or unable to join for too long.
    LinkDead,
}

impl From<MmcError> for Error {
    fn from(error: MmcError) -> Self {
        Self::Bus(error)
    }
}

struct Hosted {
    card: Card,
    rx_bytes: u32,
    tx_buffers: u32,
    uid: u32,
    associated: bool,
    message: alloc::boxed::Box<Rpc>,
    response: alloc::boxed::Box<Rpc>,
}

struct Frames<'a>(&'a [u8]);

impl<'a> Iterator for Frames<'a> {
    type Item = (u8, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let header = self.0.get(..HEADER)?;
        let length = usize::from(u16::from_le_bytes([header[2], header[3]]));
        let offset = usize::from(u16::from_le_bytes([header[4], header[5]]));
        if offset < HEADER || length == 0 {
            return None;
        }
        let payload = self.0.get(offset..offset + length)?;
        self.0 = &self.0[offset + length..];
        Some((header[0] & 0x0f, payload))
    }
}

impl Hosted {
    async fn register(&mut self, address: u32) -> Result<u32, Error> {
        let mut data = Aligned::<A4, _>([0; 4]);
        self.card
            .cmd53_read_bytes(FUNCTION, true, address, &mut data)
            .await?;
        Ok(u32::from_le_bytes(*data))
    }

    async fn receive<'a>(
        &mut self,
        buffer: &'a mut Aligned<A4, [u8]>,
    ) -> Result<Frames<'a>, Error> {
        let counter = self.register(PACKET_LENGTH_REGISTER).await? & RX_MASK;
        let len = counter.wrapping_sub(self.rx_bytes) & RX_MASK;
        if len == 0 || counter == RX_MASK {
            return Ok(Frames(&[]));
        }
        let padded = (len as usize).next_multiple_of(4);
        if padded > buffer.len() {
            log::info!("SDIO RX batch {len} exceeds buffer {}", buffer.len());
            return Err(Error::Frame);
        }
        self.card
            .cmd53_read::<BLOCK>(FUNCTION, FIFO_END - len, &mut buffer[..padded])
            .await?;
        self.rx_bytes = counter;
        let data: &[u8] = buffer;
        Ok(Frames(&data[..len as usize]))
    }

    async fn send(&mut self, frame: &Aligned<A4, [u8]>, len: usize) -> Result<(), Error> {
        let wait_for_credit = async {
            loop {
                let counter = (self.register(TOKEN_REGISTER).await? >> 16) & TX_MASK;
                if counter.wrapping_sub(self.tx_buffers) & TX_MASK != 0 {
                    return Ok::<_, Error>(());
                }
                Timer::after_millis(2).await;
            }
        };
        with_timeout(Duration::from_millis(500), wait_for_credit)
            .await
            .map_err(|_| Error::Timeout)??;
        with_timeout(
            Duration::from_secs(2),
            self.card.cmd53_write::<BLOCK>(
                FUNCTION,
                FIFO_END - len as u32,
                &frame[..len.next_multiple_of(TX_UNIT)],
            ),
        )
        .await
        .map_err(|_| {
            log::info!("ESP-Hosted SDIO TX stalled");
            Error::Timeout
        })??;
        self.tx_buffers = (self.tx_buffers + 1) & TX_MASK;
        Ok(())
    }

    async fn init_card(&mut self) -> Result<(), Error> {
        self.card.reacquire(20_000_000).await?;
        self.card.enable_functions(1 << FUNCTION).await?;
        self.card.set_block_size(FUNCTION, BLOCK as u16).await?;
        self.card
            .cmd52_write(FUNCTION, HOST_INTERRUPT_REGISTER, 1)
            .await?;
        Ok(())
    }

    async fn init(&mut self, rx: &mut Aligned<A4, [u8]>) -> Result<(), Error> {
        // Match ESP-Hosted transport_card_init: 15 attempts, spaced by 100 ms,
        // without resetting the coprocessor between failed card probes.
        for attempt in 1..=15 {
            let result = self.init_card().await;
            Timer::after_millis(100).await;
            match result {
                Ok(()) => {
                    log::info!("SDIO card acquired (attempt {attempt})");
                    break;
                }
                Err(error) if attempt == 15 => return Err(error),
                Err(_) => {}
            }
        }
        loop {
            if self.receive(rx).await?.any(|(interface, payload)| {
                interface == 5
                    && payload.len() >= 2
                    && payload[0] == 0x22
                    && usize::from(payload[1]) <= payload.len() - 2
            }) {
                return Ok(());
            }
            Timer::after_millis(10).await;
        }
    }

    fn handle_event(&mut self) {
        match &self.message.payload {
            Some(Payload::EventStaConnected(_)) => {
                log::info!("Wi-Fi associated");
                self.associated = true;
            }
            Some(Payload::EventStaDisconnected(event)) => {
                // Reason codes are IEEE 802.11 / esp_wifi `wifi_err_reason_t`.
                log::warn!(
                    "Wi-Fi disassociated: reason={} rssi={}",
                    event.sta_disconnected.reason,
                    event.sta_disconnected.rssi
                );
                self.associated = false;
            }
            _ => {}
        }
    }

    async fn rpc(
        &mut self,
        rx: &mut Aligned<A4, [u8]>,
        id: RpcId,
        payload: Payload,
    ) -> Result<(), Error> {
        self.uid = self.uid.wrapping_add(1);
        let uid = self.uid;
        let mut storage = Aligned::<A4, _>([0; BLOCK]);
        let frame: &mut [u8] = &mut *storage;
        let len = esp_hosted::setup_rpc_proto(
            frame,
            Rpc {
                msg_type: RpcType::Req,
                msg_id: id,
                uid,
                payload: Some(payload),
            },
        )
        .map_err(|_| Error::Frame)?;
        self.send(&storage, len).await?;
        let response = async {
            loop {
                let mut matched = false;
                for (interface, data) in self.receive(rx).await? {
                    if decode_rpc(interface, data, &mut self.message) {
                        self.handle_event();
                        if self.message.uid == uid
                            && self.message.msg_type == RpcType::Resp
                            && self.message.msg_id.0 == id.0 + 256
                            && self.message.payload.is_some()
                        {
                            core::mem::swap(&mut self.message, &mut self.response);
                            matched = true;
                        }
                    }
                }
                if matched {
                    core::mem::swap(&mut self.message, &mut self.response);
                    return Ok(());
                }
                Timer::after_millis(5).await;
            }
        };
        match with_timeout(Duration::from_secs(3), response).await {
            Ok(result) => result,
            Err(_) => Err(Error::Rpc(id, -1)),
        }
    }

    async fn configure(
        &mut self,
        rx: &mut Aligned<A4, [u8]>,
        password: &[u8],
    ) -> Result<[u8; 6], Error> {
        let mut init = proto::Rpc_Req_WifiInit::default();
        init.set_cfg(proto::wifi_init_config {
            static_rx_buf_num: 10,
            dynamic_rx_buf_num: 32,
            tx_buf_type: 1,
            dynamic_tx_buf_num: 32,
            ampdu_rx_enable: 1,
            ampdu_tx_enable: 1,
            rx_ba_win: 6,
            beacon_max_len: 752,
            mgmt_sbuf_num: 32,
            espnow_max_encrypt_num: 7,
            magic: 0x1f2f3f4f,
            ..Default::default()
        });
        self.command(rx, RpcId::ReqWifiInit, Payload::ReqWifiInit(init))
            .await?;
        self.command(
            rx,
            RpcId::ReqSetWifiMode,
            Payload::ReqSetWifiMode(proto::Rpc_Req_SetMode { mode: 1 }),
        )
        .await?;
        let mut station = proto::wifi_sta_config::default();
        station
            .ssid
            .extend_from_slice(SSID.as_bytes())
            .map_err(|_| Error::Credentials)?;
        station
            .password
            .extend_from_slice(password)
            .map_err(|_| Error::Credentials)?;
        station.set_threshold(proto::wifi_scan_threshold {
            rssi: -127,
            authmode: 3,
        });
        station.set_pmf_cfg(proto::wifi_pmf_config {
            capable: true,
            required: false,
        });
        let mut config = proto::Rpc_Req_WifiSetConfig::default();
        config.set_cfg(proto::wifi_config {
            u: Some(proto::wifi_config_::U::Sta(station)),
        });
        self.command(
            rx,
            RpcId::ReqWifiSetConfig,
            Payload::ReqWifiSetConfig(config),
        )
        .await?;
        self.command(
            rx,
            RpcId::ReqWifiStart,
            Payload::ReqWifiStart(Default::default()),
        )
        .await?;
        self.rpc(
            rx,
            RpcId::ReqGetMacAddress,
            Payload::ReqGetMacAddress(proto::Rpc_Req_GetMacAddress { mode: 0 }),
        )
        .await?;
        match self.message.payload.as_ref() {
            Some(Payload::RespGetMacAddress(reply)) if reply.resp == 0 => {
                reply.mac.as_slice().try_into().map_err(|_| Error::Frame)
            }
            Some(Payload::RespGetMacAddress(reply)) => {
                Err(Error::Rpc(RpcId::ReqGetMacAddress, reply.resp))
            }
            _ => Err(Error::Frame),
        }
    }

    async fn command(
        &mut self,
        rx: &mut Aligned<A4, [u8]>,
        id: RpcId,
        payload: Payload,
    ) -> Result<(), Error> {
        self.rpc(rx, id, payload).await?;
        let status = match self.message.payload.as_ref() {
            Some(Payload::RespWifiInit(reply)) => reply.resp,
            Some(Payload::RespSetWifiMode(reply)) => reply.resp,
            Some(Payload::RespWifiSetConfig(reply)) => reply.resp,
            Some(Payload::RespWifiStart(reply)) => reply.resp,
            Some(Payload::RespWifiConnect(reply)) => reply.resp,
            _ => return Err(Error::Frame),
        };
        if status == 0 {
            Ok(())
        } else {
            Err(Error::Rpc(id, status))
        }
    }

    /// Wraps an Ethernet frame for the C6's station interface and sends it.
    async fn send_ethernet(
        &mut self,
        tx: &mut Aligned<A4, [u8; FRAME]>,
        packet: &[u8],
    ) -> Result<(), Error> {
        let frame: &mut [u8] = &mut **tx;
        let len = HEADER + packet.len();
        frame[..HEADER].fill(0);
        frame[0] = 1;
        frame[2..4].copy_from_slice(&(packet.len() as u16).to_le_bytes());
        frame[4..6].copy_from_slice(&(HEADER as u16).to_le_bytes());
        frame[HEADER..len].copy_from_slice(packet);
        frame[len..len.next_multiple_of(TX_UNIT)].fill(0);
        let checksum = frame[..len]
            .iter()
            .fold(0u16, |sum, &byte| sum.wrapping_add(u16::from(byte)));
        frame[6..8].copy_from_slice(&checksum.to_le_bytes());
        self.send(tx, len).await
    }

    async fn run_network(
        &mut self,
        rx: &mut Aligned<A4, [u8]>,
        runner: &mut channel::Runner<'_, MTU>,
        mac: [u8; 6],
    ) -> Result<(), Error> {
        let mut tx = Aligned::<A4, _>([0; FRAME]);
        let mut reconnect = embassy_time::Instant::now();
        // Data-path liveness: the last station-interface frame from the C6.
        let mut last_rx = Instant::now();
        let mut last_associated = Instant::now();
        let mut next_probe = Instant::now();
        // Transport health, logged on serial so it survives a dead network.
        let (mut loops, mut rx_frames, mut tx_frames) = (0u32, 0u32, 0u32);
        let mut report_at = embassy_time::Instant::now() + Duration::from_secs(10);
        loop {
            loops = loops.wrapping_add(1);
            if embassy_time::Instant::now() >= report_at {
                log::info!(
                    "Wi-Fi link: loops={loops} rx_frames={rx_frames} tx_frames={tx_frames} associated={}",
                    self.associated
                );
                (loops, rx_frames, tx_frames) = (0, 0, 0);
                report_at += Duration::from_secs(10);
            }
            let now = Instant::now();
            if self.associated {
                last_associated = now;
            } else {
                last_rx = now;
            }
            if now - last_associated >= JOIN_DEAD_AFTER {
                log::warn!(
                    "Wi-Fi not joined for {} s; resetting C6",
                    (now - last_associated).as_secs()
                );
                return Err(Error::LinkDead);
            } else if now - last_rx >= RX_DEAD_AFTER {
                log::warn!(
                    "Wi-Fi link dead: associated but nothing received for {} s; resetting C6",
                    (now - last_rx).as_secs()
                );
                return Err(Error::LinkDead);
            } else if now - last_rx >= RX_PROBE_AFTER && now >= next_probe {
                next_probe = now + RX_PROBE_INTERVAL;
                let gateway = LEASE_GATEWAY.load(Ordering::Relaxed);
                if gateway != 0 {
                    log::info!(
                        "Wi-Fi RX silent for {} s; probing gateway",
                        (now - last_rx).as_secs()
                    );
                    let request =
                        arp_request(mac, LEASE_ADDRESS.load(Ordering::Relaxed), gateway);
                    self.send_ethernet(&mut tx, &request).await?;
                }
            }
            if !self.associated && embassy_time::Instant::now() >= reconnect {
                log::info!("Wi-Fi reconnecting");
                if let Err(error) = self
                    .command(
                        rx,
                        RpcId::ReqWifiConnect,
                        Payload::ReqWifiConnect(Default::default()),
                    )
                    .await
                {
                    if matches!(error, Error::Bus(_) | Error::Timeout | Error::Frame) {
                        return Err(error);
                    }
                    report(error);
                }
                reconnect = embassy_time::Instant::now() + Duration::from_secs(10);
            }
            let frames = {
                use embassy_futures::select::{Either, select};
                let mut receive = core::pin::pin!(self.receive(rx));
                match select(receive.as_mut(), Timer::after_secs(2)).await {
                    Either::First(result) => result?,
                    Either::Second(()) => {
                        let r = unsafe { &*esp32p4::SDHOST::ptr() };
                        log::info!(
                            "SDIO stalled: cmd={:08x} irq={:08x} mask={:08x} dma={:08x} dma_mask={:08x} status={:08x} bytes={} card={} dma_count={}",
                            r.cmd().read().bits(),
                            r.rintsts().read().bits(),
                            r.intmask().read().bits(),
                            r.idsts().read().bits(),
                            r.idinten().read().bits(),
                            r.status().read().bits(),
                            r.bytcnt().read().bits(),
                            r.tcbcnt().read().bits(),
                            r.tbbcnt().read().bits()
                        );
                        return Err(Error::Timeout);
                    }
                }
            };
            let mut active = false;
            for (interface, payload) in frames {
                active = true;
                rx_frames = rx_frames.wrapping_add(1);
                if interface == 1 {
                    last_rx = Instant::now();
                }
                if decode_rpc(interface, payload, &mut self.message) {
                    self.handle_event();
                } else if interface == 1 && self.associated && payload.len() <= MTU {
                    // Never await RX space here: the network stack can be
                    // waiting for us to drain TX acknowledgements first.
                    if let Some(packet) = runner.try_rx_buf() {
                        packet[..payload.len()].copy_from_slice(payload);
                        runner.rx_done(payload.len());
                    }
                    embassy_futures::yield_now().await;
                }
            }
            publish_link(runner, self.associated);
            if let Some(packet) = runner.try_tx_buf() {
                active = true;
                tx_frames = tx_frames.wrapping_add(1);
                let result = if self.associated {
                    self.send_ethernet(&mut tx, packet).await
                } else {
                    Ok(())
                };
                runner.tx_done();
                result?;
            }
            if active {
                // Let the network stack consume RX and enqueue ACKs before
                // polling SDIO again. Throttle only when traffic is idle.
                embassy_futures::yield_now().await;
            } else {
                Timer::after_millis(3).await;
            }
        }
    }

    async fn restart(
        &mut self,
        rx: &mut Aligned<A4, [u8]>,
        reset: &mut Output<'_>,
        password: &[u8],
    ) -> [u8; 6] {
        loop {
            self.rx_bytes = 0;
            self.tx_buffers = 0;
            self.associated = false;
            // ESP-Hosted reset_slave: establish HIGH, pulse LOW, then settle.
            reset.set_high();
            Timer::after_millis(10).await;
            reset.set_low();
            Timer::after_millis(10).await;
            reset.set_high();
            // ESP_HOSTED_HOST_CP_RESET_SETTLE_MS defaults to 1500 for SDIO.
            Timer::after_millis(1500).await;
            let result = match with_timeout(Duration::from_secs(5), self.init(rx)).await {
                Ok(Ok(())) => {
                    log::info!("ESP-Hosted initialization event received from C6");
                    self.configure(rx, password).await
                }
                Ok(Err(error)) => Err(error),
                Err(_) => Err(Error::Timeout),
            };
            match result {
                Ok(mac) => {
                    log::info!("Connecting to Wi-Fi {SSID}");
                    return mac;
                }
                Err(error) => report(error),
            }
            Timer::after_secs(5).await;
        }
    }
}

fn decode_rpc(interface: u8, payload: &[u8], rpc: &mut Rpc) -> bool {
    if interface != 3 || payload.len() < SERIAL_TLV {
        return false;
    }
    let tlv = &payload[..SERIAL_TLV];
    if tlv[0] != 1
        || tlv[1..3] != [6, 0]
        || tlv[9] != 2
        || (&tlv[3..9] != b"RPCRsp" && &tlv[3..9] != b"RPCEvt")
        || usize::from(u16::from_le_bytes([tlv[10], tlv[11]])) != payload.len() - SERIAL_TLV
    {
        return false;
    }
    let data = &payload[SERIAL_TLV..];
    *rpc = Rpc::default();
    rpc.decode(&mut PbDecoder::new(data), data.len()).is_ok()
}

/// A broadcast ARP request for `target` (IPv4 octets as a big-endian u32).
fn arp_request(mac: [u8; 6], sender: u32, target: u32) -> [u8; 42] {
    let mut frame = [0u8; 42];
    frame[0..6].fill(0xff);
    frame[6..12].copy_from_slice(&mac);
    frame[12..14].copy_from_slice(&[0x08, 0x06]);
    // Ethernet, IPv4, 6-byte MAC, 4-byte address, request.
    frame[14..22].copy_from_slice(&[0, 1, 0x08, 0x00, 6, 4, 0, 1]);
    frame[22..28].copy_from_slice(&mac);
    frame[28..32].copy_from_slice(&sender.to_be_bytes());
    frame[38..42].copy_from_slice(&target.to_be_bytes());
    frame
}

fn report(error: Error) {
    match error {
        Error::Bus(error) => log::info!("ESP-Hosted SDIO error: {error:?}"),
        Error::Rpc(id, status) => {
            log::info!("ESP-Hosted RPC {} failed ({status:#x})", id.0)
        }
        error => log::info!("Wi-Fi startup or transport error: {error:?}"),
    }
}

async fn print_lease(stack: Stack<'_>) {
    loop {
        stack.wait_config_up().await;
        if let Some(config) = stack.config_v4() {
            log::info!("Wi-Fi joined {SSID}, IPv4 {}", config.address);
            let gateway = config.gateway.map_or(0, |gateway| gateway.to_bits());
            LEASE_ADDRESS.store(config.address.address().to_bits(), Ordering::Relaxed);
            LEASE_GATEWAY.store(gateway, Ordering::Relaxed);
        }
        stack.wait_config_down().await;
        LEASE_ADDRESS.store(0, Ordering::Relaxed);
        LEASE_GATEWAY.store(0, Ordering::Relaxed);
    }
}

#[embassy_executor::task]
pub async fn run(
    slot: Slot<'static, 1, Async>,
    mut reset: Output<'static>,
    flash: esp_hal::flash::Flash<'static, esp_hal::Blocking>,
    spawner: embassy_executor::Spawner,
) {
    let password = PASSWORD.strip_suffix(b"\n").unwrap_or(PASSWORD);
    let password = password.strip_suffix(b"\r").unwrap_or(password);
    if SSID.is_empty() || SSID.len() > 32 {
        log::info!("P4_WIFI_SSID must contain 1 to 32 bytes");
        return;
    }
    if !(8..=63).contains(&password.len())
        || !password.iter().all(|byte| matches!(byte, 0x20..=0x7e))
    {
        log::info!("Wi-Fi requires a local WPA2 passphrase in .cargo/wifi-password");
        return;
    }

    // The coprocessor can queue multiple frames before the host polls it.
    static RX: ConstStaticCell<Aligned<A4, [u8; 64 * 1024]>> =
        ConstStaticCell::new(Aligned([0; 64 * 1024]));
    let rx: &mut Aligned<A4, [u8]> = RX.take();
    let mut hosted = Hosted {
        card: SdioCard::new_uninit(slot, Delay),
        rx_bytes: 0,
        tx_buffers: 0,
        uid: 0,
        associated: false,
        message: alloc::boxed::Box::new(Rpc::default()),
        response: alloc::boxed::Box::new(Rpc::default()),
    };
    let mut mac = hosted.restart(rx, &mut reset, password).await;

    static CHANNEL: StaticCell<channel::State<MTU, 32, 8>> = StaticCell::new();
    // DHCP, DNS, NTP, remote log, Sendspin, Music Assistant, Home Assistant,
    // camera, intercom signaling and audio, and OTA.
    static RESOURCES: StaticCell<StackResources<17>> = StaticCell::new();
    let (mut transport, device) = channel::new(
        CHANNEL.init_with(channel::State::new),
        HardwareAddress::Ethernet(mac),
    );
    let rng = Rng::new();
    let seed = u64::from(rng.random()) << 32 | u64::from(rng.random());
    let (stack, mut network) = embassy_net::new(
        device,
        Config::dhcpv4(Default::default()),
        RESOURCES.init_with(StackResources::new),
        seed,
    );
    spawner.spawn(crate::wall_clock::synchronize(stack).unwrap());
    crate::remote_log::start(spawner, stack);
    crate::sendspin::start(spawner, stack);
    crate::music_library::start(spawner, stack);
    crate::home_assistant::start(spawner, stack);
    crate::timer_agent::start(spawner, stack);
    crate::camera::start(spawner, stack);
    // Intercom satellite audio, relayed by the NanoPi's PCM bridge.
    crate::intercom::start(spawner, stack);
    crate::intercom_audio::start(spawner, stack);
    crate::mic::start(spawner, stack);
    crate::speaker::start(spawner, stack);
    crate::ota::start(spawner, stack, flash);
    join(join(network.run(), print_lease(stack)), async {
        loop {
            if let Err(error) = hosted.run_network(rx, &mut transport, mac).await {
                report(error);
            }
            publish_link(&mut transport, false);
            mac = hosted.restart(rx, &mut reset, password).await;
            transport.set_hardware_address(HardwareAddress::Ethernet(mac));
        }
    })
    .await;
}
