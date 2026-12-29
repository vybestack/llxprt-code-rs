//! Request history owned for one send and shared with a body producer without cloning.
//!
//! A streamed request body is written by a worker that outlives the future that started
//! it: dropping a future cannot block, so the worker keeps its own lease on the history
//! until it exits. The host takes the history back with [`SharedHistory::into_vec`], which
//! waits for every lease, so the vector is never reused while a producer can still read it.
use serdes_ai_core::ModelRequest;
use std::any::Any;
use std::ops::Deref;
use std::sync::{Arc, Condvar, Mutex};

#[derive(Default)]
struct Gate {
    leases: Mutex<usize>,
    released: Condvar,
}

/// The one owner of a request history for the duration of a send.
pub struct SharedHistory {
    requests: Arc<Vec<ModelRequest>>,
    gate: Arc<Gate>,
}

/// A producer's read access to a [`SharedHistory`]. Dropping it releases the history.
pub struct HistoryLease {
    requests: Option<Arc<Vec<ModelRequest>>>,
    gate: Arc<Gate>,
}

impl SharedHistory {
    /// Take ownership of `requests`; the vector is not copied.
    #[must_use]
    pub fn new(requests: Vec<ModelRequest>) -> Self {
        Self {
            requests: Arc::new(requests),
            gate: Arc::new(Gate::default()),
        }
    }

    /// Deep-copy borrowed history. For callers that cannot give up ownership; every send
    /// that can move its history should use [`SharedHistory::new`].
    #[must_use]
    pub fn copied_from(requests: &[ModelRequest]) -> Self {
        Self::new(requests.to_vec())
    }

    /// Read access that a producer can own across threads and futures.
    #[must_use]
    pub fn lease(&self) -> HistoryLease {
        *self.gate.leases.lock().expect("history gate mutex") += 1;
        HistoryLease {
            requests: Some(Arc::clone(&self.requests)),
            gate: Arc::clone(&self.gate),
        }
    }

    /// Wait for every producer to release its lease, then give the history back.
    ///
    /// Blocks the calling thread. Call it from synchronous host code after the request
    /// future has been dropped, never from a task that a producer depends on.
    #[must_use]
    pub fn into_vec(self) -> Vec<ModelRequest> {
        let mut leases = self.gate.leases.lock().expect("history gate mutex");
        while *leases > 0 {
            leases = self.gate.released.wait(leases).expect("history gate mutex");
        }
        drop(leases);
        match Arc::try_unwrap(self.requests) {
            Ok(requests) => requests,
            Err(_) => unreachable!("history is only shared through leases"),
        }
    }
}

/// Why a record source could not produce the next request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceError(pub String);

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SourceError {}

/// One forward pass over the requests of a send, lending one request at a time.
///
/// A source reads history from storage as it is asked, so a body can be written without
/// the whole history in memory. After an error it yields nothing more.
pub trait RecordSource: Send {
    /// Move to the next request. `Ok(false)` is a verified end of input.
    fn advance(&mut self) -> Result<bool, SourceError>;

    /// The request the last successful [`advance`](Self::advance) reached.
    ///
    /// # Panics
    /// When no request is current.
    fn current(&self) -> &ModelRequest;
}

/// Opens an independent pass over the same pinned history each time it is asked, so a
/// reissued request regenerates its body from the same view the first attempt used.
pub trait RecordFeed: Send + Sync {
    /// Start a pass at the first request.
    fn open(&self) -> Result<Box<dyn RecordSource>, SourceError>;

    /// Start a pass after the first `at` requests without reading them, when the feed can.
    fn open_at(&self, _at: usize) -> Result<Option<Box<dyn RecordSource>>, SourceError> {
        Ok(None)
    }

    /// Start a pass after the first `skip` requests, reading past them if it has to. A
    /// shorter history gives a source at its end.
    fn open_from(&self, skip: usize) -> Result<Box<dyn RecordSource>, SourceError> {
        if let Some(source) = self.open_at(skip)? {
            return Ok(source);
        }
        let mut source = self.open()?;
        for _ in 0..skip {
            if !source.advance()? {
                break;
            }
        }
        Ok(source)
    }

    /// Where a provider's scan stopped on an earlier send. Feeds share notes only when
    /// each one extends the requests of the one before it.
    fn notes(&self) -> Option<&Notes> {
        None
    }
}

/// What a provider's scan learned from the first requests of a history, and how many it
/// read. Scans keep counts, ids and instructions here, not messages.
#[derive(Default)]
pub struct Notes(Mutex<Option<(usize, Arc<dyn Any + Send + Sync>)>>);

/// Fold every request of `feed` into a `T`, continuing from the feed's notes when an
/// earlier send left some. After a failed scan the next one starts over.
pub fn scan<T, E>(
    feed: &dyn RecordFeed,
    mut push: impl FnMut(&mut T, &ModelRequest) -> Result<(), E>,
) -> Result<Arc<T>, E>
where
    T: Clone + Default + Send + Sync + 'static,
    E: From<SourceError>,
{
    let earlier = feed
        .notes()
        .and_then(|notes| notes.0.lock().expect("notes mutex").take());
    let (mut len, mut state) = earlier
        .and_then(|(len, state)| Some((len, state.downcast::<T>().ok()?)))
        .unwrap_or_default();
    let mut source = feed.open_from(len)?;
    while source.advance()? {
        push(Arc::make_mut(&mut state), source.current())?;
        len += 1;
    }
    if let Some(notes) = feed.notes() {
        let state: Arc<dyn Any + Send + Sync> = state.clone();
        *notes.0.lock().expect("notes mutex") = Some((len, state));
    }
    Ok(state)
}

impl Clone for HistoryLease {
    fn clone(&self) -> Self {
        *self.gate.leases.lock().expect("history gate mutex") += 1;
        Self {
            requests: self.requests.clone(),
            gate: Arc::clone(&self.gate),
        }
    }
}

impl Deref for SharedHistory {
    type Target = [ModelRequest];
    fn deref(&self) -> &[ModelRequest] {
        &self.requests
    }
}

impl Deref for HistoryLease {
    type Target = [ModelRequest];
    fn deref(&self) -> &[ModelRequest] {
        self.requests.as_deref().expect("lease holds the history")
    }
}

impl Drop for HistoryLease {
    fn drop(&mut self) {
        // The shared handle must be gone before the count reaches zero, or `into_vec`
        // could wake while this lease still holds the allocation.
        self.requests = None;
        let mut leases = self.gate.leases.lock().expect("history gate mutex");
        *leases -= 1;
        if *leases == 0 {
            self.gate.released.notify_all();
        }
    }
}

struct ResidentPass {
    history: HistoryLease,
    next: usize,
}

impl RecordSource for ResidentPass {
    fn advance(&mut self) -> Result<bool, SourceError> {
        if self.next == self.history.len() {
            return Ok(false);
        }
        self.next += 1;
        Ok(true)
    }

    fn current(&self) -> &ModelRequest {
        &self.history[self.next - 1]
    }
}

impl RecordFeed for HistoryLease {
    fn open(&self) -> Result<Box<dyn RecordSource>, SourceError> {
        Ok(Box::new(ResidentPass {
            history: self.clone(),
            next: 0,
        }))
    }
}

impl From<SourceError> for crate::ModelError {
    fn from(error: SourceError) -> Self {
        Self::History(error.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> SharedHistory {
        let mut request = ModelRequest::new();
        request.add_user_prompt("hello");
        SharedHistory::new(vec![request])
    }

    #[test]
    fn into_vec_returns_the_same_allocation_without_leases() {
        let history = history();
        let pointer = history.as_ptr();
        let requests = history.into_vec();
        assert_eq!(requests.as_ptr(), pointer);
    }

    #[test]
    fn into_vec_waits_for_a_lease_held_by_another_thread() {
        let history = history();
        let pointer = history.as_ptr();
        let lease = history.lease();
        let (held, release) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            assert_eq!(lease.len(), 1);
            held.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(lease);
        });
        release.recv().unwrap();
        let started = std::time::Instant::now();
        let requests = history.into_vec();
        assert!(started.elapsed() >= std::time::Duration::from_millis(30));
        assert_eq!(requests.as_ptr(), pointer);
        worker.join().unwrap();
    }
}
