//! A fallible, forward-only sequence of neutral requests.
//!
//! The saved prefix cursor and an in-memory slice both implement it, so a pass over a
//! history (legality, quoting, hashing, sizing, provider serialization) is written once
//! and runs record by record. A source lends one request until the next step; callers
//! cannot keep a borrowed record across steps.

use serdes_ai::core::ModelRequest;

use crate::session::StoreError;

pub trait RequestSource {
    /// Move to the next request. `Ok(false)` is a verified end of input. After an error
    /// the source stays failed and never yields another record.
    fn advance(&mut self) -> Result<bool, StoreError>;

    /// The request the last successful [`advance`](Self::advance) reached.
    ///
    /// # Panics
    /// When no request is current: before the first `advance`, or after the end.
    fn current(&self) -> &ModelRequest;

    /// The next request, `Ok(None)` at a verified end of input.
    fn next_request(&mut self) -> Result<Option<&ModelRequest>, StoreError> {
        if self.advance()? {
            Ok(Some(self.current()))
        } else {
            Ok(None)
        }
    }
}

/// An in-memory slice as a source.
pub struct SliceSource<'a> {
    requests: &'a [ModelRequest],
    next: usize,
}

impl<'a> SliceSource<'a> {
    #[must_use]
    pub fn new(requests: &'a [ModelRequest]) -> Self {
        Self { requests, next: 0 }
    }
}

impl RequestSource for SliceSource<'_> {
    fn advance(&mut self) -> Result<bool, StoreError> {
        if self.next >= self.requests.len() {
            return Ok(false);
        }
        self.next += 1;
        Ok(true)
    }

    fn current(&self) -> &ModelRequest {
        &self.requests[self.next - 1]
    }
}

impl<T: RequestSource + ?Sized> RequestSource for Box<T> {
    fn advance(&mut self) -> Result<bool, StoreError> {
        (**self).advance()
    }

    fn current(&self) -> &ModelRequest {
        (**self).current()
    }
}

/// Two sources in order: the saved prefix, then requests that are not saved yet.
pub struct Chain<A, B> {
    first: A,
    second: B,
    in_second: bool,
}

impl<A: RequestSource, B: RequestSource> Chain<A, B> {
    #[must_use]
    pub fn new(first: A, second: B) -> Self {
        Self {
            first,
            second,
            in_second: false,
        }
    }
}

impl<A: RequestSource, B: RequestSource> RequestSource for Chain<A, B> {
    fn advance(&mut self) -> Result<bool, StoreError> {
        if !self.in_second {
            if self.first.advance()? {
                return Ok(true);
            }
            self.in_second = true;
        }
        self.second.advance()
    }

    fn current(&self) -> &ModelRequest {
        if self.in_second {
            self.second.current()
        } else {
            self.first.current()
        }
    }
}
