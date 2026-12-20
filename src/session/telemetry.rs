//! Run observations do not participate in transcript-prefix or context materialization.
use super::*;

#[derive(Default)]
pub(super) struct Observations {
    sampled: StoreMetrics,
    pub reservation: String,
}

impl SessionStore {
    pub(crate) fn io(&self) -> crate::telemetry::JournalIo {
        self.inner.lock().expect("session log").io()
    }
    pub(crate) fn take_profile_metrics(&self) -> StoreMetrics {
        let io = self.io();
        let current = StoreMetrics {
            input_bytes: io.read_bytes(),
            output_bytes: io.total_written_bytes,
        };
        let mut obs = self.observations.lock().expect("store observations mutex");
        let old = std::mem::replace(&mut obs.sampled, current);
        StoreMetrics {
            input_bytes: current.input_bytes.saturating_sub(old.input_bytes),
            output_bytes: current.output_bytes.saturating_sub(old.output_bytes),
        }
    }
    pub(super) fn begin_reservation_observation(&self) {
        let mut observations = self.observations.lock().expect("store observations mutex");
        if !observations.reservation.is_empty() {
            *observations = Observations::default();
        }
    }

    pub(crate) fn observe_store(&self, telemetry: &mut crate::telemetry::Telemetry) {
        let io = self.io();
        let observations = self.observations.lock().expect("store observations mutex");
        telemetry.store_operations = vec![io.operation()];
        telemetry.repaired_tail = io.tail_repairs > 0;
        telemetry.reservation = observations.reservation.clone();
    }

    pub(super) fn reservation_observed(&self, result: &Result<ReservedRequest, StoreError>) {
        let mut observations = self.observations.lock().expect("store observations mutex");
        observations.reservation = match result {
            Ok(r) if r.replay => "replay",
            Ok(r) if r.retry => "retry",
            Ok(_) => "fresh",
            Err(StoreError::Busy) => "busy",
            Err(_) => "failed",
        }
        .into();
    }
}
