//! Non-secret metadata attached only to an admitted Codex reply.
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ServingBucket {
    pub name: String,
    pub failed: BucketFailures,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Missing,
    Expired,
    Quota,
    Auth,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct BucketFailures(pub Vec<(String, Reason)>);

impl fmt::Display for BucketFailures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (name, reason)) in self.0.iter().enumerate() {
            if i != 0 {
                f.write_str(", ")?;
            }
            let label = match reason {
                Reason::Missing => "missing",
                Reason::Expired => "expired",
                Reason::Quota => "quota",
                Reason::Auth => "auth",
            };
            write!(f, "{name}: {label}")?;
        }
        Ok(())
    }
}
