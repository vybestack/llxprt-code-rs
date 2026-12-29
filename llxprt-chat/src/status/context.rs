//! The worker's `context.get` estimate of the next request.

use super::{Key, Policy, Reading, Scope, Source, SourceId};
use crate::bridge;
use crate::probe::command::Cancel;
use serde::Deserialize;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::time::Duration;

pub const CONTEXT: SourceId<Context> = SourceId::new("context");

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Context {
    pub basis: String,
    pub reason: Option<String>,
    pub estimated_input: Option<u64>,
    pub configured_limit: Option<u64>,
    pub output_reserve: Option<u64>,
    pub terminal_reserve: Option<u64>,
    pub margin: Option<u64>,
    pub includes_draft: bool,
    #[serde(skip)]
    pub model: Option<String>,
}

fn term(value: Option<u64>) -> String {
    value.map_or_else(|| "?".to_string(), |v| v.to_string())
}

impl Context {
    pub fn summary(&self) -> String {
        match self.estimated_input {
            Some(tokens) => format!("ctx est {tokens}/{} tok", term(self.configured_limit)),
            None => "ctx unavailable".to_string(),
        }
    }

    pub fn detail(&self) -> String {
        crate::i18n::render(
            "ctx.detail",
            &[
                &self.basis,
                &self
                    .reason
                    .as_ref()
                    .map(|r| format!(" ({r})"))
                    .unwrap_or_default(),
                crate::i18n::text(if self.includes_draft {
                    "ctx.in"
                } else {
                    "ctx.out"
                }),
                &term(self.configured_limit),
                &term(self.output_reserve),
                &term(self.terminal_reserve),
                &term(self.margin),
            ],
        )
    }
}

pub struct ContextSource {
    worker: PathBuf,
}

impl ContextSource {
    pub fn new(worker: PathBuf) -> Self {
        Self { worker }
    }
}

fn request(scope: &Scope) -> serde_json::Value {
    let mut data = match &scope.target {
        serde_json::Value::Object(target) => target.clone(),
        _ => serde_json::Map::new(),
    };
    if !scope.draft.is_empty() {
        data.insert("draft".into(), scope.draft.clone().into());
    }
    let mut request = serde_json::json!({
        "v": 1, "id": "context", "op": "context.get",
        "profile": scope.profile, "cwd": scope.cwd, "data": data,
        "localoauth": scope.localoauth,
    });
    for (key, value) in [("session", &scope.session), ("branch", &scope.branch)] {
        if let Some(value) = value {
            request[key] = value.clone().into();
        }
    }
    if let Some(revision) = scope.profile_revision {
        request["profile_revision"] = revision.into();
    }
    request
}

impl Source<Context> for ContextSource {
    fn deferred(&self, scope: &Scope) -> Option<&'static str> {
        scope.running.then_some("turn running")
    }
    fn key(&self, scope: &Scope) -> Key {
        let mut draft = DefaultHasher::new();
        scope.draft.hash(&mut draft);
        Key {
            identity: format!(
                "{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{}:{}:{:?}",
                scope.cwd,
                scope.identity,
                scope.profile,
                scope.profile_revision,
                scope.session,
                scope.branch,
                scope.target,
                scope.localoauth,
                scope.context_route
            ),
            revision: format!("{}:{}:{:x}", scope.running, scope.turn_mark, draft.finish()),
        }
    }

    fn policy(&self) -> Policy {
        Policy {
            every: Duration::from_secs(60),
            debounce: Duration::from_millis(300),
        }
    }

    fn read(&self, scope: &Scope, cancel: &Cancel) -> Reading<Context> {
        if scope.running {
            return Reading::Unknown("turn running".into());
        }
        let data = match bridge::request_bounded(&self.worker, &request(scope), cancel) {
            Ok(data) => data,
            Err(error) => return Reading::Failed(error.to_string()),
        };
        match Context::deserialize(&data) {
            Ok(mut context) => {
                context.model = data["as_of"]["model"].as_str().map(str::to_string);
                Reading::Value(context)
            }
            Err(error) => Reading::Failed(format!("decode context: {error}")),
        }
    }
}
