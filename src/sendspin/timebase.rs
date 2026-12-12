#[derive(Clone, Copy, Debug)]
pub struct Measurement {
    pub offset: i64,
    pub uncertainty: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct Transform {
    pub offset: f64,
    pub drift: f64,
    pub last_update: i64,
}
impl Transform {
    pub fn client_time(self, server_time: i64) -> Option<i64> {
        let relative = server_time.checked_sub(self.last_update)? as f64 - self.offset;
        let local = self.last_update as f64 + relative / (1.0 + self.drift);
        if !local.is_finite()
            || 1.0 + self.drift <= 0.0
            || local < i64::MIN as f64
            || local >= i64::MAX as f64
        {
            return None;
        }
        Some((local + 0.5_f64.copysign(local)) as i64)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Probe {
    pub echo: i64,
    pub written_at: i64,
}
impl Probe {
    pub fn measure(
        self,
        echo: i64,
        server_received: i64,
        server_transmitted: i64,
        received_at: i64,
    ) -> Option<Measurement> {
        if echo != self.echo || received_at <= self.written_at {
            return None;
        }
        let remote = server_transmitted.checked_sub(server_received)?;
        let trip = received_at
            .checked_sub(self.written_at)?
            .checked_sub(remote)?;
        if remote < 0 || !(2..=100_000).contains(&trip) {
            return None;
        }
        let server_mid = server_received.checked_add(remote / 2)?;
        let client_mid = self
            .written_at
            .checked_add((received_at - self.written_at) / 2)?;
        Some(Measurement {
            offset: server_mid.checked_sub(client_mid)?,
            uncertainty: trip / 2,
        })
    }
}

/// Two-state offset and drift filter from the Sendspin synchronization spec.
/// Covariances are in microseconds squared, microseconds, and drift squared.
#[derive(Default)]
pub struct ClockFilter {
    offset: f64,
    drift: f64,
    offset_variance: f64,
    covariance: f64,
    drift_variance: f64,
    last_update: i64,
    pub samples: u32,
}

impl ClockFilter {
    pub fn update(&mut self, sample: Measurement, received: i64) {
        let elapsed = (received - self.last_update) as f64;
        if elapsed <= 0.0 {
            return;
        }
        self.last_update = received;

        let measured = sample.offset as f64;
        let sigma = sample.uncertainty as f64 / 2.0;
        let variance = sigma * sigma;
        match self.samples {
            0 => {
                self.offset = measured;
                self.offset_variance = variance;
            }
            1 => {
                self.drift = (measured - self.offset) / elapsed;
                self.drift_variance = (self.offset_variance + variance) / (elapsed * elapsed);
                self.offset = measured;
                self.offset_variance = variance;
            }
            _ => {
                let prediction = self.offset + elapsed * self.drift;
                let residual = measured - prediction;
                let forget =
                    if self.samples >= 100 && residual.abs() > 3.0 * sample.uncertainty as f64 {
                        4.0
                    } else {
                        1.0
                    };
                let offset_variance = forget
                    * (self.offset_variance
                        + elapsed * (2.0 * self.covariance + elapsed * self.drift_variance));
                let covariance = forget * (self.covariance + elapsed * self.drift_variance);
                let drift_variance = forget * (self.drift_variance + elapsed * 1e-22);
                let innovation_variance = offset_variance + variance;
                let offset_gain = offset_variance / innovation_variance;
                let drift_gain = covariance / innovation_variance;
                self.offset = prediction + offset_gain * residual;
                self.drift += drift_gain * residual;
                self.offset_variance = offset_variance * (1.0 - offset_gain);
                self.covariance = covariance * (1.0 - offset_gain);
                self.drift_variance = (drift_variance - drift_gain * covariance).max(0.0);
            }
        }
        self.samples = self.samples.saturating_add(1);
    }

    pub fn transform(&self) -> Option<Transform> {
        if self.samples == 0 {
            return None;
        }
        let drift = if self.samples >= 10 && self.drift * self.drift > 4.0 * self.drift_variance {
            self.drift
        } else {
            0.0
        };
        Some(Transform {
            offset: self.offset,
            drift,
            last_update: self.last_update,
        })
    }
    pub fn client_time(&self, server_time: i64) -> Option<i64> {
        self.transform()?.client_time(server_time)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn probe_uses_wire_time_not_embedded_identifier() {
        let p = Probe {
            echo: 10,
            written_at: 1000,
        };
        let m = p.measure(10, 6100, 6200, 1300).unwrap();
        assert_eq!(m.offset, 5000);
        assert_eq!(m.uncertainty, 100);
    }
    #[test]
    fn stale_echo_is_rejected() {
        assert!(
            Probe {
                echo: 2,
                written_at: 1000
            }
            .measure(1, 2000, 2100, 1300)
            .is_none()
        );
    }
    #[test]
    fn timeout_and_reversed_remote_time_are_rejected() {
        let p = Probe {
            echo: 1,
            written_at: 1000,
        };
        assert!(p.measure(1, 2000, 1900, 1300).is_none());
        assert!(p.measure(1, 2000, 2001, 200000).is_none());
    }
    #[test]
    fn transform_update_can_retime_the_same_server_timestamp() {
        let old = Transform {
            offset: 5000.0,
            drift: 0.0,
            last_update: 1000,
        };
        let new = Transform {
            offset: 6000.0,
            ..old
        };
        assert_eq!(old.client_time(15000), Some(10000));
        assert_eq!(new.client_time(15000), Some(9000));
    }
    #[test]
    fn clock_remains_finite_after_stall() {
        let mut clock = ClockFilter::default();
        for i in 1..=120 {
            clock.update(
                Measurement {
                    offset: 5000 + i,
                    uncertainty: 100,
                },
                i * 8_000_000,
            );
        }
        let before = clock.client_time(970_005_120).unwrap();
        clock.update(
            Measurement {
                offset: 5121,
                uncertainty: 100,
            },
            976_000_000,
        );
        let after = clock.client_time(970_005_120).unwrap();
        assert!(before.abs_diff(after) < 1000);
    }
    #[test]
    fn invalid_transform_does_not_supply_a_deadline() {
        assert!(
            Transform {
                offset: f64::NAN,
                drift: 0.0,
                last_update: 0
            }
            .client_time(10)
            .is_none()
        );
    }
}
