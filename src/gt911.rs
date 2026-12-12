use core::sync::atomic::{AtomicBool, Ordering};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    Async, Blocking,
    i2c::master::{Error, I2c},
};

pub struct Gt911(u8);

pub static EVENTS: Channel<CriticalSectionRawMutex, Sample, 16> = Channel::new();
static WAKE_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn wake() {
    WAKE_REQUESTED.store(true, Ordering::Release);
}

const BACKLIGHT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const DEVICE_RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    Unchanged,
    Released,
    Pressed { x: u16, y: u16 },
}

impl Gt911 {
    pub fn detect(i2c: &mut I2c<'_, Blocking>) -> Option<Self> {
        [0x5d, 0x14].into_iter().find_map(|address| {
            let mut id = [0; 4];
            i2c.write_read(address, &[0x81, 0x40], &mut id).ok()?;
            id.starts_with(b"911").then_some(Self(address))
        })
    }

    pub fn check_status(&self, i2c: &mut I2c<'_, Blocking>) -> Result<(), Error> {
        let mut before = [0];
        let mut after = [0];
        i2c.write_read(self.0, &[0x81, 0x4e], &mut before)?;
        i2c.write(self.0, &[0x81, 0x4e, 0])?;
        i2c.write_read(self.0, &[0x81, 0x4e], &mut after)?;
        log::info!(
            "GT911 status before/after ACK: {:#04x} / {:#04x}",
            before[0],
            after[0]
        );
        Ok(())
    }

    async fn detect_async(i2c: &mut I2c<'_, Async>) -> Option<Self> {
        for address in [0x5d, 0x14] {
            let mut id = [0; 4];
            if i2c
                .write_read_async(address, &[0x81, 0x40], &mut id)
                .await
                .is_ok()
                && id.starts_with(b"911")
            {
                return Some(Self(address));
            }
        }
        None
    }

    async fn poll(&self, i2c: &mut I2c<'_, Async>) -> Result<Sample, Error> {
        let mut status = [0];
        i2c.write_read_async(self.0, &[0x81, 0x4e], &mut status)
            .await?;
        if status[0] & 0x80 == 0 {
            return Ok(Sample::Unchanged);
        }

        let mut points = [0; 5 * 8];
        let count = status[0] & 0x0f;
        let result = if (1..=5).contains(&count) {
            i2c.write_read_async(self.0, &[0x81, 0x4f], &mut points[..usize::from(count) * 8])
                .await
                .map(|()| Sample::Pressed {
                    x: u16::from_le_bytes([points[1], points[2]]),
                    y: u16::from_le_bytes([points[3], points[4]]),
                })
        } else {
            Ok(Sample::Released)
        };
        i2c.write_async(self.0, &[0x81, 0x4e, 0]).await?;
        result
    }
}

#[embassy_executor::task]
pub async fn run(mut touch: Option<Gt911>, i2c: I2c<'static, Blocking>, mut backlight_setup: bool) {
    let mut i2c = i2c.into_async();
    let mut backlight_on = None;
    let mut idle_deadline = Instant::now() + BACKLIGHT_IDLE_TIMEOUT;
    let mut backlight_retry_at = Instant::now();
    let mut touch_retry_at = Instant::now();
    let mut wake_gesture = false;
    let mut last = Sample::Released;
    let mut previous_error = None;
    loop {
        if WAKE_REQUESTED.swap(false, Ordering::AcqRel) {
            idle_deadline = Instant::now() + BACKLIGHT_IDLE_TIMEOUT;
        }
        if touch.is_none() && Instant::now() >= touch_retry_at {
            touch = Gt911::detect_async(&mut i2c).await;
            if touch.is_some() {
                idle_deadline = Instant::now() + BACKLIGHT_IDLE_TIMEOUT;
                log::info!("GT911 touchscreen detected after retry");
            }
            touch_retry_at = Instant::now() + DEVICE_RETRY_DELAY;
        }

        if let Some(device) = &touch {
            match device.poll(&mut i2c).await {
                Ok(sample) => {
                    if previous_error.take().is_some() && backlight_on == Some(true) {
                        idle_deadline = Instant::now() + BACKLIGHT_IDLE_TIMEOUT;
                    }
                    if sample != Sample::Unchanged && sample != last {
                        idle_deadline = Instant::now() + BACKLIGHT_IDLE_TIMEOUT;
                        if backlight_on != Some(true) && matches!(sample, Sample::Pressed { .. }) {
                            wake_gesture = true;
                        }
                        if !wake_gesture {
                            EVENTS.send(sample).await;
                        }
                        if sample == Sample::Released {
                            wake_gesture = false;
                        }
                        last = sample;
                    }
                }
                Err(error) => {
                    if previous_error != Some(error) {
                        log::info!("GT911 polling failed: {error:?}");
                        previous_error = Some(error);
                    }
                    if last != Sample::Released && !wake_gesture {
                        EVENTS.send(Sample::Released).await;
                        last = Sample::Released;
                    }
                }
            }
        }

        let now = Instant::now();
        let should_light = backlight_on.is_none()
            || touch.is_none()
            || (backlight_on == Some(true) && previous_error.is_some())
            || last != Sample::Released
            || now < idle_deadline;
        if backlight_on != Some(should_light) && now >= backlight_retry_at {
            let result = async {
                if !backlight_setup {
                    i2c.write_async(0x45, &[0x95, 0x11]).await?;
                    i2c.write_async(0x45, &[0x95, 0x17]).await?;
                    i2c.write_async(0x45, &[0x96, 0x00]).await?;
                    backlight_setup = true;
                    Timer::after_millis(100).await;
                }
                let brightness = if should_light { 0xff } else { 0x00 };
                i2c.write_async(0x45, &[0x96, brightness]).await
            }
            .await;
            match result {
                Ok(()) => {
                    if backlight_on.is_none() {
                        idle_deadline = Instant::now() + BACKLIGHT_IDLE_TIMEOUT;
                    }
                    backlight_on = Some(should_light);
                    if should_light {
                        log::info!("Backlight enabled");
                    } else {
                        log::info!("Backlight disabled after touch inactivity");
                    }
                }
                Err(error) => {
                    log::info!("Backlight update failed: {error:?}");
                    backlight_retry_at = Instant::now() + DEVICE_RETRY_DELAY;
                }
            }
        }

        Timer::after_millis(if touch.is_some() { 8 } else { 100 }).await;
    }
}
