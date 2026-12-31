//! No public start command. Only the owner of the bound coordinator pipe
//! can supply a committed round and call ordinal.
use super::*;
use llxprt_env_primitives::writer::Pin;

#[derive(Serialize, Deserialize)]
pub(super) struct Grant {
    writer: Option<Pin>,
}
impl Grant {
    pub(super) fn environment(&self) -> &'static str {
        if self.writer.is_some() {
            "delegate:blue"
        } else {
            "delegate"
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    name: String,
    instruction: String,
    profile: String,
    resource: String,
}

// Reserve the full 15 minutes and one tool slot even for discussion. Thus
// four outstanding children across the host cost <= 60 minutes and 4 calls.
// Never replenish a parent's allowance when an individual child settles.
const CHILD_MS: u64 = 900_000;
const SLOTS: usize = 4;
impl Context<'_> {
    pub(super) fn grant(
        &self,
        tools: &str,
        project: &str,
        session: &str,
        dest: &Destination,
    ) -> Result<Option<Grant>> {
        if !matches!(tools, "delegate" | "delegate:blue") {
            return Ok(None);
        }
        self.require_coordinator(project, session)?;
        let writer = if tools == "delegate:blue" {
            let pin = self.blue(dest)?;
            self.pin_writer(project, session, &pin)?;
            Some(pin)
        } else {
            None
        };
        Ok(Some(Grant { writer }))
    }
    fn blue(&self, dest: &Destination) -> Result<Pin> {
        resources::RequestClass::freeze(self.home, &dest.workspace.path, "writer:blue")
            .and_then(|r| r.pin)
            .ok_or(Error::Invalid)
    }
    // Also expose committed IDs if the owner dies before the reply reaches
    // the coordinator journal. Reconnection never needs a model call.
    pub(super) fn children(&self, parent: &str, view: &mut Value) -> Result<()> {
        if !self.db.table_exists(None, "delegation")? {
            return Ok(());
        }
        let mut query = self.db.prepare(
            "SELECT r.id,r.session FROM delegation d JOIN run r ON r.id=d.child
             WHERE d.parent=? ORDER BY r.id LIMIT 5",
        )?;
        let children = query
            .query_map([parent], |row| {
                Ok(json!({"run":row.get::<_,String>(0)?,"session":row.get::<_,String>(1)?}))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if children.len() > SLOTS {
            return Err(Error::Protected);
        }
        if !children.is_empty() {
            view["children"] = Value::Array(children);
        }
        Ok(())
    }
    fn budget(&self, job: &Job) -> Result<()> {
        self.db.execute_batch("CREATE TABLE IF NOT EXISTS delegation (
           parent TEXT NOT NULL REFERENCES run(id),child TEXT PRIMARY KEY REFERENCES run(id)) STRICT;")?;
        let (batch, active): (usize, usize) = self.db.query_one(
            "SELECT count(*) FILTER(WHERE d.parent=?),count(*) FILTER(WHERE r.state IN ('queued','running'))
             FROM delegation d JOIN run r ON d.child=r.id",
            [&job.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if batch >= SLOTS || active >= SLOTS {
            return Err(Error::Capacity);
        }
        Ok(())
    }
    fn register_child(&mut self, job: &Job, start: Start) -> Result<Value> {
        let s = &job.spec;
        let grant = s.delegation.as_ref().ok_or(Error::Coordinator)?;
        self.require_coordinator(&s.project, &s.session)?;
        if self.destination(&s.project, &s.session)? != s.dest
            || self.poll(job, &[], 0, false)?.0
            || Instant::now() >= job.deadline
        {
            return Err(Error::Stale);
        }
        if start.profile != "same"
            || start.instruction.trim().is_empty()
            || start.instruction.len() > 8192
        {
            return Err(Error::Invalid);
        }
        let tools = match start.resource.as_str() {
            "discussion" => "none",
            "gpu-test" => "gpu-test",
            "writer" if grant.writer.is_some() => "writer:blue",
            _ => return Err(Error::Invalid),
        };
        self.budget(job)?;
        let session = fresh("session")?;
        let register = Command::Register {
            project: s.project.clone(),
            session: Some(session.clone()),
            name: start.name,
            profile: Some(s.dest.profile.clone()),
            launch: None,
        };
        register.validate()?;
        self.apply(register)?;
        let mut result = self.submit(
            tools,
            s.project.clone(),
            session,
            start.instruction,
            CHILD_MS,
            None,
        )?;
        let id = result["run"].as_str().ok_or(Error::Protected)?;
        if tools == "writer:blue" {
            // Compare what was actually sealed, not a second inventory read.
            let data: Vec<u8> =
                self.db
                    .query_one("SELECT spec FROM run WHERE id=?", [id], |r| r.get(0))?;
            let child: Spec = self.vault.open(&format!("spec:1:{id}"), &data)?;
            if child.resource.and_then(|r| r.pin) != grant.writer {
                return Err(Error::Stale);
            }
        }
        self.db
            .execute("INSERT INTO delegation VALUES(?,?)", params![job.id, id])?;
        result["ok"] = json!(true);
        Ok(result)
    }
    pub(super) fn start(&mut self, job: &Job, frame: &Value) -> Result<Value> {
        let start: Start = serde_json::from_str(frame["args"].as_str().ok_or(Error::Invalid)?)?;
        let token = self.vault.digest(&serde_json::to_vec(&(
            "session.start",
            &job.id,
            &frame["round"],
            &frame["ordinal"],
        ))?);
        let fingerprint = self.vault.digest(&serde_json::to_vec(&start)?);
        let aad = format!("receipt:1:{token:?}");
        if let Some(blob) = self
            .db
            .query_row("SELECT value FROM receipt WHERE token=?", [&token], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .optional()?
        {
            let (prior, result): (Vec<u8>, Value) = self.vault.open(&aad, &blob)?;
            return if prior == fingerprint {
                Ok(result)
            } else {
                Err(Error::Conflict)
            };
        }
        let reserved = frame["receipt_bytes"].as_u64().ok_or(Error::Invalid)?;
        let result = self.register_child(job, start)?;
        // Roll back the whole registration if the encoded schema ever outgrows
        // the worker's reservation. Existing receipts above are never replayed.
        if serde_json::to_vec(&result)?.len() as u64 > reserved {
            return Err(Error::Capacity);
        }
        self.db.execute(
            "INSERT INTO receipt VALUES(?,?)",
            params![token, self.vault.seal(&aad, &(fingerprint, &result))?],
        )?;
        self.rev += 1;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(cat: &Catalog, v: Value) -> Result<Value> {
        cat.transaction(Request::parse(&serde_json::to_vec(&v)?)?)
    }
    fn lead(cat: &Catalog, name: &str) -> Result<Job> {
        let p = request(
            cat,
            json!({"v":1,"op":"project.create","key":name,"workspace":cat.home,"name":name,"profile":"trial"}),
        )?;
        request(
            cat,
            json!({"v":1,"op":"session.submit","key":format!("submit-{name}"),"session":p["session"],"project":p["project"],"prompt":"delegate","tools":"delegate"}),
        )?;
        cat.update(|c| Ok(c.claim(c.epoch()?, "")?.unwrap()))
    }
    fn fixture() -> Result<(tempfile::TempDir, Catalog)> {
        let tmp = tempfile::tempdir_in(".")?;
        let cat = Catalog::fixture(tmp.path().canonicalize()?);
        request(
            &cat,
            json!({"v":1,"op":"profiles.set","expected_rev":0,"key":"profiles","profiles":{"trial":"1"}}),
        )?;
        Ok((tmp, cat))
    }
    fn frame(round: u64, ordinal: u64) -> Value {
        json!({"round":round,"ordinal":ordinal,"receipt_bytes":198,"args":json!({"profile":"same","instruction":"task","resource":"discussion","name":"audit"}).to_string()})
    }
    #[test]
    fn replay_before_budget_across_projects() -> Result<()> {
        let (_tmp, cat) = fixture()?;
        let a = lead(&cat, "a")?;
        let b = lead(&cat, "b")?;
        let mut short = frame(1, 0);
        short["receipt_bytes"] = json!(197);
        assert!(matches!(
            cat.owner_update(|c| c.start(&a, &short)),
            Err(Error::Capacity)
        ));
        let first = cat.owner_update(|c| c.start(&a, &frame(1, 0)))?;
        for i in 1..4 {
            let other = cat.owner_update(|c| c.start(&a, &frame(1, i)))?;
            assert_ne!(first["run"], other["run"]);
        }
        let before = cat.update(|c| Ok(c.rev))?;
        let restarted = Catalog::fixture(cat.home.clone());
        assert_eq!(
            first,
            restarted.owner_update(|c| c.start(&a, &frame(1, 0)))?
        );
        let mut changed = frame(1, 0);
        changed["args"] = json!(changed["args"].as_str().unwrap().replace("audit", "review"));
        assert!(matches!(
            cat.owner_update(|c| c.start(&a, &changed)),
            Err(Error::Conflict)
        ));
        assert!(matches!(
            cat.owner_update(|c| c.start(&b, &frame(1, 0))),
            Err(Error::Capacity)
        ));
        cat.update(|c| {
            assert_eq!(c.rev, before);
            assert_eq!(
                c.observe(&a.id, None)?["children"]
                    .as_array()
                    .unwrap()
                    .len(),
                4
            );
            let child = c.claim(c.epoch()?, "")?.unwrap();
            assert!(child.spec.delegation.is_none());
            assert_eq!(child.spec.wall_ms, CHILD_MS);
            assert!(matches!(
                c.start(&child, &frame(1, 0)),
                Err(Error::Coordinator)
            ));
            c.finish(&child, "failed", json!({"reason":"test"}))
        })?;
        assert!(matches!(
            cat.owner_update(|c| c.start(&a, &frame(2, 0))),
            Err(Error::Capacity)
        ));
        cat.owner_update(|c| c.start(&b, &frame(1, 0)))?;
        cat.update(|c| c.finish(&a, "succeeded", json!({})))?;
        assert_eq!(first, cat.update(|c| c.start(&a, &frame(1, 0)))?);
        Ok(())
    }
    #[test]
    fn reject_unbound_arguments_and_expiry() -> Result<()> {
        let (_tmp, cat) = fixture()?;
        let mut a = lead(&cat, "a")?;
        let mut f = frame(1, 0);
        for field in [
            "project",
            "session",
            "path",
            "cwd",
            "flags",
            "credential",
            "run",
            "ordinal",
            "grant",
            "tools",
            "profile",
            "resource",
        ] {
            let mut arg: Value = serde_json::from_str(frame(1, 0)["args"].as_str().unwrap())?;
            arg[field] = json!("delegate");
            f["args"] = json!(arg.to_string());
            assert!(
                matches!(cat.owner_update(|c| c.start(&a, &f)), Err(Error::Invalid)),
                "{field}"
            );
        }
        a.deadline = Instant::now();
        assert!(matches!(
            cat.owner_update(|c| c.start(&a, &frame(1, 0))),
            Err(Error::Stale)
        ));
        cat.update(|c| {
            assert_eq!(c.rev, 3);
            assert_eq!(
                c.db.query_one("SELECT count(*) FROM member", [], |r| r.get::<_, usize>(0))?,
                1
            );
            Ok(())
        })
    }
}
