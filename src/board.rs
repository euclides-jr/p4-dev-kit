use crate::{app::App, audio, gt911, usb_host, waveshare_5dsi_touch_a};
use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use esp_hal::{
    clock::CpuClock,
    gpio::{Level, Output, OutputConfig},
    i2c::master::{Config as I2cConfig, I2c},
    i2s::master::I2s,
    mipi_dsi::{Config as DsiConfig, DataLanes, MipiDsi},
    system::Stack,
    time::Rate,
    timer::timg::TimerGroup,
    usb::otg::Usb,
};
use static_cell::{ConstStaticCell, StaticCell};

#[allow(
    clippy::large_stack_frames,
    reason = "it's not unusual to allocate larger buffers etc. in main"
)]
pub async fn run(spawner: Spawner) -> ! {
    // generator version: 2.0.0
    // generator parameters: -o esp32p4 -o embassy -o unstable-hal -o codex --toolchain stable

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    crate::remote_log::init();
    let mut flash = esp_hal::flash::Flash::new(peripherals.FLASH, Default::default())
        .expect("the bootloader identified the flash chip");
    crate::crash::boot(&mut flash);
    log::info!("P4 display firmware starting");

    // Keep small working allocations in SRAM while leaving enough main-stack
    // headroom for the ESP-Hosted protobuf encoder/decoder call chain.
    esp_alloc::heap_allocator!(size: 32 * 1024);
    // RAM that the bootloader no longer needs. The region is 60 KiB, but leave its
    // end alone: the ROM's stacks are there, and core 1 starts in ROM later on.
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 48 * 1024);

    // The 720x1280 RGB565 framebuffer must live in PSRAM and be 64-byte aligned
    // for the MIPI-DSI VDMA engine.
    esp_alloc::psram_allocator!(
        peripherals.PSRAM,
        esp_hal::psram,
        esp_hal::psram::PsramConfig {
            timing: esp_hal::psram::PsramTimingParams::MHZ_125,
            ..Default::default()
        }
    );

    log::info!("PSRAM initialized");

    log::info!("Hello from the ESP32-P4-WIFI6-DEV-KIT!");

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timg0.timer0);

    // The Wi-Fi coprocessor is wired to SDMMC slot 1 on this board.
    static SD_HOST: StaticCell<esp_hal::sdmmc::SdHostController<'static>> = StaticCell::new();
    let host = SD_HOST.init(
        esp_hal::sdmmc::SdHostController::new(peripherals.SDHOST, Default::default())
            .expect("configure SDMMC controller"),
    );
    let slot = host
        .slot::<1>(Default::default())
        .expect("configure Wi-Fi SDIO slot")
        .with_clk(peripherals.GPIO18)
        .with_cmd(peripherals.GPIO19)
        .with_data0(peripherals.GPIO14)
        .with_data1(peripherals.GPIO15)
        .with_data2(peripherals.GPIO16)
        .with_data3(peripherals.GPIO17)
        .into_async();
    let reset = Output::new(peripherals.GPIO54, Level::Low, OutputConfig::default());

    // The display's backlight controller is at 0x45 on GPIO7/GPIO8.
    let mut i2c = I2c::new(
        peripherals.I2C1,
        I2cConfig::default().with_frequency(Rate::from_khz(100)),
    )
    .expect("configure display I2C")
    .with_sda(peripherals.GPIO7)
    .with_scl(peripherals.GPIO8);
    // The panel controller may need time to become ready after power-up.
    let mut backlight_setup = false;
    for _ in 0..20 {
        let result = (|| {
            i2c.write(0x45, &[0x95, 0x11])?;
            i2c.write(0x45, &[0x95, 0x17])?;
            i2c.write(0x45, &[0x96, 0x00])
        })();
        if result.is_ok() {
            backlight_setup = true;
            break;
        }
        Timer::after_millis(100).await;
    }
    if !backlight_setup {
        log::info!("Backlight controller did not respond during startup");
    }
    Timer::after_millis(1000).await;

    let amplifier = Output::new(peripherals.GPIO53, Level::Low, OutputConfig::default());
    let audio = match I2s::new(peripherals.I2S0, peripherals.DMA_CH1, audio::i2s_config()) {
        Ok(i2s) => {
            let i2s = i2s.with_mclk(peripherals.GPIO13).into_async();
            let tx = i2s
                .i2s_tx
                .with_bclk(peripherals.GPIO12)
                .with_ws(peripherals.GPIO10)
                .with_dout(peripherals.GPIO9)
                .build();
            let rx = i2s.i2s_rx.with_din(peripherals.GPIO11).build();
            match audio::Audio::new(&mut i2c, tx, rx, amplifier) {
                Ok(audio) => Some(audio.check_dma().await),
                Err(error) => {
                    log::info!("ES8311 initialization failed: {error:?}");
                    None
                }
            }
        }
        Err(error) => {
            log::info!("Audio I2S initialization failed: {error:?}");
            None
        }
    };

    if let Some(audio) = audio
        && option_env!("SENDSPIN_SERVER_IP").is_some()
        && option_env!("SENDSPIN_IDENTITY_KEY").is_some()
    {
        use crate::sendspin::pcm;
        use esp_alloc::MemoryCapability::{External, Internal};

        let buffers = allocate_buffer(pcm::PSRAM_BYTES, External);
        let crypto = allocate_buffer(pcm::CRYPTO_BYTES, Internal).or_else(|| {
            log::info!("Sendspin: using PSRAM for crypto buffers");
            allocate_buffer(pcm::CRYPTO_BYTES, External)
        });
        if let (Some(buffers), Some(crypto)) = (buffers, crypto) {
            pcm::init(
                alloc::boxed::Box::leak(buffers),
                alloc::boxed::Box::leak(crypto),
            );
            // Refill I2S while the UI executor is busy rendering a frame.
            static AUDIO_EXECUTOR: StaticCell<esp_rtos::embassy::InterruptExecutor<2>> =
                StaticCell::new();
            let audio_spawner = AUDIO_EXECUTOR
                .init(esp_rtos::embassy::InterruptExecutor::new(
                    peripherals.FROM_CPU_INTR2,
                ))
                .start(esp_hal::interrupt::Priority::Priority1);
            let (tx, rx, amplifier) = audio.into_parts();
            crate::mic::provide(rx);
            let always_on = crate::audio::intercom_enabled();
            spawner.spawn(crate::audio::log_playback().expect("spawn audio logger once"));
            audio_spawner
                .spawn(crate::audio::playback(tx, amplifier, always_on).expect("spawn audio once"));
        } else {
            log::info!("Sendspin: unable to allocate playback buffers");
        }
    }

    // Construct and drive Slint and DSI on core 1. The blocking I2C bus is
    // handed over after codec setup, before its touch interrupt is installed.
    static DISPLAY_STACK: ConstStaticCell<Stack<{ 24 * 1024 }>> =
        ConstStaticCell::new(Stack::new());
    static DISPLAY_EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
    let dsi = peripherals.MIPI_DSI;
    let vdma = peripherals.VDMA_CH0;
    esp_rtos::start_second_core(
        peripherals.CPU_CTRL,
        DISPLAY_STACK.take(),
        move || {
            DISPLAY_EXECUTOR
                .init(esp_rtos::embassy::Executor::new())
                .run(|spawner| {
                    spawner.spawn(
                        run_display(spawner, dsi, vdma, i2c, backlight_setup)
                            .expect("spawn display once"),
                    );
                });
        },
    );

    // USB host stays off the display executor so rendering cannot delay its polling.
    spawner.spawn(usb_host::run(Usb::new_hs(peripherals.USB_HS)).expect("spawn USB host once"));
    spawner.spawn(crate::wifi::run(slot, reset, flash, spawner).expect("spawn Wi-Fi task once"));
    log::info!(
        "Main stack: {} bytes usable, {} never used so far",
        crate::stack::usable_bytes(),
        crate::stack::unused_bytes()
    );
    // Last: the steps above may block for longer than the watchdog allows.
    crate::watchdog::start(spawner, peripherals.TIMG1);
    core::future::pending().await
}

#[embassy_executor::task]
async fn run_display(
    spawner: Spawner,
    dsi: esp_hal::peripherals::MIPI_DSI<'static>,
    vdma: esp_hal::peripherals::VDMA_CH0<'static>,
    mut i2c: I2c<'static, esp_hal::Blocking>,
    backlight_setup: bool,
) {
    let framebuffer = waveshare_5dsi_touch_a::allocate_framebuffer();
    let backbuffer = waveshare_5dsi_touch_a::allocate_framebuffer();
    let mut app = App::new().expect("initialize player screen");
    app.draw(&mut framebuffer.0);

    log::info!("Slint framebuffer drawn");
    let touch = gt911::Gt911::detect(&mut i2c);
    log::info!("GT911 touchscreen detected: {}", touch.is_some());
    if let Some(touch) = &touch {
        if let Err(error) = touch.check_status(&mut i2c) {
            log::info!("GT911 status check failed: {error:?}");
        }
    }
    let mut bus = MipiDsi::new(
        dsi,
        vdma,
        DsiConfig::default()
            .with_num_data_lanes(DataLanes::_2)
            .with_lane_bit_rate_mbps(waveshare_5dsi_touch_a::LANE_BIT_RATE_MBPS),
    )
    .expect("initialize MIPI-DSI PHY");

    waveshare_5dsi_touch_a::initialize_panel(&mut bus).expect("initialize HX8394 panel");
    let mut display = bus
        .dpi(
            waveshare_5dsi_touch_a::DPI_CONFIG,
            &[&mut framebuffer.0, &mut backbuffer.0],
        )
        .expect("start MIPI-DSI video stream");
    log::info!(
        "Waveshare 5-DSI-TOUCH-A display is streaming on {:?}",
        esp_hal::system::Cpu::current()
    );
    spawner.spawn(gt911::run(touch, i2c, backlight_setup).expect("spawn display I2C once"));
    let bridge = esp_hal::peripherals::MIPI_DSI_BRIDGE::regs();
    let mut underrun_checks = 0;
    let mut report_at = embassy_time::Instant::now() + Duration::from_secs(5);
    loop {
        if bridge.int_raw().read().underrun().bit_is_set() {
            bridge.int_clr().write(|w| w.underrun().clear_bit_by_one());
            underrun_checks += 1;
        }
        let now = embassy_time::Instant::now();
        if now >= report_at {
            if underrun_checks > 0 {
                log::warn!("Display scanout underrun checks in last 5 s: {underrun_checks}");
            }
            underrun_checks = 0;
            report_at = now + Duration::from_secs(5);
        }
        crate::watchdog::DISPLAY.beat();
        app.update();
        if app.draw(display.framebuffer_mut()) {
            display.commit();
            if embassy_time::with_timeout(
                Duration::from_millis(100),
                display.wait_for_vsync_async(),
            )
            .await
            .is_err()
            {
                log::info!("Display VSYNC missing; waiting before drawing again");
                display.wait_for_vsync_async().await;
            }
            app.presented();
            // VSYNC already paces drawn frames; keep the camera stream at its own rate.
            if app.camera_streaming() {
                continue;
            }
        }
        Timer::after_millis(16).await;
    }
}

pub(crate) fn allocate_buffer(
    len: usize,
    capability: esp_alloc::MemoryCapability,
) -> Option<alloc::boxed::Box<[u8]>> {
    let layout = core::alloc::Layout::array::<u8>(len).unwrap();
    // SAFETY: The allocation is unique and uses the global allocator. All bytes
    // are initialized before ownership passes to the boxed slice.
    unsafe {
        let memory = esp_alloc::HEAP.alloc_caps(capability.into(), layout);
        if memory.is_null() {
            return None;
        }
        memory.write_bytes(0, len);
        Some(alloc::boxed::Box::from_raw(
            core::ptr::slice_from_raw_parts_mut(memory, len),
        ))
    }
}
