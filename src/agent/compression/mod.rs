//! Model-written compression of a session that is close to its context limit.
mod plan;
mod render;

use crate::adapter::ChatBackend;
use crate::model_api::registry::ConstructedBackend;
use crate::profile::CompressionSettings;

/// The model that writes summaries when the profile names one other than the session's own.
struct Summarizer {
    backend: std::sync::Arc<dyn ChatBackend>,
    context_limit: Option<u64>,
}

pub(super) struct Compression {
    /// Share of the context budget a request may reach before the session is compressed.
    threshold: f64,
    summarizer: Option<Summarizer>,
}

impl Default for Compression {
    fn default() -> Self {
        Self {
            threshold: CompressionSettings::default().threshold,
            summarizer: None,
        }
    }
}

impl super::CodingAgent {
    /// Set when to compress and, when it is not the session's own model, which model writes
    /// the summary. Its credentials join the values scrubbed from output.
    pub(crate) fn with_compression(
        mut self,
        threshold: f64,
        summarizer: Option<ConstructedBackend>,
    ) -> Self {
        self.compression = Compression {
            threshold,
            summarizer: summarizer.map(|constructed| {
                self.secrets.extend(constructed.secret_values);
                Summarizer {
                    backend: constructed.backend.into(),
                    context_limit: constructed.context_limit,
                }
            }),
        };
        self
    }
}

#[cfg(test)]
mod plan_tests;
