//! Only a frozen environment token crosses into the worker. No prompt or
//! session metadata is sent to the allocator.
use super::*;
use llxprt_env_primitives::{
    capacity,
    writer::{self, Reservation},
};
use std::path::Path;

#[derive(Serialize, Deserialize)]
pub(super) struct RequestClass {
    name: String,
    pub(super) pin: Option<writer::Pin>,
}
impl RequestClass {
    pub fn freeze(home: &Path, tree: &Path, tools: &str) -> Option<Self> {
        if tools == "none" {
            return None;
        }
        let name = tools.strip_prefix("writer:").unwrap_or_default();
        let pin = (!name.is_empty())
            .then(|| writer::pin(&pool(home), tree, name).ok())
            .flatten();
        Some(Self {
            name: name.into(),
            pin,
        })
    }
    fn token(&self, job: &Job) -> Option<Reservation> {
        Some(Reservation {
            allocation: capacity::allocate(&job.id, job.epoch, &[], &[], None).ok()?,
            name: self.name.clone(),
            pin: self.pin.clone()?,
        })
    }
    pub fn recover(&self, cat: &Catalog, job: &Job, snapshot: &mut Value) {
        if let Some(token) = self.token(job) {
            // A claim snapshot proves no dispatch intent was committed. After
            // that boundary only a confirmed cleanup can authorize release.
            snapshot["cleanup"] =
                if snapshot["kind"] == "claim" && token.release(&pool(&cat.home)).is_ok() {
                    json!("released")
                } else if token.quarantine(&pool(&cat.home)).is_ok() {
                    json!("quarantined")
                } else {
                    json!("unconfirmed")
                };
        }
    }
}
fn pool(home: &Path) -> PathBuf {
    home.join(".config/llxprt-env")
}
impl Job {
    pub fn reserve(&mut self, cat: &Catalog) -> std::result::Result<(), &'static str> {
        if let Some(r) = &self.spec.resource {
            if r.name.is_empty() {
                capacity::allocate(&self.id, self.epoch, &[], &[], Some(("cuda", 12288)))?;
                return Err("gpu_unsupported");
            }
            let pin = r.pin.clone().ok_or("containment_required")?;
            self.reservation = Some(Reservation::reserve(
                &pool(&cat.home),
                &r.name,
                pin,
                &self.id,
                self.epoch,
            )?);
        }
        Ok(())
    }
    pub fn settle(&self, cat: &Catalog, state: &str, body: &mut Value) {
        if let Some(token) = &self.reservation {
            body["allocation"] = json!(token.allocation);
            let verified = state != "interrupted" && body["cleanup"] != "unconfirmed";
            body["cleanup"] = if verified && token.release(&pool(&cat.home)).is_ok() {
                json!("released")
            } else if token.quarantine(&pool(&cat.home)).is_ok() {
                json!("quarantined")
            } else {
                json!("unconfirmed")
            };
        }
    }
}
