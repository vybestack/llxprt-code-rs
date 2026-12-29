//! Shares one read per source between every visible field, off the UI
//! thread, and discards what a newer scope has superseded.

use super::{Cell, Field, FieldInfo, Key, Reading, Scope, Source, SourceId};
use crate::chat::state::AppState;
use crate::probe::command::Cancel;
use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Instant;

enum Sample<T> {
    Pending,
    Fresh(T, Instant),
    Stale(T, Instant, String),
    Unknown(String),
    Denied,
    Failed(String),
}

impl<T> Sample<T> {
    /// Fold a new read into what is shown. A failure keeps the old
    /// value marked stale; denial and unknown remove it.
    fn accept(self, reading: Reading<T>, now: Instant) -> Self {
        match (reading, self) {
            (Reading::Value(value), _) => Sample::Fresh(value, now),
            (Reading::Failed(why), Sample::Fresh(value, at) | Sample::Stale(value, at, _)) => {
                Sample::Stale(value, at, why)
            }
            (Reading::Failed(why), _) => Sample::Failed(why),
            (Reading::Unknown(why), _) => Sample::Unknown(why),
            (Reading::Denied, _) => Sample::Denied,
        }
    }

    fn outdated(self) -> Self {
        match self {
            Sample::Fresh(value, at) => Sample::Stale(value, at, "updating".into()),
            other => other,
        }
    }
}

struct Flight<T> {
    cancel: Cancel,
    result: Receiver<Reading<T>>,
}

impl<T> Drop for Flight<T> {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct Subscription<T> {
    source: Arc<dyn Source<T>>,
    sample: Sample<T>,
    key: Option<Key>,
    flight: Option<Flight<T>>,
    due: Instant,
}

impl<T: Send + 'static> Subscription<T> {
    fn invalidate(&mut self, now: Instant, scope: &Scope) {
        let key = self.source.key(scope);
        match &self.key {
            Some(old) if old == &key => return,
            Some(old) if old.identity == key.identity => {
                self.sample = std::mem::replace(&mut self.sample, Sample::Pending).outdated();
                self.due = now + self.source.policy().debounce;
            }
            _ => {
                self.sample = Sample::Pending;
                self.due = now;
            }
        }
        self.flight = None;
        self.key = Some(key);
    }

    fn collect(&mut self, now: Instant) {
        let Some(flight) = &self.flight else {
            return;
        };
        let reading = match flight.result.try_recv() {
            Ok(reading) => reading,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Reading::Failed("source stopped".into()),
        };
        self.flight = None;
        self.due = now + self.source.policy().every;
        self.sample = std::mem::replace(&mut self.sample, Sample::Pending).accept(reading, now);
    }

    fn start(&mut self, scope: &Scope) {
        let cancel = Cancel::default();
        let (tx, result) = std::sync::mpsc::channel();
        let (source, scope, token) = (self.source.clone(), scope.clone(), cancel.clone());
        std::thread::spawn(move || {
            // A closed receiver is a superseded read.
            let _ = tx.send(source.read(&scope, &token));
        });
        self.flight = Some(Flight { cancel, result });
    }
}

trait Polled {
    fn poll(&mut self, now: Instant, scope: &Scope);
    fn unsubscribe(&mut self);
    fn as_any(&self) -> &dyn Any;
    fn value_type(&self) -> TypeId;
}

impl<T: Send + 'static> Polled for Subscription<T> {
    fn poll(&mut self, now: Instant, scope: &Scope) {
        self.invalidate(now, scope);
        if let Some(reason) = self.source.deferred(scope) {
            self.flight = None;
            match &mut self.sample {
                Sample::Stale(_, _, why) if why != reason => *why = reason.into(),
                Sample::Pending => self.sample = Sample::Unknown(reason.into()),
                _ => {}
            }
            return;
        }
        self.collect(now);
        if self.flight.is_none() && now >= self.due {
            self.start(scope);
        }
    }
    fn unsubscribe(&mut self) {
        self.flight = None;
        self.key = None;
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn value_type(&self) -> TypeId {
        TypeId::of::<T>()
    }
}

type Render = Box<dyn Fn(Option<&dyn Any>, &AppState, Instant) -> Cell>;

struct Bound {
    info: FieldInfo,
    source: Option<(&'static str, TypeId)>,
    render: Render,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    #[error("status source {0} is registered twice")]
    DuplicateSource(String),
    #[error("status field {0} is registered twice")]
    DuplicateField(String),
    #[error("status field {field} has no source {source_name} of its type")]
    MissingSource { field: String, source_name: String },
}

/// The compiled-in contributions, validated before the terminal opens.
#[derive(Default)]
pub struct Catalog {
    sources: Vec<(&'static str, Box<dyn Polled>)>,
    fields: Vec<Bound>,
}

fn present<T>(sample: &Sample<T>, field: &Field<T>, now: Instant) -> Cell {
    let cell = |text: String, detail: String| Cell { text, detail };
    let short = field.short;
    match sample {
        Sample::Pending => cell(
            format!("{short} …"),
            crate::i18n::text("status.loading").into(),
        ),
        Sample::Fresh(value, _) => cell((field.show)(value), (field.detail)(value)),
        Sample::Stale(value, at, why) => {
            let age = now.saturating_duration_since(*at).as_secs();
            cell(
                format!("{} (stale {age}s)", (field.show)(value)),
                format!("stale: {why}; {}", (field.detail)(value)),
            )
        }
        Sample::Unknown(why) => cell(
            format!("{short} ?"),
            crate::i18n::render("status.unknown", &[&why.to_string()]),
        ),
        Sample::Denied => cell(
            crate::i18n::render("status.permission", &[short]),
            crate::i18n::text("status.denied").into(),
        ),
        Sample::Failed(why) => cell(
            crate::i18n::render("status.failed", &[short]),
            crate::i18n::render("status.err", &[&why.to_string()]),
        ),
    }
}

impl Catalog {
    pub fn add_source<T: Send + 'static>(
        &mut self,
        id: SourceId<T>,
        source: impl Source<T> + 'static,
    ) {
        let subscription = Subscription {
            source: Arc::new(source),
            sample: Sample::Pending,
            key: None,
            flight: None,
            due: Instant::now(),
        };
        self.sources.push((id.name, Box::new(subscription)));
    }

    pub fn add_field<T: Send + 'static>(&mut self, field: Field<T>) {
        let info = FieldInfo {
            id: field.id.into(),
            label: field.label.into(),
        };
        let source = Some((field.source.name, TypeId::of::<T>()));
        let render: Render = Box::new(move |source, _, now| {
            match source.and_then(|any| any.downcast_ref::<Subscription<T>>()) {
                Some(subscription) => present(&subscription.sample, &field, now),
                // `Monitor::new` rejects a field whose source is absent.
                None => unreachable!("status field bound without its source"),
            }
        });
        self.fields.push(Bound {
            info,
            source,
            render,
        });
    }

    /// A field answered from chat state, with no acquisition.
    pub fn add_state_field(
        &mut self,
        id: &str,
        label: &str,
        show: fn(&AppState) -> Option<String>,
    ) {
        let short = id.to_string();
        let render: Render = Box::new(move |_, state, _| match show(state) {
            Some(text) => Cell {
                detail: crate::i18n::text("status.chat").into(),
                text,
            },
            None => Cell {
                text: format!("{short} ?"),
                detail: crate::i18n::text("status.unreported").into(),
            },
        });
        self.fields.push(Bound {
            info: FieldInfo {
                id: id.into(),
                label: label.into(),
            },
            source: None,
            render,
        });
    }
}

pub struct Monitor {
    catalog: Catalog,
}

impl Monitor {
    pub fn new(catalog: Catalog) -> Result<Self, CatalogError> {
        let mut types = BTreeMap::new();
        for (name, source) in &catalog.sources {
            if types.insert(*name, source.value_type()).is_some() {
                return Err(CatalogError::DuplicateSource((*name).into()));
            }
        }
        let mut ids = BTreeSet::new();
        for field in &catalog.fields {
            if !ids.insert(&field.info.id) {
                return Err(CatalogError::DuplicateField(field.info.id.clone()));
            }
            if let Some((name, value)) = field.source {
                if types.get(name) != Some(&value) {
                    return Err(CatalogError::MissingSource {
                        field: field.info.id.clone(),
                        source_name: name.into(),
                    });
                }
            }
        }
        Ok(Self { catalog })
    }

    pub fn fields(&self) -> Vec<FieldInfo> {
        self.catalog.fields.iter().map(|f| f.info.clone()).collect()
    }

    /// Advance the sources behind the `wanted` fields and return their
    /// cells. Other sources are cancelled and not read.
    pub fn poll(
        &mut self,
        now: Instant,
        scope: &Scope,
        wanted: &[String],
        state: &AppState,
    ) -> BTreeMap<String, Cell> {
        let active: BTreeSet<&str> = self
            .catalog
            .fields
            .iter()
            .filter(|f| wanted.contains(&f.info.id))
            .filter_map(|f| Some(f.source?.0))
            .collect();
        for (name, source) in &mut self.catalog.sources {
            if active.contains(name) {
                source.poll(now, scope);
            } else {
                source.unsubscribe();
            }
        }
        wanted
            .iter()
            .map(|id| {
                let cell = match self.catalog.fields.iter().find(|f| &f.info.id == id) {
                    Some(field) => {
                        let source = field.source.and_then(|(name, _)| {
                            let found = self.catalog.sources.iter().find(|s| s.0 == name);
                            found.map(|s| s.1.as_any())
                        });
                        (field.render)(source, state, now)
                    }
                    None => Cell {
                        text: format!("{id} unavailable"),
                        detail: "no registered field has this id".into(),
                    },
                };
                (id.clone(), cell)
            })
            .collect()
    }
}
#[cfg(test)]
mod context_tests {
    use super::*;
    use crate::status::{Context, ContextSource};
    #[test]
    fn busy_context_keeps_only_same_route_and_refreshes_on_idle() {
        let now = Instant::now();
        let mut scope = Scope::default();
        let mut sub = Subscription {
            source: Arc::new(ContextSource::new("unused".into())),
            sample: Sample::Pending,
            key: None,
            flight: None,
            due: now,
        };
        sub.invalidate(now, &scope);
        let value: Context = serde_json::from_str(
            r#"{"basis":"draft","estimated_input":42,"includes_draft":false}"#,
        )
        .unwrap();
        assert_eq!(value.summary(), "ctx est 42/? tok");
        sub.sample = Sample::Fresh(value.clone(), now);
        for n in 1..=2 {
            scope.running = true;
            scope.turn_mark = n.to_string();
            scope.draft.push('a');
            sub.poll(now + std::time::Duration::from_secs(n), &scope);
            assert!(sub.flight.is_none());
            assert!(
                matches!(&sub.sample,Sample::Stale(v,_,why) if v==&value && why=="turn running")
            );
        }
        scope.running = false;
        sub.invalidate(now, &scope);
        assert!(sub.due <= now + std::time::Duration::from_secs(1));
        for change in 0..5 {
            sub.sample = Sample::Fresh(value.clone(), now);
            scope.running = true;
            match change {
                0 => scope.session = Some("b".into()),
                1 => scope.branch = Some("c".into()),
                2 => scope.localoauth = true,
                3 => scope.context_route = "different".into(),
                _ => scope.profile = "other".into(),
            };
            sub.poll(now, &scope);
            assert!(matches!(sub.sample, Sample::Unknown(_)));
        }
    }
}
