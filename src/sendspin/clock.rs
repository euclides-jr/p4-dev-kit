pub(super) use super::timebase::{ClockFilter, Measurement, Probe};
use serde::Deserialize;
#[derive(Deserialize)]
pub(super) struct TimeReply {
    pub client_transmitted: i64,
    pub server_received: i64,
    pub server_transmitted: i64,
}
impl TimeReply {
    pub fn measure(&self, probe: Probe, received: i64) -> Option<Measurement> {
        probe.measure(
            self.client_transmitted,
            self.server_received,
            self.server_transmitted,
            received,
        )
    }
}
