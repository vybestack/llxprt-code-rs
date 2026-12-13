//! Learned margin over the pre-send input estimate, separate from host byte admission.
//!
//! An estimate is made before any provider body exists. After a completed reply its
//! provider-reported input count is paired with that estimate; the largest positive
//! residual under the same render contract becomes the margin for the next estimate.
//! A contract identifies the provider route, model, settings, tools, input accounting
//! and estimator version, so residuals from another contract (or from the retired
//! wire-byte estimator) are never mixed in.

/// A completed call: what was estimated before the send and what the provider counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub contract_hash: String,
    pub estimated_input: u64,
    pub observed_input: u64,
}

/// The largest positive residual of the matching observations. `None` until one exists,
/// so a contract with no history is not given an invented margin. A smaller residual
/// never lowers it.
pub fn margin(contract_hash: &str, observations: &[Observation]) -> Option<u64> {
    observations
        .iter()
        .filter(|o| o.contract_hash == contract_hash)
        .map(|o| o.observed_input.saturating_sub(o.estimated_input))
        .max()
}

/// The estimate with its learned margin applied. `bounded_input` is `None` only when the
/// margin pushes the estimate past `u64::MAX`, which is unusable rather than wrapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bound {
    pub estimated_input: u64,
    pub margin: Option<u64>,
    pub bounded_input: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CalibrationError {
    #[error("held-out request exceeds calibrated margin")]
    Underbound,
    #[error("request calibration capability is unavailable")]
    Unavailable,
}

impl Bound {
    pub fn new(estimated_input: u64, margin: Option<u64>) -> Self {
        Self {
            estimated_input,
            margin,
            bounded_input: estimated_input.checked_add(margin.unwrap_or(0)),
        }
    }

    /// Observed input above the calibrated bound. Without a learned margin there is no
    /// calibrated bound to miss.
    pub fn miss_tokens(&self, observed: u64) -> Option<u64> {
        self.margin?;
        observed
            .checked_sub(self.bounded_input?)
            .filter(|&tokens| tokens > 0)
    }

    /// Whether the bound plus the output and terminal reserves is over `limit`.
    pub fn exceeds(&self, limit: u64, output_reserve: u64, terminal_reserve: u64) -> bool {
        self.bounded_input
            .and_then(|input| input.checked_add(output_reserve))
            .and_then(|total| total.checked_add(terminal_reserve))
            .is_none_or(|total| total > limit)
    }
}

pub fn check_held_out(bound: &Bound, observed: Option<u64>) -> Result<(), CalibrationError> {
    let (Some(_), Some(observed)) = (bound.bounded_input, observed) else {
        return Err(CalibrationError::Unavailable);
    };
    if bound.miss_tokens(observed).is_some() {
        Err(CalibrationError::Underbound)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
