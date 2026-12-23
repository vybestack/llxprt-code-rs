use super::credentials::{Clock, CodexCredential, CredentialError, CredentialSource};
use crate::adapter::buckets::{BucketControl, Reissue, Rejection, SelectionError};
use crate::session::buckets::{BucketFailures, Reason, ServingBucket};
use std::{cell::RefCell, sync::Arc};

pub(super) struct Buckets {
    source: Arc<dyn CredentialSource>,
    clock: Arc<dyn Clock>,
    names: Vec<String>,
    request: RefCell<Request>,
}

#[derive(Default)]
struct Request {
    remaining: Vec<String>,
    failed: BucketFailures,
    active: Option<Binding>,
}

struct Binding {
    name: String,
    credential: CodexCredential,
    retried_auth: bool,
    throttled: bool,
}

impl Buckets {
    pub(super) fn new(
        source: Arc<dyn CredentialSource>,
        clock: Arc<dyn Clock>,
        names: Vec<String>,
    ) -> Self {
        Self {
            source,
            clock,
            names,
            request: RefCell::default(),
        }
    }

    pub(super) fn credential(&self) -> Option<CodexCredential> {
        self.request
            .borrow()
            .active
            .as_ref()
            .map(|b| b.credential.clone())
    }

    fn advance(&self, request: &mut Request) -> Result<(), SelectionError> {
        while let Some(name) = request.remaining.pop() {
            match self.source.load(&name, self.clock.as_ref()) {
                Ok(credential) => {
                    request.active = Some(Binding {
                        name,
                        credential,
                        retried_auth: false,
                        throttled: false,
                    });
                    return Ok(());
                }
                Err(CredentialError::Expired) => request.failed.0.push((name, Reason::Expired)),
                // With a single bucket the refresh failure itself is the useful error.
                Err(CredentialError::RefreshFailed(_)) if self.names.len() > 1 => {
                    request.failed.0.push((name, Reason::Expired))
                }
                Err(CredentialError::Unavailable) => request.failed.0.push((name, Reason::Missing)),
                Err(error) => return Err(SelectionError::Source(error.to_string())),
            }
        }
        Err(SelectionError::Exhausted(std::mem::take(
            &mut request.failed,
        )))
    }
}

impl BucketControl for Buckets {
    fn begin(&self, preferred: Option<&str>) -> Result<(), SelectionError> {
        let mut remaining = self.names.clone();
        // Prefer the last success, then visit the other names in profile order.
        remaining.reverse();
        if let Some(i) = remaining.iter().position(|s| Some(s.as_str()) == preferred) {
            let first = remaining.remove(i);
            remaining.push(first);
        }
        let mut request = self.request.borrow_mut();
        *request = Request {
            remaining,
            ..Request::default()
        };
        self.advance(&mut request)
    }

    fn reject(&self, rejection: Rejection) -> Result<Reissue, SelectionError> {
        let mut request = self.request.borrow_mut();
        let active = request.active.as_mut().expect("rejected a bound attempt");
        if rejection == Rejection::Throttle && !active.throttled {
            active.throttled = true;
            return Ok(Reissue::Backoff);
        }
        if rejection == Rejection::Auth && !active.retried_auth {
            if let Ok(updated) =
                self.source
                    .recover_rejected(&active.name, &active.credential, self.clock.as_ref())
            {
                active.credential = updated;
                active.retried_auth = true;
                return Ok(Reissue::Immediate);
            }
        }
        let reason = match rejection {
            Rejection::Auth => Reason::Auth,
            Rejection::Quota | Rejection::Throttle => Reason::Quota,
        };
        let name = request.active.take().expect("bound attempt").name;
        request.failed.0.push((name, reason));
        self.advance(&mut request)?;
        Ok(Reissue::Immediate)
    }

    fn serving(&self) -> ServingBucket {
        let request = self.request.borrow();
        ServingBucket {
            name: request
                .active
                .as_ref()
                .expect("admitted a bound attempt")
                .name
                .clone(),
            failed: request.failed.clone(),
        }
    }
}
