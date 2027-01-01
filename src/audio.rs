use embassy_time::{Duration, Timer, with_timeout};
use es8311::{ClockConfig, Error, Es8311, Resolution};
use esp_hal::{
    Async, Blocking,
    delay::Delay,
    gpio::Output,
    i2c::master::{Error as I2cError, I2c},
    i2s::master::{Channels, DataFormat, I2sRx, I2sTx, TdmConfig},
    time::Rate,
};

/// ES8311 register 0x16 ADC scale: +6 dB per step.
const MIC_ADC_SCALE: u8 = 6;
const CODEC_ADDRESS: u8 = 0x18;
/// ES8311 register 0x44: bits 6:4 = 5 send the ADC in the left slot and the
/// DAC's right input in the right one; bit 3 filters noise on the I2C pins.
const ADC_LEFT_DAC_RIGHT: u8 = 0x58;
use crate::sendspin::SAMPLE_RATE;
const MCLK_HZ: u32 = SAMPLE_RATE * 256;

pub fn i2s_config() -> TdmConfig {
    TdmConfig::new_tdm_philips()
        .with_sample_rate(Rate::from_hz(SAMPLE_RATE))
        .with_data_format(DataFormat::Data16Channel16)
        .with_channels(Channels::STEREO)
        .with_signal_loopback(true)
}

pub struct Audio {
    tx: I2sTx<'static, Async>,
    rx: I2sRx<'static, Async>,
    amplifier: Output<'static>,
}

impl Audio {
    pub fn new(
        bus: &mut I2c<'_, Blocking>,
        tx: I2sTx<'static, Async>,
        rx: I2sRx<'static, Async>,
        mut amplifier: Output<'static>,
    ) -> Result<Self, Error<I2cError>> {
        amplifier.set_low();
        // Waveshare starts I2S before codec initialization. Keep zero samples
        // and clocks present through reset and analogue output power-up.
        let mut startup = esp_hal::dma_tx_buffer!(32768).expect("codec startup DMA buffer");
        startup.as_mut_slice().fill(0);
        let clocks = match tx.write(startup) {
            Ok(transfer) => transfer,
            Err((error, _, _)) => panic!("codec startup clocks failed: {error:?}"),
        };
        let configured = Self::configure_codec(bus);
        let (tx, _) = clocks.stop();
        configured?;
        Ok(Self { tx, rx, amplifier })
    }

    fn configure_codec(bus: &mut I2c<'_, Blocking>) -> Result<(), Error<I2cError>> {
        let codec = Es8311::new(CODEC_ADDRESS);
        codec.init(
            bus,
            &ClockConfig {
                mclk_inverted: false,
                sclk_inverted: false,
                mclk_from_mclk_pin: true,
                mclk_frequency: MCLK_HZ,
                sample_frequency: SAMPLE_RATE,
            },
            Resolution::Bits16,
            Resolution::Bits16,
            &mut Delay::new(),
        )?;
        codec.microphone_config(bus, false)?;
        // ADC digital scale, 0..=7 in 6 dB steps (the crate's shifted gain
        // writes ADC mute bits). The analog PGA is already at its 30 dB
        // maximum. 6 = +36 dB puts close speech near -26 dBFS RMS; +42 dB
        // would leave too little headroom for speaker echo during calls,
        // which the bridge's echo canceller cannot remove once clipped.
        bus.write(CODEC_ADDRESS, &[0x16, MIC_ADC_SCALE])
            .map_err(Error::I2c)?;
        // The speaker reference for the bridge's echo canceller, sampled with
        // the microphone. Both output slots carry the same mono mix, so the
        // right one is what the speaker plays.
        bus.write(CODEC_ADDRESS, &[0x44, ADC_LEFT_DAC_RIGHT])
            .map_err(Error::I2c)?;
        // ES8311 DAC volume is -95.5 + register * 0.5 dB. Keep unity
        // gain here; Sendspin applies volume and mute to PCM samples.
        bus.write(CODEC_ADDRESS, &[0x32, 0xbf])
            .map_err(Error::I2c)?;
        codec.mute(bus, false)?;

        let mut id = [0];
        bus.write_read(CODEC_ADDRESS, &[0xfd], &mut id)
            .map_err(Error::I2c)?;
        log::info!(
            "Audio: ES8311 ID {:02x}, {SAMPLE_RATE} Hz, 16-bit I2S",
            id[0],
        );
        // Allow the headphone output bias to settle while I2S clocks run.
        Delay::new().delay_millis(10);
        Ok(())
    }

    /// Exercise both DMA directions while the speaker is muted. Report only
    /// sample levels, then discard the short microphone buffer.
    pub async fn check_dma(self) -> Self {
        let Self { tx, rx, amplifier } = self;
        let mut tx_buffer = esp_hal::dma_tx_buffer!(8192).expect("fixed TX DMA buffer");
        tx_buffer.as_mut_slice().fill(0);
        let rx_buffer = esp_hal::dma_rx_buffer!(4096).expect("fixed RX DMA buffer");

        Timer::after_millis(150).await;
        let mut input = match rx.read(rx_buffer) {
            Ok(transfer) => transfer,
            Err((error, rx, _)) => {
                log::info!("Audio RX could not start: {error:?}");
                return Self { tx, rx, amplifier };
            }
        };
        let mut output = match tx.write(tx_buffer) {
            Ok(transfer) => transfer,
            Err((error, tx, _)) => {
                log::info!("Audio TX could not start: {error:?}");
                let (rx, _) = input.stop();
                return Self { tx, rx, amplifier };
            }
        };

        let timeout = Duration::from_millis(200);
        let rx_result = with_timeout(timeout, input.wait_for_done_async()).await;
        let (rx, input) = input.stop();
        let tx_result = with_timeout(timeout, output.wait_for_done_async()).await;
        let (tx, _) = output.stop();

        match rx_result {
            Ok(Ok(())) => {
                let count = input.number_of_received_bytes();
                let mut peak = [0; 2];
                for pcm in input.received_data().flat_map(|data| data.chunks_exact(4)) {
                    for (channel, sample) in peak.iter_mut().zip(pcm.chunks_exact(2)) {
                        *channel = (*channel)
                            .max(i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs());
                    }
                }
                log::info!(
                    "Audio RX: {count} PCM bytes, peak L/R {}/{}",
                    peak[0],
                    peak[1]
                );
            }
            error => log::info!("Audio RX DMA check failed: {error:?}"),
        }
        match tx_result {
            Ok(Ok(())) => log::info!("Audio TX: silent DMA transfer completed"),
            error => log::info!("Audio TX DMA check failed: {error:?}"),
        }
        Self { tx, rx, amplifier }
    }
}

impl Audio {
    /// TX for playback, RX for the microphone, and the amplifier enable.
    /// RX is clocked by TX (signal loopback), so it only captures while TX runs.
    pub fn into_parts(
        self,
    ) -> (
        I2sTx<'static, Blocking>,
        I2sRx<'static, Blocking>,
        Output<'static>,
    ) {
        (
            self.tx.into_blocking(),
            self.rx.into_blocking(),
            self.amplifier,
        )
    }
}

/// Keep I²S running without music, for the intercom: the microphone needs
/// TX's clocks, and room audio is mixed into the output.
pub fn intercom_enabled() -> bool {
    option_env!("MIC_STREAM_IP").is_some() || option_env!("SPEAKER_STREAM_SOURCE").is_some()
}

/// Amplifier stays on this long after the last audible output, so short gaps
/// between sentences or tracks do not click it on and off.
const AMPLIFIER_HOLD_US: i64 = 3_000_000;

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};

enum PlaybackEvent {
    Started(esp_hal::system::Cpu),
    StartFailed(esp_hal::i2s::master::Error),
    Stopped {
        queued: usize,
        free_dma: usize,
        max_poll_gap: i64,
    },
    OwnershipStall {
        queued: usize,
    },
    Progress {
        submitted: usize,
        peak: u16,
        queued: usize,
        gain: i32,
        max_poll_gap: i64,
    },
}

static PLAYBACK_EVENTS: Channel<CriticalSectionRawMutex, PlaybackEvent, 8> = Channel::new();

#[embassy_executor::task]
pub async fn log_playback() {
    loop {
        match PLAYBACK_EVENTS.receive().await {
            PlaybackEvent::Started(core) => {
                log::info!("Sendspin playback started on {core:?}")
            }
            PlaybackEvent::StartFailed(error) => {
                log::info!("Sendspin DMA start failed: {error:?}");
            }
            PlaybackEvent::Stopped {
                queued,
                free_dma,
                max_poll_gap,
            } => {
                log::info!(
                    "Sendspin DMA stopped while streaming: queued={queued} bytes, free_dma={free_dma} bytes, max_poll_gap={max_poll_gap} us"
                );
            }
            PlaybackEvent::OwnershipStall { queued } => {
                log::info!("Sendspin DMA ownership stalled: queued={queued} bytes");
            }
            PlaybackEvent::Progress {
                submitted,
                peak,
                queued,
                gain,
                max_poll_gap,
            } => {
                log::info!(
                    "Sendspin I2S: submitted={submitted} bytes, peak16={peak}, queued={queued} bytes, gain_q15={gain}, max_poll_gap={max_poll_gap} us"
                );
            }
        }
    }
}

#[embassy_executor::task]
pub async fn playback(
    mut tx: I2sTx<'static, Blocking>,
    mut amplifier: Output<'static>,
    always_on: bool,
) {
    use crate::sendspin::pcm;
    use embassy_time::Instant;

    // Preserve the P4's 80 ms DMA headroom across executor scheduling gaps.
    // A 10 ms descriptor stays below GDMA's 4092-byte payload limit.
    const CHUNK_US: i64 = 10_000;
    const CHUNK: usize = SAMPLE_RATE as usize / 100 * pcm::FRAME_BYTES;
    const SIZE: usize = CHUNK * 8;
    let mut buffer = esp_hal::dma_tx_stream_buffer!(SIZE, CHUNK);
    let heartbeat = &crate::watchdog::AUDIO;
    let mut alarm_tone = crate::alarm::Tone::new();
    loop {
        heartbeat.beat();
        let status = pcm::status();
        let now = Instant::now().as_micros() as i64;
        let music_due = |status: &pcm::Status, now: i64| {
            status.first_time.is_some_and(|first| first <= now + 2_000)
        };
        if !always_on && !music_due(&status, now) && !crate::alarm::active() {
            Timer::after_millis(1).await;
            continue;
        }

        let (descriptors, data) = buffer.split();
        buffer = esp_hal::dma::DmaTxStreamBuf::new(descriptors, data).unwrap();
        pcm::realign();
        let mut next_play_at = Instant::now().as_micros() as i64;
        buffer.push_with(|target| {
            for chunk in target.as_chunks_mut::<CHUNK>().0 {
                pcm::render(chunk, next_play_at);
                crate::speaker::mix(chunk);
                alarm_tone.mix(chunk, crate::alarm::active());
                next_play_at += CHUNK_US;
            }
            target.len()
        });
        let mut transfer = match tx.write(buffer) {
            Ok(transfer) => transfer,
            Err((error, next_tx, next_buffer)) => {
                let _ = PLAYBACK_EVENTS.try_send(PlaybackEvent::StartFailed(error));
                tx = next_tx;
                buffer = next_buffer;
                Timer::after_millis(10).await;
                continue;
            }
        };
        // Without the intercom, I²S only runs for music. With it, I²S runs
        // continuously and the amplifier follows audible output.
        let mut audible_at = Instant::now().as_micros() as i64;
        if !always_on {
            amplifier.set_high();
        }
        let _ = PLAYBACK_EVENTS.try_send(PlaybackEvent::Started(esp_hal::system::Cpu::current()));
        let mut last_poll = Instant::now().as_micros() as i64;
        let mut max_poll_gap = 0;
        let mut last_progress = last_poll;
        let mut report_at = last_poll + 5_000_000;
        let mut submitted = 0;
        let mut output_peak = 0;
        let mut measure_peak = true;
        loop {
            heartbeat.beat();
            let current = pcm::status();
            if current.generation != status.generation {
                break;
            }
            let now = Instant::now().as_micros() as i64;
            max_poll_gap = max_poll_gap.max(now - last_poll);
            if always_on {
                // The queue head is the next sample to render, which runs
                // ahead of `now` by the DMA depth (~80 ms) while playing.
                let music_audible = current
                    .first_time
                    .is_some_and(|first| first <= now + 1_000_000);
                if music_audible || crate::speaker::is_playing() || crate::alarm::active() {
                    audible_at = now;
                    amplifier.set_high();
                } else if now - audible_at > AMPLIFIER_HOLD_US {
                    amplifier.set_low();
                }
            }
            if transfer.is_done() {
                let _ = PLAYBACK_EVENTS.try_send(PlaybackEvent::Stopped {
                    queued: current.len,
                    free_dma: transfer.available_bytes(),
                    max_poll_gap,
                });
                break;
            }

            let available = transfer.available_bytes();
            if available > 0 {
                last_progress = now;
            }
            if now >= report_at {
                // Idle intercom output is silence; do not log it every 5 s.
                if current.first_time.is_some() || crate::speaker::is_playing() {
                    let _ = PLAYBACK_EVENTS.try_send(PlaybackEvent::Progress {
                        submitted,
                        peak: output_peak,
                        queued: current.len,
                        gain: current.gain,
                        max_poll_gap,
                    });
                }
                report_at = now + 5_000_000;
                submitted = 0;
                output_peak = 0;
                measure_peak = true;
                max_poll_gap = 0;
            }
            if now - last_progress > 100_000 {
                let _ = PLAYBACK_EVENTS.try_send(PlaybackEvent::OwnershipStall {
                    queued: current.len,
                });
                break;
            } else if available == SIZE {
                // DMA reached the end of the chain before it could be extended.
                let _ = PLAYBACK_EVENTS.try_send(PlaybackEvent::Stopped {
                    queued: current.len,
                    free_dma: available,
                    max_poll_gap,
                });
                break;
            } else if available != 0 {
                // Ownership returns when a descriptor has been read by DMA.
                // Keep the predicted boundary inside the poll interval where
                // it was observed, so the schedule follows the I2S clock.
                let queued_us = ((SIZE - available) / CHUNK) as i64 * CHUNK_US;
                next_play_at = next_play_at.clamp(last_poll + queued_us, now + queued_us);
                let mut remaining = available;
                while remaining != 0 {
                    let filled = transfer.push_with(|target| {
                        let count = target.len().min(remaining);
                        for chunk in target[..count].as_chunks_mut::<CHUNK>().0 {
                            pcm::render(chunk, next_play_at);
                            crate::speaker::mix(chunk);
                            alarm_tone.mix(chunk, crate::alarm::active());
                            next_play_at += CHUNK_US;
                            // Sample one descriptor per report after volume and mute.
                            if measure_peak {
                                output_peak = chunk
                                    .as_chunks::<2>()
                                    .0
                                    .iter()
                                    .map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
                                    .max()
                                    .unwrap_or(0);
                                measure_peak = false;
                            }
                        }
                        count
                    });
                    if filled == 0 {
                        break;
                    }
                    // The HAL exposes one contiguous slice at a time.
                    remaining -= filled;
                    submitted += filled;
                }
            }
            last_poll = now;
            Timer::after_millis(1).await;
        }
        if !always_on {
            amplifier.set_low();
        }
        (tx, buffer) = transfer.stop();
    }
}
