//! Idle-only, authenticated LAN uploads; see `esp_firmware_common::ota`.
use crate::{sendspin::pcm, speaker};
use embassy_executor::Spawner;
use embassy_net::Stack;
use esp_firmware_common::{ota, ota_request::Target};
use esp_hal::{Blocking, flash::Flash};

/// The `esp_app_desc!` project name and the application slot size in `partitions.csv`.
const TARGET: Target = Target::esp32p4(env!("CARGO_PKG_NAME").as_bytes(), 0x54_0000);

pub fn start(spawner: Spawner, stack: Stack<'static>, flash: Flash<'static, Blocking>) {
    let config = ota::Config {
        token: option_env!("OTA_TOKEN"),
        target: TARGET,
        busy: || {
            pcm::enabled() && pcm::status().len != 0
                || speaker::diagnostics().is_some_and(|speaker| speaker.level != 0)
        },
    };
    // The display runs from flash on core 1, so it has to stand still for each
    // write. The flash driver parks that core by default.
    ota::start(spawner, stack, flash, config);
}
