//! A fallible, forward-only sequence of neutral requests.
//!
//! The saved prefix cursor and an in-memory slice both implement it, so a pass over a
//! history (legality, quoting, hashing, sizing, provider serialization) is written once
//! and runs record by record. A source lends one request until the next step; callers
//! cannot keep a borrowed record across steps.

use serdes_ai::core::ModelRequest;
use std::convert::Infallible;
use std::marker::PhantomData;

pub trait RequestSource {
    /// Forward the reader's own error until the consumer translates it.
    type Error: std::error::Error;

    /// Move to the next request. `Ok(false)` is a verified end of input. After an error
    /// the source stays failed and never yields another record.
    fn advance(&mut self) -> Result<bool, Self::Error>;

    /// The request the last successful [`advance`](Self::advance) reached.
    ///
    /// # Panics
    /// When no request is current: before the first `advance`, or after the end.
    fn current(&self) -> &ModelRequest;

    /// The next request, `Ok(None)` at a verified end of input.
    fn next_request(&mut self) -> Result<Option<&ModelRequest>, Self::Error> {
        if self.advance()? {
            Ok(Some(self.current()))
        } else {
            Ok(None)
        }
    }
}

/// An in-memory slice as a source.
pub struct SliceSource<'a, E = Infallible> {
    requests: &'a [ModelRequest],
    next: usize,
    error: PhantomData<fn() -> E>,
}

impl<'a> SliceSource<'a> {
    #[must_use]
    pub fn new(requests: &'a [ModelRequest]) -> Self {
        Self::with_error(requests)
    }
}

impl<'a, E> SliceSource<'a, E> {
    /// A slice never fails, but can share the error type of a fallible source.
    #[must_use]
    pub fn with_error(requests: &'a [ModelRequest]) -> Self {
        Self {
            requests,
            next: 0,
            error: PhantomData,
        }
    }
}

impl<E: std::error::Error> RequestSource for SliceSource<'_, E> {
    type Error = E;

    fn advance(&mut self) -> Result<bool, Self::Error> {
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
    type Error = T::Error;

    fn advance(&mut self) -> Result<bool, Self::Error> {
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

impl<A: RequestSource, B: RequestSource<Error = A::Error>> Chain<A, B> {
    #[must_use]
    pub fn new(first: A, second: B) -> Self {
        Self {
            first,
            second,
            in_second: false,
        }
    }
}

impl<A: RequestSource, B: RequestSource<Error = A::Error>> RequestSource for Chain<A, B> {
    type Error = A::Error;

    fn advance(&mut self) -> Result<bool, Self::Error> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    struct Truncated;

    impl RequestSource for Truncated {
        type Error = Error;

        fn advance(&mut self) -> Result<bool, Self::Error> {
            Err(ErrorKind::UnexpectedEof.into())
        }

        fn current(&self) -> &ModelRequest {
            panic!("a failed source has no current request")
        }
    }

    #[test]
    fn a_boxed_chain_preserves_the_source_error_and_never_reads_past_it() {
        let tail = [ModelRequest::new()];
        let mut source: Box<dyn RequestSource<Error = Error>> =
            Box::new(Chain::new(Truncated, SliceSource::with_error(&tail)));
        for _ in 0..2 {
            let error = source.next_request().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
        }
    }
}
