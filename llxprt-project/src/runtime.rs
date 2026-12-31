//! The only waiting state is a single submitted discussion per session. A
//! claim is also our conservative dispatch barrier: even a crash during the
//! capability probe cannot cause an automatic second attempt.
use super::*;
use storage::Directory;
mod owner;
mod worker;

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Destination {
    pub workspace: Directory,
    pub profile: String,
    pub revision: u64,
    pub since: u64,
}
#[derive(Serialize, Deserialize)]
struct Spec {
    project: String,
    session: String,
    dest: Destination,
    prompt: String,
    wall_ms: u64,
    head: Value,
    history: Value,
}
struct Job {
    id: String,
    epoch: u64,
    config_identity: (u64, u64),
    deadline: std::time::Instant,
    spec: Spec,
}

impl Context<'_> {
    pub(super) fn submit(
        &self,
        project: String,
        session: String,
        prompt: String,
        wall_ms: u64,
    ) -> Result<Value> {
        self.db.execute_batch(include_str!("runtime/schema.sql"))?;
        let dest = self.destination(&project, &session)?;
        if self
            .db
            .prepare("SELECT 1 FROM run WHERE session=? AND state IN ('queued','running')")?
            .exists([&session])?
        {
            return Err(Error::Active);
        }
        let (count, bytes): (usize, usize) = self.db.query_one(
            "SELECT count(*),coalesce(sum(bytes),0) FROM run WHERE state='queued'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if count >= 32 || bytes + prompt.len() > 8 * 1024 * 1024 {
            return Err(Error::Capacity);
        }
        // Only a previous verified managed completion supplies a parent. Never
        // silently adopt an unrelated journal just because its session ID matches.
        let previous=self.db.query_row(
            "SELECT id FROM run WHERE session=? AND state='succeeded' ORDER BY rowid DESC LIMIT 1",
            [&session],|r|r.get::<_,String>(0),
        ).optional()?;
        let prior = match previous {
            Some(id) => self.observe(&id, None)?["snapshot"].clone(),
            None => Value::Null,
        };
        let id = fresh("run")?;
        let spec = Spec {
            project,
            session,
            dest,
            prompt,
            wall_ms,
            head: prior["head"].clone(),
            history: prior["history"].clone(),
        };
        let sealed = self.vault.seal(&format!("spec:1:{id}"), &spec)?;
        self.db.execute(
            "INSERT INTO run VALUES(?,?,'queued',0,?,?,0,?)",
            params![
                id,
                spec.session,
                spec.prompt.len(),
                sealed,
                self.vault.seal(
                    &format!("snapshot:1:{id}:0"),
                    &json!({"waiting":"capacity"})
                )?
            ],
        )?;
        Ok(json!({"run":id,"session":spec.session,"project":spec.project,"state":"queued"}))
    }
    pub(super) fn observe(&self, id: &str, after: Option<u64>) -> Result<Value> {
        if !self.db.table_exists(None, "run")? {
            return Err(Error::Missing);
        }
        let (session, state, epoch, seq, data): (String, String, u64, u64, Vec<u8>) = self
            .db
            .query_row(
                "SELECT session,state,epoch,seq,snapshot FROM run WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let snapshot: Value = self.vault.open(&format!("snapshot:1:{id}:{seq}"), &data)?;
        let mut view = json!({"run":id,"session":session,"state":state,"epoch":epoch,"seq":seq,"snapshot":snapshot});
        if let Some(after) = after {
            if after > seq {
                return Err(Error::Invalid);
            }
            // Eviction only removes a prefix. A missing suffix or interior
            // row would otherwise strand the reader behind the high-water mark.
            let retained: u64 = self.db.query_one(
                "SELECT count(*) FROM event WHERE run=? AND seq>? AND seq<=?",
                params![id, seq.saturating_sub(32), seq],
                |row| row.get(0),
            )?;
            if retained != seq.min(32) {
                return Err(Error::Protected);
            }
            let mut stmt = self
                .db
                .prepare("SELECT seq,body FROM event WHERE run=? AND seq>? ORDER BY seq")?;
            let mut rows = stmt.query(params![id, after])?;
            let mut events = vec![];
            let mut cursor = after;
            let mut gap = false;
            let mut size = view.to_string().len();
            while let Some(row) = rows.next()? {
                let n: u64 = row.get(0)?;
                let body: Value = self
                    .vault
                    .open(&format!("event:1:{id}:{n}"), &row.get::<_, Vec<u8>>(1)?)?;
                let e = json!({"seq":n,"data":body});
                size += e.to_string().len() + 1;
                if size > 64000 {
                    break;
                }
                gap |= n != cursor + 1 || e["data"]["kind"] == "gap";
                cursor = n;
                events.push(e);
            }
            view["gap"] = json!(gap);
            view["events"] = json!(events);
            view["next_seq"] = json!(cursor);
        }
        Ok(view)
    }
    fn epoch(&self) -> Result<u64> {
        Ok(self
            .db
            .query_one("SELECT epoch FROM runtime", [], |r| r.get(0))?)
    }
    fn publish(
        &self,
        id: &str,
        epoch: u64,
        state: &str,
        snapshot: &Value,
        events: &[Value],
    ) -> Result<()> {
        // BEGIN IMMEDIATE keeps the compare and the fenced update together.
        let mut seq: u64 = self.db.query_one(
            "SELECT seq FROM run WHERE id=? AND epoch=? AND state='running'
             AND epoch=(SELECT epoch FROM runtime)",
            params![id, epoch],
            |r| r.get(0),
        )?;
        for event in events {
            seq += 1;
            self.db.execute(
                "INSERT INTO event VALUES(?,?,?)",
                params![
                    id,
                    seq,
                    self.vault.seal(&format!("event:1:{id}:{seq}"), event)?
                ],
            )?;
        }
        self.db.execute(
            "DELETE FROM event WHERE run=? AND seq<=?",
            params![id, seq.saturating_sub(32)],
        )?;
        let sealed = self
            .vault
            .seal(&format!("snapshot:1:{id}:{seq}"), snapshot)?;
        self.db.execute(
            "UPDATE run SET seq=?,snapshot=?,state=?,
             spec=CASE WHEN ?='succeeded' THEN x'' ELSE spec END WHERE id=?",
            params![seq, sealed, state, state, id],
        )?;
        Ok(())
    }
    fn claim(&self, epoch: u64, last: &str) -> Result<Option<Job>> {
        if self.epoch()? != epoch {
            return Err(Error::Protected);
        }
        let mut stmt = self.db.prepare(
            "SELECT r.id,r.spec FROM run r JOIN member m ON r.session=m.id
             WHERE state='queued' ORDER BY m.project<=?,m.project,r.rowid LIMIT 1",
        )?;
        let Some((id, data)) = stmt
            .query_row([last], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .optional()?
        else {
            return Ok(None);
        };
        let spec: Spec = self.vault.open(&format!("spec:1:{id}"), &data)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(spec.wall_ms);
        let claimed = self.db.execute(
            "UPDATE run SET state='running',epoch=? WHERE id=? AND session=?
             AND state='queued' AND ?=(SELECT epoch FROM runtime)",
            params![epoch, id, spec.session, epoch],
        )?;
        if claimed != 1 {
            return Err(Error::Protected);
        }
        let job = Job {
            id,
            epoch,
            deadline,
            config_identity: (self.config.dev, self.config.ino),
            spec,
        };
        if self
            .destination(&job.spec.project, &job.spec.session)
            .as_ref()
            .ok()
            != Some(&job.spec.dest)
        {
            self.finish(&job, "failed", json!({"reason":"binding_changed"}))?;
            return Ok(None);
        }
        let event = json!({"kind":"dispatch"});
        self.publish(
            &job.id,
            epoch,
            "running",
            &event,
            std::slice::from_ref(&event),
        )?;
        Ok(Some(job))
    }
    fn finish(&self, job: &Job, state: &str, snapshot: Value) -> Result<()> {
        self.publish(
            &job.id,
            job.epoch,
            state,
            &snapshot,
            &[json!({"kind":"terminal","state":state})],
        )
    }
}

impl Catalog {
    // Scheduling changes are not membership edits. Keep the catalog revision
    // stable while authenticating the scheduling index with the same header.
    fn update<T>(&self, f: impl FnOnce(&Context<'_>) -> Result<T>) -> Result<T> {
        let Store {
            mut conn,
            vault,
            identity,
        } = Store::open(&self.home, &self.config, false)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (rev, state): (u64, Vec<u8>) =
            tx.query_one("SELECT rev,state FROM catalog", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let aad = storage::header(&tx, rev)?;
        let (saved, profiles, digest): (Identity, Inventory, [u8; 32]) =
            vault.open(&aad, &state)?;
        if saved != identity || digest != storage::snapshot(&tx)? {
            return Err(Error::Protected);
        }
        let ctx = Context {
            db: &tx,
            vault: &vault,
            rev,
            profiles,
            config: &identity.config,
        };
        let result = f(&ctx)?;
        let next = storage::snapshot(&tx)?;
        if next != digest {
            tx.execute(
                "UPDATE catalog SET state=?",
                [vault.seal(&aad, &(&identity, ctx.profiles, next))?],
            )?;
        }
        tx.commit()?;
        Ok(result)
    }
}
