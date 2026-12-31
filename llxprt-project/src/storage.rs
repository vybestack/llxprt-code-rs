use crate::{Error, Result};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const BUSY: Duration = Duration::from_secs(5);
const DB: &str = "catalog.db";
pub(crate) const KEY: &str = "catalog.key";

#[derive(Serialize, Deserialize, PartialEq)]
pub(crate) struct Directory {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}
impl Directory {
    pub fn pin(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(Error::Identity);
        }
        let meta = path.symlink_metadata()?;
        if !meta.is_dir() || path.canonicalize()? != path {
            return Err(Error::Identity);
        }
        Ok(Self {
            path: path.into(),
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    pub fn verify(&self) -> Result<()> {
        if Self::pin(&self.path).as_ref().ok() != Some(self) {
            return Err(Error::Identity);
        }
        Ok(())
    }
}
#[derive(Serialize, Deserialize, PartialEq)]
pub(crate) struct Identity {
    pub root: Directory,
    pub config: Directory,
    db: (u64, u64),
    key: (u64, u64),
}

pub(crate) struct Vault(Zeroizing<[u8; 64]>);
impl Vault {
    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(self.0[..32].into())
    }
    pub fn digest(&self, bytes: &[u8]) -> Vec<u8> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.0[32..]).expect("fixed key");
        mac.update(bytes);
        mac.finalize().into_bytes().to_vec()
    }
    // Authenticate the record identity with the independent MAC half as well:
    // a damaged lookup key must never look like a miss on an existing receipt.
    pub fn seal(&self, id: &str, value: &impl Serialize) -> Result<Vec<u8>> {
        let mut nonce = [0; 24];
        getrandom::fill(&mut nonce).map_err(|_| Error::Unavailable)?;
        let data = serde_json::to_vec(value)?;
        let encrypted = self
            .cipher()
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: &data,
                    aad: &self.digest(id.as_bytes()),
                },
            )
            .map_err(|_| Error::Unavailable)?;
        let mut record = nonce.to_vec();
        record.extend(encrypted);
        Ok(record)
    }
    pub fn open<T: DeserializeOwned>(&self, id: &str, record: &[u8]) -> Result<T> {
        let (nonce, body) = record.split_at_checked(24).ok_or(Error::Protected)?;
        let data = self
            .cipher()
            .decrypt(
                nonce.into(),
                Payload {
                    msg: body,
                    aad: &self.digest(id.as_bytes()),
                },
            )
            .map_err(|_| Error::Protected)?;
        serde_json::from_slice(&data).map_err(|_| Error::Protected)
    }
}

pub(crate) fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}
pub(crate) fn private(path: &Path, dir: bool) -> Result<(u64, u64)> {
    check_mode(path.symlink_metadata()?, dir)
}
fn private_mode(owner: u32, mode: u32, dir: bool) -> bool {
    owner == uid() && mode & 0o7777 == if dir { 0o700 } else { 0o600 }
}
fn check_mode(m: fs::Metadata, dir: bool) -> Result<(u64, u64)> {
    if !private_mode(m.uid(), m.mode(), dir)
        || if dir {
            !m.is_dir()
        } else {
            !m.is_file() || m.nlink() != 1
        }
    {
        return Err(Error::Protected);
    }
    Ok((m.dev(), m.ino()))
}
fn sidecars(root: &Path) -> Result<()> {
    for suffix in ["-journal", "-wal", "-shm"] {
        let path = root.join(format!("{DB}{suffix}"));
        check_sidecar(|| path.symlink_metadata())?;
    }
    Ok(())
}
fn check_sidecar(mut stat: impl FnMut() -> std::io::Result<fs::Metadata>) -> Result<()> {
    // SQLite's last connection can unlink a sidecar during lstat. Recheck the
    // name once for an otherwise private, unlinked file; never trust a replacement.
    let current = match stat() {
        Ok(m) if m.is_file() && m.nlink() == 0 && private_mode(m.uid(), m.mode(), false) => stat(),
        other => other,
    };
    match current {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        meta => check_mode(meta?, false).map(|_| ()),
    }
}
fn create(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

/// Bind the catalog header to cheap index counts. Missing rows must not silently
/// erase a receipt or a membership. Payloads authenticate individually on access.
pub(crate) fn header(db: &Connection, rev: u64) -> Result<String> {
    let (projects, members, receipts): (u64, u64, u64) = db.query_one(
        "SELECT (SELECT count(*) FROM project),
                (SELECT count(*) FROM member),
                (SELECT count(*) FROM receipt)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if receipts != rev {
        return Err(Error::Protected);
    }
    Ok(format!("catalog:1:{rev}:{projects}:{members}"))
}

// Reads authenticate only the selected rows. Before committing any mutation,
// also verify the previous sealed snapshot: a damaged lookup token must not
// appear to be a receipt miss, nor may a write bless unrelated corruption.
// Stream length-delimited columns in primary-key order, without decrypting them.
pub(crate) fn snapshot(db: &Connection) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut queries = vec![
        "SELECT id,CAST(rank AS TEXT),coordinator,config FROM project ORDER BY id",
        "SELECT id,project,CAST(archived AS TEXT),binding FROM member ORDER BY id",
        "SELECT token,value FROM receipt ORDER BY token",
    ];
    if db.table_exists(None, "run")? {
        queries.extend(["SELECT CAST(epoch AS TEXT) FROM runtime", "SELECT id,session,state,CAST(epoch AS TEXT),CAST(bytes AS TEXT),CAST(seq AS TEXT),spec FROM run ORDER BY id"]);
    }
    if db.table_exists(None, "queue")? {
        queries.push("SELECT run,coalesce(parent,''),CAST(resumed AS TEXT),CAST(cancel AS TEXT),controls FROM queue ORDER BY run");
    }
    if db.table_exists(None, "delegation")? {
        queries.push("SELECT parent,child FROM delegation ORDER BY child");
    }
    for (table, sql) in queries.iter().enumerate() {
        let mut stmt = db.prepare(sql)?;
        let columns = stmt.column_count();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            hash.update([table as u8]);
            for col in 0..columns {
                let field = row.get_ref(col)?.as_bytes().map_err(|_| Error::Protected)?;
                hash.update((field.len() as u64).to_be_bytes());
                hash.update(field);
            }
        }
    }
    Ok(hash.finalize().into())
}

pub(crate) struct Store {
    pub conn: Connection,
    pub vault: Vault,
    pub identity: Identity,
}
impl Store {
    pub fn open(home: &Path, config: &Path, initialize: bool) -> Result<Self> {
        Directory::pin(home)?;
        let config = Directory::pin(config).map_err(|_| Error::Identity)?;
        let root = home.join(".llxprt-project");
        let db = root.join(DB);
        let key = root.join(KEY);
        // Serialize only cold creation. Never interpret an existing empty or partial directory as new.
        let gate = File::open(home)?;
        let cold = matches!(root.symlink_metadata(), Err(e) if e.kind()==ErrorKind::NotFound);
        let deadline = Instant::now() + BUSY;
        loop {
            let lock = if cold {
                gate.try_lock()
            } else {
                gate.try_lock_shared()
            };
            match lock {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => return Err(Error::Unavailable),
            }
        }
        let fresh = if initialize && cold {
            match fs::DirBuilder::new().mode(0o700).create(&root) {
                Ok(()) => true,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
                Err(_) => return Err(Error::Unavailable),
            }
        } else {
            false
        };
        private(&root, true)?;
        let mut bytes = Zeroizing::new([0; 64]);
        if fresh {
            getrandom::fill(bytes.as_mut()).map_err(|_| Error::Unavailable)?;
            let mut f = create(&key)?;
            f.write_all(bytes.as_ref())?;
            f.sync_all()?;
            create(&db)?;
        }
        let identity = Identity {
            root: Directory::pin(&root)?,
            config,
            db: private(&db, false)?,
            key: private(&key, false)?,
        };
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&key)?;
        if check_mode(file.metadata()?, false)? != identity.key || file.metadata()?.len() != 64 {
            return Err(Error::Protected);
        }
        file.read_exact(bytes.as_mut())?;
        let vault = Vault(bytes);
        sidecars(&root)?;
        let mut conn = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY)?;
        conn.execute_batch(
            "PRAGMA trusted_schema=OFF;
                            PRAGMA temp_store=MEMORY;
                            PRAGMA foreign_keys=ON;
                            PRAGMA synchronous=FULL;",
        )?;
        if fresh {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.execute(
                "INSERT INTO catalog VALUES(1,0,?1)",
                [vault.seal(
                    &header(&tx, 0)?,
                    &(&identity, crate::model::Inventory::new(), snapshot(&tx)?),
                )?],
            )?;
            tx.commit()?;
            File::open(&root)?.sync_all()?;
        }
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version != 1 {
            return Err(Error::Format);
        }
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if mode != "wal"
            || private(&db, false)? != identity.db
            || private(&key, false)? != identity.key
        {
            return Err(Error::Protected);
        }
        sidecars(&root)?;
        Ok(Self {
            conn,
            vault,
            identity,
        })
    }
}

/// Account lookup, not HOME or cwd: a changed client environment cannot fork the catalog.
pub(crate) fn account_home() -> Result<PathBuf> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    let mut buf = vec![0; 65536];
    let mut entry = std::mem::MaybeUninit::uninit();
    let mut result = std::ptr::null_mut();
    // SAFETY: writable passwd, result pointer and scratch buffer outlive the call;
    // only read the returned NUL-terminated directory on success, copying before drop.
    let path = unsafe {
        if libc::getpwuid_r(
            uid(),
            entry.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        ) != 0
            || result.is_null()
            || (*result).pw_dir.is_null()
        {
            return Err(Error::Unavailable);
        }
        PathBuf::from(std::ffi::OsStr::from_bytes(
            CStr::from_ptr((*result).pw_dir).to_bytes(),
        ))
    };
    Directory::pin(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlinked_sidecar_requires_a_fresh_private_file_or_absence() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("catalog.db-shm");
        let old = create(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(old.metadata().unwrap().nlink(), 0);
        let recheck = || {
            let mut first = Some(old.metadata());
            check_sidecar(|| first.take().unwrap_or_else(|| path.symlink_metadata()))
        };
        recheck().unwrap();
        create(&path).unwrap();
        recheck().unwrap();
        let target = dir.path().join("target");
        fs::hard_link(&path, &target).unwrap();
        assert!(matches!(recheck(), Err(Error::Protected)));
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(matches!(recheck(), Err(Error::Protected)));
        assert!(matches!(
            check_sidecar(|| old.metadata()),
            Err(Error::Protected)
        ));
    }

    #[test]
    fn reject_non_private_modes_and_wrong_owner() {
        // Exercise permissive inputs without granting permissions to real files.
        for (dir, expected) in [(true, 0o700), (false, 0o600)] {
            for mode in 0..=0o7777 {
                assert_eq!(private_mode(uid(), mode, dir), mode == expected);
            }
            assert!(!private_mode(uid().wrapping_add(1), expected, dir));
        }
    }
}
