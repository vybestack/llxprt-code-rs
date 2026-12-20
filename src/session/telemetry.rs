//! Run observations do not participate in transcript-prefix or context materialization.
use super::*;

#[derive(Default)]
pub(super) struct Observations {
    pub operations: Vec<crate::telemetry::StoreOperation>,
    pub dropped: u64,
    pub repaired_tail: bool,
    pub reservation: String,
}

impl SessionStore {
    pub(super) fn begin_reservation_observation(&self) {
        let mut observations = self.observations.lock().expect("store observations mutex");
        if !observations.reservation.is_empty() {
            *observations = Observations::default();
        }
    }

    pub(crate) fn observe_store(&self, telemetry: &mut crate::telemetry::Telemetry) {
        let observations = self.observations.lock().expect("store observations mutex");
        telemetry.store_operations = observations.operations.clone();
        telemetry.dropped_records = telemetry
            .dropped_records
            .saturating_add(observations.dropped);
        telemetry.repaired_tail = observations.repaired_tail;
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
