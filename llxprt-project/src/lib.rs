//! Headless catalog and finite discussion runner.
mod model;
mod runtime;
mod storage;
use model::*;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};
use storage::{Identity, Store, Vault};

pub type Profiles = BTreeMap<String, String>;
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
pub enum Error {
    Active,
    Capacity,
    Invalid,
    Version,
    Conflict,
    Stale,
    Missing,
    Membership,
    Coordinator,
    Protected,
    Identity,
    UnverifiedCursor,
    Format,
    Unavailable,
}
impl Error {
    pub fn response(&self) -> (u8, Value) {
        let (code, name) = match self {
            Self::Active => (2, "managed_active"),
            Self::Capacity => (2, "capacity"),
            Self::Invalid => (2, "invalid_request"),
            Self::Version => (2, "unsupported_version"),
            Self::Conflict => (2, "operation_conflict"),
            Self::Stale => (3, "stale_revision"),
            Self::Missing => (2, "not_found"),
            Self::Membership => (2, "membership_conflict"),
            Self::Coordinator => (2, "coordinator_required"),
            Self::UnverifiedCursor => (4, "unverified_cursor"),
            Self::Identity => (4, "identity_mismatch"),
            Self::Format => (4, "unsupported_format"),
            Self::Protected => (4, "protected_state"),
            Self::Unavailable => (4, "unavailable"),
        };
        (code, json!({"v":1,"ok":false,"error":name}))
    }
}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::Protected
    }
}
impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::Invalid
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                Self::Unavailable
            }
            _ => Self::Protected,
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    pub coordinator: Option<String>,
    pub project: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum Command {
    #[serde(rename = "resources.list")]
    Resources {},
    #[serde(rename = "session.submit")]
    Submit {
        project: String,
        session: String,
        prompt: String,
        tools: String,
        wall_ms: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        predecessor: Option<String>,
    },
    #[serde(rename = "run.nudge")]
    Nudge {
        run: String,
        epoch: u64,
        text: String,
    },
    #[serde(rename = "run.cancel")]
    Cancel { run: String, epoch: u64 },
    #[serde(rename = "queue.resume")]
    Resume { run: String, predecessor: String },
    #[serde(rename = "run.get")]
    Run {
        run: String,
        control: Option<String>,
    },
    #[serde(rename = "run.events")]
    Events { run: String, after_seq: Option<u64> },
    #[serde(rename = "project.create")]
    Create {
        name: String,
        workspace: PathBuf,
        session: Option<String>,
        profile: Option<String>,
        launch: Option<String>,
        #[serde(default)]
        defaults: Defaults,
    },
    #[serde(rename = "project.list")]
    Projects {
        search: Option<String>,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    #[serde(rename = "project.get")]
    Get { project: String },
    #[serde(rename = "project.move")]
    Move { project: String, rank: usize },
    #[serde(rename = "project.defaults")]
    SetDefaults { project: String, defaults: Defaults },
    #[serde(rename = "profiles.set")]
    SetProfiles {
        #[serde(deserialize_with = "unique_profiles")]
        profiles: Profiles,
    },
    #[serde(rename = "session.register")]
    Register {
        project: String,
        session: Option<String>,
        name: String,
        profile: Option<String>,
        launch: Option<String>,
    },
    #[serde(rename = "session.designate")]
    Designate { project: String, session: String },
    #[serde(rename = "session.archive")]
    Archive {
        project: String,
        session: String,
        archived: bool,
    },
    #[serde(rename = "session.bind")]
    Bind {
        project: String,
        session: String,
        // A deliberate null clears a binding; an omitted field is not consent.
        #[serde(deserialize_with = "Option::deserialize")]
        profile: Option<String>,
    },
    #[serde(rename = "session.get")]
    Session { project: String, session: String },
    #[serde(rename = "session.list")]
    Sessions {
        project: String,
        search: Option<String>,
        archived: Option<bool>,
        offset: Option<usize>,
        limit: Option<usize>,
    },
}
use Command::*;

fn unique_profiles<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Profiles, D::Error> {
    struct UniqueProfiles;
    impl<'de> serde::de::Visitor<'de> for UniqueProfiles {
        type Value = Profiles;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique profile aliases")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> std::result::Result<Profiles, M::Error> {
            let mut profiles = Profiles::new();
            while let Some((name, revision)) = map.next_entry()? {
                if profiles.insert(name, revision).is_some() {
                    return Err(serde::de::Error::custom("duplicate profile"));
                }
            }
            Ok(profiles)
        }
    }
    input.deserialize_map(UniqueProfiles)
}

pub struct Request {
    pub command: Command,
    pub key: Option<String>,
    pub expected_rev: Option<u64>,
}
impl Request {
    fn validate(&self) -> Result<bool> {
        let query = matches!(
            &self.command,
            Resources {}
                | Run { .. }
                | Events { .. }
                | Projects { .. }
                | Get { .. }
                | Sessions { .. }
                | Session { .. }
        );
        if query != self.key.is_none()
            || self.key.as_ref().is_some_and(|s| !reference(s))
            || (!query
                && !matches!(
                    &self.command,
                    Create { .. }
                        | Register { .. }
                        | Submit { .. }
                        | Nudge { .. }
                        | Cancel { .. }
                        | Resume { .. }
                )
                && self.expected_rev.is_none())
        {
            return Err(Error::Invalid);
        }
        self.command.validate()?;
        Ok(query)
    }
    pub fn parse(input: &[u8]) -> Result<Self> {
        if input.len() > 1048576 {
            return Err(Error::Invalid);
        }
        // Deserialize directly: parsing through Value would silently accept duplicate
        // version, operation, or revision fields using the last value.
        #[derive(Deserialize)]
        struct Wire {
            v: u64,
            key: Option<String>,
            expected_rev: Option<u64>,
            #[serde(flatten)]
            command: Command,
        }
        let Wire {
            v,
            key,
            expected_rev,
            command,
        } = serde_json::from_slice(input)?;
        if input.len() > 65536 && !matches!(command, Submit { .. }) {
            return Err(Error::Invalid);
        }
        if v != 1 {
            return Err(Error::Version);
        }
        Ok(Self {
            key,
            expected_rev,
            command,
        })
    }
}

pub struct Catalog {
    owner_fault: std::sync::atomic::AtomicBool,
    home: PathBuf,
    config: PathBuf,
    #[cfg(any(debug_assertions, feature = "fixtures"))]
    fixture: bool,
}
impl Catalog {
    pub fn local() -> Result<Self> {
        Self::configured(storage::account_home()?, false)
    }
    fn configured(home: PathBuf, fixture: bool) -> Result<Self> {
        // Match worker src/app_paths.rs for profile selection only. HOME must
        // never move the catalog itself, even when a client changes profile roots.
        let selector = |name| std::env::var_os(name).map(PathBuf::from);
        let config = if let Some(path) =
            selector("LLXPRT_CONFIG_HOME").or_else(|| selector("LLXPRT_CONFIG_DIR"))
        {
            path
        } else if let Some(xdg) = selector("XDG_CONFIG_HOME").filter(|_| !cfg!(target_os = "macos"))
        {
            xdg.join("llxprt-code-rs")
        } else if let Some(base) = selector("HOME").or_else(|| selector("USERPROFILE")) {
            base.join(if cfg!(target_os = "macos") {
                "Library/Application Support/llxprt-code-rs"
            } else {
                ".config/llxprt-code-rs"
            })
        } else if fixture {
            home.clone()
        } else {
            return Err(Error::Identity);
        };
        if !config.is_absolute() {
            return Err(Error::Identity);
        }
        Ok(Self {
            owner_fault: Default::default(),
            home,
            config,
            #[cfg(any(debug_assertions, feature = "fixtures"))]
            fixture,
        })
    }
    #[cfg(any(debug_assertions, feature = "fixtures"))]
    pub fn fixture(home: PathBuf) -> Self {
        Self {
            owner_fault: Default::default(),
            config: home.clone(),
            fixture: true,
            home,
        }
    }
    #[cfg(any(debug_assertions, feature = "fixtures"))]
    pub fn fixture_cli(home: PathBuf) -> Result<Self> {
        Self::configured(home, true)
    }
    fn verified_context<'a>(
        tx: &'a Connection,
        vault: &'a storage::Vault,
        identity: &'a Identity,
        verify_schedule: bool,
    ) -> Result<(Context<'a>, [u8; 32])> {
        let (rev, state): (u64, Vec<u8>) =
            tx.query_one("SELECT rev,state FROM catalog", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let (saved, profiles, snapshot): (Identity, Inventory, [u8; 32]) =
            vault.open(&storage::header(tx, rev)?, &state)?;
        if &saved != identity {
            return Err(Error::Identity);
        }
        if verify_schedule && snapshot != storage::snapshot(tx)? {
            return Err(Error::Protected);
        }
        Ok((
            Context {
                home: identity.root.path.parent().ok_or(Error::Identity)?,
                db: tx,
                vault,
                profiles,
                config: &identity.config,
                rev,
            },
            snapshot,
        ))
    }
    fn transaction(&self, request: Request) -> Result<Value> {
        let query = request.validate()?;
        let Request {
            command,
            key,
            expected_rev,
        } = request;
        let Store {
            mut conn,
            vault,
            identity,
        } = Store::open(
            &self.home,
            &self.config,
            matches!(command, Create { .. } | SetProfiles { .. }),
        )?;
        let tx = conn.transaction_with_behavior(if query {
            TransactionBehavior::Deferred
        } else {
            TransactionBehavior::Immediate
        })?;
        let verify_schedule = !query || matches!(command, Run { .. } | Events { .. });
        let (mut ctx, _) = Self::verified_context(&tx, &vault, &identity, verify_schedule)?;
        let rev = ctx.rev;
        let mut receipt = None;
        if let Some(key) = key {
            // One host caller scope per account. Keep both user keys and request hashes out of SQL.
            let token = vault.digest(&serde_json::to_vec(&("host", storage::uid(), &key))?);
            let fingerprint = vault.digest(&serde_json::to_vec(&(1, &command, expected_rev))?);
            let aad = format!("receipt:1:{token:?}");
            if let Some(blob) = tx
                .query_row("SELECT value FROM receipt WHERE token=?", [&token], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .optional()?
            {
                let (prior, result): (Vec<u8>, Value) = vault.open(&aad, &blob)?;
                return if prior == fingerprint {
                    Ok(result)
                } else {
                    Err(Error::Conflict)
                };
            }
            receipt = Some((token, aad, fingerprint, key));
        }
        if expected_rev.is_some_and(|n| n != rev) {
            return Err(Error::Stale);
        }
        let mut result = ctx.apply(command)?;
        let next = rev + u64::from(!query);
        result["v"] = json!(1);
        result["ok"] = json!(true);
        result["catalog_rev"] = json!(next);
        if let Some((token, aad, fingerprint, key)) = receipt {
            result["op"] = json!(key);
            tx.execute(
                "INSERT INTO receipt VALUES(?,?)",
                params![token, vault.seal(&aad, &(fingerprint, &result))?],
            )?;
            tx.execute(
                "UPDATE catalog SET rev=?,state=?",
                params![
                    next,
                    vault.seal(
                        &storage::header(&tx, next)?,
                        &(&identity, ctx.profiles, storage::snapshot(&tx)?)
                    )?
                ],
            )?;
        }
        tx.commit()?;
        Ok(result)
    }
}
