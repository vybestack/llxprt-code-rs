//! Formatters are registry contributions: a plugin registered beside the
//! built-ins renders replies through the production screen.

use llxprt_chat::bridge::WorkerEvent;
use llxprt_chat::chat::chat_registry;
use llxprt_chat::driver::Driver;
use llxprt_chat::host::registry::{Registry, RegistryErrorKind};
use llxprt_chat::reader::format::{Checkpoint, FormatError, Formatter, Span, Spans, Tone};
use llxprt_chat::ui::keys::{Key, KeyKind};
use std::sync::Arc;

struct Shout;

impl Formatter for Shout {
    fn format(
        &self,
        slice: &str,
        _checkpoint: &mut Checkpoint,
        out: &mut Spans,
    ) -> Result<(), FormatError> {
        out.push(Span::new(0, slice.to_uppercase(), Tone::Strong))
    }
}

struct Flood;

impl Formatter for Flood {
    fn format(
        &self,
        _slice: &str,
        _checkpoint: &mut Checkpoint,
        out: &mut Spans,
    ) -> Result<(), FormatError> {
        loop {
            out.push(Span::new(0, "x".repeat(1024), Tone::Text))?;
        }
    }
}

fn validate(registry: &Registry) -> Result<(), RegistryErrorKind> {
    registry
        .validate(&["body"], &[])
        .map_err(|error| error.kind)
}

fn reply(registry: Registry) -> Driver {
    let mut d = Driver::new(registry, 80, 24);
    d.state.chat.reader.begin_turn("q");
    d.state.chat.reader.event(WorkerEvent::AssistantText {
        turn: 1,
        round: 1,
        text: "**quiet** words".into(),
    });
    d.frame();
    d
}

/// Composer to reader, then the format key.
fn next_format(d: &mut Driver) -> String {
    if !d.state.chat.reader.view.focused {
        d.key(Key::plain(KeyKind::Tab));
    }
    d.key(Key::char('m'));
    d.frame_text()
}

#[test]
fn a_registered_formatter_joins_the_cycle_without_touching_the_source() {
    let mut registry = chat_registry().expect("registry");
    registry.add_formatter("shout", "test-plugin", Arc::new(Shout));
    assert_eq!(validate(&registry), Ok(()));
    let mut d = reply(registry);
    assert!(d.frame_text().contains("quiet words"), "markdown first");
    assert!(next_format(&mut d).contains("**quiet** words"), "plain");
    assert!(next_format(&mut d).contains("**QUIET** WORDS"), "plugin");
    assert!(next_format(&mut d).contains("quiet words"), "back around");
}

#[test]
fn a_formatter_over_its_budget_is_a_visible_typed_failure() {
    let mut registry = chat_registry().expect("registry");
    registry.formatters.clear();
    registry.add_formatter("flood", "test-plugin", Arc::new(Flood));
    let mut d = reply(registry);
    let text = d.frame_text();
    assert!(text.contains("[formatter flood: output over"), "{text}");
}

#[test]
fn duplicate_formatter_ids_name_both_contributors() {
    let mut registry = chat_registry().expect("registry");
    registry.add_formatter("markdown", "test-plugin", Arc::new(Shout));
    let error = registry.validate(&["body"], &[]).expect_err("duplicate");
    assert_eq!(error.kind, RegistryErrorKind::DuplicateId);
    assert_eq!(error.contributors, ["chat", "test-plugin"]);
}
