use crate::session::buckets::{BucketFailures, ServingBucket};
use crate::transport::{TransportFailure, TransportKind};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Auth,
    Quota,
    Throttle,
}

impl Rejection {
    pub(crate) fn classify(failure: &TransportFailure) -> Option<Self> {
        match (failure.origin, failure.status) {
            ("status", Some(401 | 403)) => Some(Self::Auth),
            ("status", Some(429)) if failure.kind == TransportKind::RateLimit => {
                Some(Self::Throttle)
            }
            ("status", Some(402 | 429)) | ("sse-quota-before-output", None) => Some(Self::Quota),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum SelectionError {
    Exhausted(BucketFailures),
    Source(String),
}

pub enum Reissue {
    Backoff,
    Immediate,
}

/// Selection is synchronous, outside the provider future and its runtime.
/// The host owns every send, including same-bucket retries.
pub trait BucketControl {
    fn begin(&self, preferred: Option<&str>) -> Result<(), SelectionError>;
    fn reject(&self, rejection: Rejection) -> Result<Reissue, SelectionError>;
    fn serving(&self) -> ServingBucket;
}
