//! Durable per-session chains. Only a verified predecessor supplies a new cursor.
use super::*;
use std::time::{Duration, Instant, SystemTime};
use storage::Directory;
mod controls;
mod delegation;
mod owner;
mod resources;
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
    #[serde(default)]
    delegation: Option<delegation::Grant>,
    #[serde(default)]
    resource: Option<resources::RequestClass>,
    project: String,
    session: String,
    dest: Destination,
    prompt: String,
    wall_ms: u64,
    #[serde(default)] // R3 only recorded the execution cap.
    expires: Option<SystemTime>,
    head: Value,
    history: Value,
}
// R3 authenticated the logical head but not the native generation file.
// Never fill in missing identity from whatever now occupies the path.
fn pinned_file(head: &Value) -> bool {
    matches!(head["file"].as_array().map(Vec::as_slice), Some([dev, ino]) if dev.is_u64() && ino.is_u64())
}
struct Job {
    reservation: Option<llxprt_env_primitives::writer::Reservation>,
    id: String,
    epoch: u64,
    config_identity: (u64, u64),
    deadline: std::time::Instant,
    spec: Spec,
}

impl Context<'_> {
    fn check_queue(&self, session: &str, prompt: &str, predecessor: Option<&str>) -> Result<()> {
        let tail: Option<String> = self
            .db
            .query_row(
                // A client may reconnect only after the last attempt failed. Allow
                // linking that tail explicitly; eligibility still requires resume.
                "SELECT id FROM (SELECT id,state FROM run WHERE session=?1
                 ORDER BY rowid DESC LIMIT 1) WHERE (?2 AND state!='succeeded') OR EXISTS
                 (SELECT 1 FROM run WHERE session=?1 AND state IN ('queued','running'))",
                params![session, predecessor.is_some()],
                |r| r.get(0),
            )
            .optional()?;
        if predecessor != tail.as_deref() {
            return Err(if predecessor.is_some() {
                Error::Stale
            } else {
                Error::Active
            });
        }
        let (waiting, size): (usize, usize) = self.db.query_one(
            "SELECT count(*),coalesce(sum(bytes),0) FROM run WHERE session=? AND state='queued'",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if waiting >= 8 || size + prompt.len() > 2 * 1024 * 1024 {
            return Err(Error::Capacity);
        }
        let (count, bytes): (usize, usize) = self.db.query_one(
            "SELECT count(*),coalesce(sum(bytes),0) FROM run WHERE state='queued'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if count >= 32 || bytes + prompt.len() > 8 * 1024 * 1024 {
            return Err(Error::Capacity);
        }
        Ok(())
    }
    pub(super) fn submit(
        &self,
        tools: &str,
        project: String,
        session: String,
        prompt: String,
        wall_ms: u64,
        predecessor: Option<String>,
    ) -> Result<Value> {
        self.extend_runtime()?;
        let dest = self.destination(&project, &session)?;
        self.check_queue(&session, &prompt, predecessor.as_deref())?;
        // Only a previous verified managed completion supplies a parent. Never
        // silently adopt an unrelated journal just because its session ID matches.
        let previous=self.db.query_row(
            "SELECT id FROM run WHERE session=? AND state='succeeded' ORDER BY rowid DESC LIMIT 1",
            [&session],|r|r.get::<_,String>(0),
        ).optional()?;
        let prior = match previous {
            Some(id) => {
                let snapshot = self.observe(&id, None)?["snapshot"].clone();
                if !pinned_file(&snapshot["head"]) {
                    return Err(Error::UnverifiedCursor);
                }
                snapshot
            }
            None => Value::Null,
        };
        let id = fresh("run")?;
        let delegation = self.grant(tools, &project, &session, &dest)?;
        let resource = if delegation.is_some() {
            None
        } else {
            resources::RequestClass::freeze(self.home, &dest.workspace.path, tools)
        };
        if let Some(pin) = resource.as_ref().and_then(|r| r.pin.as_ref()) {
            self.pin_writer(&project, &session, pin)?;
        }
        let spec = Spec {
            delegation,
            resource,
            project,
            session,
            dest,
            prompt,
            wall_ms,
            expires: Some(SystemTime::now() + Duration::from_millis(wall_ms)),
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
        self.db.execute(
            "INSERT INTO queue(run,parent) VALUES(?,?)",
            params![id, predecessor],
        )?;
        Ok(
            json!({"predecessor":predecessor,"run":id,"session":spec.session,"project":spec.project,"state":"queued"}),
        )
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
        if self.db.table_exists(None, "queue")? {
            self.decorate(id, &mut view)?;
            self.children(id, &mut view)?;
        }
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
             WHERE r.id IN eligible ORDER BY m.project<=?,m.project,r.rowid LIMIT 1",
        )?;
        let Some((id, data)) = stmt
            .query_row([last], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })
            .optional()?
        else {
            return Ok(None);
        };
        let mut spec: Spec = self.vault.open(&format!("spec:1:{id}"), &data)?;
        if let Some(parent) = self
            .db
            .query_row(
                "SELECT parent FROM queue WHERE run=? AND resumed=0",
                [&id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
        {
            let v = self.observe(&parent, None)?;
            if v["state"] != "succeeded" || v["session"] != spec.session {
                return Err(Error::Protected);
            }
            spec.head = v["snapshot"]["head"].clone();
            spec.history = v["snapshot"]["history"].clone();
        }
        // Waiting and explicit resume never replenish a frozen budget. Cap
        // the monotonic execution timer even if the wall clock moved back.
        let cap = Duration::from_millis(spec.wall_ms);
        let remaining = spec.expires.map_or(cap, |end| {
            end.duration_since(SystemTime::now())
                .unwrap_or_default()
                .min(cap)
        });
        let deadline = Instant::now() + remaining;
        let claimed = self.db.execute(
            "UPDATE run SET state='running',epoch=? WHERE id=? AND session=?
             AND state='queued' AND ?=(SELECT epoch FROM runtime)",
            params![epoch, id, spec.session, epoch],
        )?;
        if claimed != 1 {
            return Err(Error::Protected);
        }
        let job = Job {
            reservation: None,
            id,
            epoch,
            deadline,
            config_identity: (self.config.dev, self.config.ino),
            spec,
        };
        // An R3 continuation can also be queued at upgrade, bypassing submit.
        if !job.spec.head.is_null() && !pinned_file(&job.spec.head) {
            self.finish(&job, "failed", json!({"reason":"unverified_cursor"}))?;
            return Ok(None);
        }
        if Instant::now() >= deadline {
            self.finish(&job, "failed", json!({"reason":"deadline"}))?;
            return Ok(None);
        }
        if self
            .destination(&job.spec.project, &job.spec.session)
            .as_ref()
            .ok()
            != Some(&job.spec.dest)
        {
            self.finish(&job, "failed", json!({"reason":"binding_changed"}))?;
            return Ok(None);
        }
        let event = json!({"kind":"claim"});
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
        self.settle_controls(&job.id)?;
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
    // Fail the entire owner closed on loss of critical storage. In particular,
    // a transient outage must not let another scoped worker continue to run
    // while the admission thread returns and waits for it to join.
    fn owner_update<T>(&self, f: impl FnOnce(&mut Context<'_>) -> Result<T>) -> Result<T> {
        use std::sync::atomic::Ordering;
        if self.owner_fault.load(Ordering::Acquire) {
            return Err(Error::Unavailable);
        }
        let result = self.update(|c| {
            if self.owner_fault.load(Ordering::Acquire) {
                return Err(Error::Unavailable);
            }
            f(c)
        });
        if matches!(
            result,
            Err(Error::Unavailable | Error::Protected | Error::Identity | Error::Format)
        ) {
            self.owner_fault.store(true, Ordering::Release);
        }
        result
    }
    // Only membership edits with a new receipt advance ctx.rev. Authenticate
    // both the scheduling index and any new members under the same header.
    fn update<T>(&self, f: impl FnOnce(&mut Context<'_>) -> Result<T>) -> Result<T> {
        let Store {
            mut conn,
            vault,
            identity,
        } = Store::open(&self.home, &self.config, false)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut ctx, digest) = Self::verified_context(&tx, &vault, &identity, true)?;
        let result = f(&mut ctx)?;
        let next = storage::snapshot(&tx)?;
        if next != digest {
            let aad = storage::header(&tx, ctx.rev)?;
            tx.execute(
                "UPDATE catalog SET rev=?,state=?",
                params![ctx.rev, vault.seal(&aad, &(&identity, ctx.profiles, next))?],
            )?;
        }
        tx.commit()?;
        Ok(result)
    }
}

#[test]
fn r4_unverified_r3_cursor_refused_before_admission() -> Result<()> {
    let tmp = tempfile::tempdir_in(".")?;
    let home = tmp.path().canonicalize()?;
    let catalog = Catalog::fixture(home.clone());
    let request = |v: Value| catalog.transaction(Request::parse(&serde_json::to_vec(&v)?)?);
    request(
        json!({"v":1,"op":"profiles.set","expected_rev":0,"key":"profiles","profiles":{"trial":"1"}}),
    )?;
    let p = request(
        json!({"v":1,"op":"project.create","key":"create","workspace":home,"name":"legacy","profile":"trial"}),
    )?;
    let mut q = json!({"v":1,"op":"session.submit","key":"first","session":p["session"],"project":p["project"],"prompt":"first","tools":"none"});
    let run = request(q.clone())?;
    // Seal the R3 success shape without manufacturing a generation file pin.
    let head =
        json!({"generation":0,"identity":vec![1;32],"journal":"journal","next_branch":2,"tip":1});
    catalog.update(|c| {
        let job = c.claim(c.epoch()?, "")?.unwrap();
        let snapshot = json!({
            "head":head,"history":{"gap":true},"branch":"b1","turn":1,
            "attempt":1,"summary":"ok","truncated":false
        });
        c.finish(&job, "succeeded", snapshot)
    })?;
    q["key"] = json!("next");
    assert!(matches!(request(q), Err(Error::UnverifiedCursor)));
    let view = request(json!({"v":1,"op":"run.get","run":run["run"]}))?;
    assert_eq!(view["snapshot"]["head"], head);
    Ok(())
}
