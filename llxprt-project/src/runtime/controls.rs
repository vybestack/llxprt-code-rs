//! Protected FIFO. No control survives its attempt as runnable input.
use super::*;
#[derive(Serialize, Deserialize)]
struct Nudge {
    id: String,
    text: String,
    status: String,
}
impl Nudge {
    fn ack(&mut self, status: &str) -> Result<()> {
        self.status = match (self.status.as_str(), status) {
            ("forwarding", "received") => "received",
            ("received", "incorporated") => "incorporated",
            ("incorporated", "sent") => {
                self.text.clear();
                "sent"
            }
            ("forwarding", "unsupported" | "full")
            | ("forwarding" | "received" | "incorporated", "too_late") => "unsent",
            ("forwarding" | "received" | "incorporated", "unknown") => "unknown",
            // An already seen ID is not new delivery evidence. Only journal
            // reconciliation can resolve uncertainty after a terminal ACK.
            (_, "duplicate")
            | ("received" | "incorporated", "received")
            | ("incorporated", "incorporated")
            | (
                "sent" | "unsent" | "unknown",
                "received" | "incorporated" | "sent" | "too_late" | "unsupported" | "full"
                | "unknown",
            ) => return Ok(()),
            _ => return Err(Error::Protected),
        }
        .into();
        Ok(())
    }
}
impl Context<'_> {
    pub(super) fn extend_runtime(&self) -> Result<()> {
        if !self.db.table_exists(None, "queue")? {
            self.db.execute_batch(include_str!("schema.sql"))?;
            // Replace R3's single outstanding submission index under the same write lock.
            self.db.execute_batch(
                "DROP INDEX IF EXISTS one_writer; INSERT INTO queue(run) SELECT id FROM run;",
            )?;
        }
        Ok(())
    }
    fn inputs(&self, id: &str) -> Result<Vec<Nudge>> {
        let body: Vec<u8> =
            self.db
                .query_one("SELECT controls FROM queue WHERE run=?", [id], |r| r.get(0))?;
        if body.is_empty() {
            return Ok(vec![]);
        }
        self.vault.open(&format!("controls:1:{id}"), &body)
    }
    // Fetch one definitively unsent draft, never an unbounded array of text.
    pub(crate) fn draft(&self, run: &str, id: &str) -> Result<Value> {
        let view = self.observe(run, None)?;
        if view["state"] == "running" {
            return Err(Error::Active);
        }
        let item = self
            .inputs(run)?
            .into_iter()
            .find(|i| i.id == id && i.status == "unsent")
            .ok_or(Error::Missing)?;
        Ok(json!({"run":run,"id":id,"status":"unsent","text":item.text}))
    }
    fn save(&self, id: &str, items: &[Nudge]) -> Result<()> {
        self.db.execute(
            "UPDATE queue SET controls=? WHERE run=?",
            params![self.vault.seal(&format!("controls:1:{id}"), &items)?, id],
        )?;
        Ok(())
    }
    pub(super) fn decorate(&self, id: &str, v: &mut Value) -> Result<()> {
        let (parent, resumed, cancel, state): (Option<String>, bool, bool, Option<String>) =
            self.db.query_one(
                "SELECT parent,resumed,cancel,p.state FROM queue q
             LEFT JOIN run p ON p.id=q.parent WHERE q.run=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        v["predecessor"] = json!(parent);
        v["cancel_requested"] = json!(cancel);
        if v["state"] == "queued"
            && !resumed
            && let Some(state) = state
            && state != "succeeded"
        {
            v["snapshot"] = json!({"waiting":"predecessor"});
            if !matches!(state.as_str(), "running" | "queued") {
                v["state"] = json!("paused");
            }
        }
        if cancel && v["state"] == "failed" && v["snapshot"]["reason"] == "cancelled" {
            v["state"] = json!("cancelled");
        }
        v["controls"] = Value::Array(
            self.inputs(id)?
                .iter()
                .map(|i| json!({"id":i.id,"status":i.status}))
                .collect(),
        );
        Ok(())
    }
    pub(super) fn reconcile(
        &self,
        id: &str,
        body: &mut Value,
        evidence: Option<&Value>,
    ) -> Result<()> {
        let Some(data) = evidence else { return Ok(()) };
        if body["head"].is_null() {
            body["recovered_head"] = data["head"].clone();
            if data["history"].to_string().len() <= 16384 {
                body["recovered_history"] = data["history"].clone();
            }
        }
        let mut items = self.inputs(id)?;
        if let Some(rows) = data["deliveries"].as_array() {
            for item in &mut items {
                if let Some(row) = rows.iter().find(|row| row["id"] == item.id) {
                    match row["status"].as_str() {
                        Some("sent") => {
                            item.status = "sent".into();
                            item.text.clear();
                        }
                        Some("unsent") if item.status != "sent" => item.status = "unsent".into(),
                        _ => (),
                    }
                } else if item.status == "forwarding"
                    && body["head"].is_object()
                    && body["head"] == data["head"]
                {
                    // Finalization can close the inbox during a pipe write. Only a
                    // confirmed final and complete ledger at that same cursor
                    // prove an unacknowledged ID was never incorporated.
                    item.status = "unsent".into();
                }
            }
            if !items.is_empty() {
                self.save(id, &items)?;
            }
        }
        Ok(())
    }
    pub(super) fn settle_controls(&self, id: &str) -> Result<()> {
        let mut items = self.inputs(id)?;
        for item in &mut items {
            if matches!(
                item.status.as_str(),
                "pending" | "forwarding" | "received" | "incorporated"
            ) {
                item.status = if item.status == "pending" {
                    "unsent"
                } else {
                    "unknown"
                }
                .into();
            }
        }
        if !items.is_empty() {
            self.save(id, &items)?
        }
        Ok(())
    }
    pub(crate) fn control(&self, id: &str, epoch: u64, text: Option<String>) -> Result<Value> {
        self.extend_runtime()?;
        let v = self.observe(id, None)?;
        if v["epoch"] != epoch {
            return Err(Error::Stale);
        }
        if let Some(text) = text {
            if v["state"] != "running"
                || v["cancel_requested"] == true
                || v["snapshot"]["nudges"] != true
            {
                return Err(Error::Invalid);
            }
            let mut items = self.inputs(id)?;
            if items.len() >= 8 {
                return Err(Error::Capacity);
            }
            let key = fresh("n")?;
            let receipt = json!({"run":id,"epoch":epoch,"id":key,"status":"pending"});
            items.push(Nudge {
                id: key,
                text,
                status: "pending".into(),
            });
            self.save(id, &items)?;
            return Ok(receipt);
        }
        let mut state = v["state"].as_str().ok_or(Error::Protected)?;
        if matches!(state, "running" | "queued" | "paused") {
            self.db
                .execute("UPDATE queue SET cancel=1 WHERE run=?", [id])?;
            if state != "running" {
                self.db.execute(
                    "UPDATE run SET state='failed',snapshot=? WHERE id=?",
                    params![
                        self.vault.seal(
                            &format!("snapshot:1:{id}:0"),
                            &json!({"reason":"cancelled"})
                        )?,
                        id
                    ],
                )?;
                state = "cancelled";
            } else {
                state = "stopping"
            }
        }
        Ok(json!({"run":id,"epoch":epoch,"state":state}))
    }
    // A cancelled waiting item never acquired a cursor. Walk only the frozen
    // chain, not the current native head or an unrelated run in the session.
    fn resume_cursor(&self, spec: &mut Spec, parent: &str) -> Result<bool> {
        let mut id = parent.to_owned();
        loop {
            let v = self.observe(&id, None)?;
            if v["session"] != spec.session {
                return Err(Error::Protected);
            }
            let snapshot = &v["snapshot"];
            if v["state"] == "succeeded" {
                spec.head = snapshot["head"].clone();
                spec.history = snapshot["history"].clone();
                return Ok(true);
            }
            if snapshot["recovered_head"].is_object() {
                spec.head = snapshot["recovered_head"].clone();
                spec.history = snapshot["recovered_history"].clone();
                return Ok(true);
            }
            let Some(previous) = v["predecessor"].as_str() else {
                return Ok(false);
            };
            id = previous.to_owned();
        }
    }
    pub(crate) fn resume(&self, id: &str, parent: &str) -> Result<Value> {
        let v = self.observe(id, None)?;
        if v["state"] != "paused" || v["predecessor"] != parent {
            return Err(Error::Stale);
        }
        if self
            .db
            .prepare(
                "SELECT 1 FROM run r JOIN run w ON w.session=r.session
             WHERE r.id=? AND w.rowid<r.rowid AND w.state IN ('queued','running')",
            )?
            .exists([id])?
        {
            return Err(Error::Active);
        }
        let data: Vec<u8> = self
            .db
            .query_one("SELECT spec FROM run WHERE id=?", [id], |r| r.get(0))?;
        let mut spec: Spec = self.vault.open(&format!("spec:1:{id}"), &data)?;
        if spec.dest != self.destination(&spec.project, &spec.session)? {
            return Err(Error::Stale);
        }
        if self.resume_cursor(&mut spec, parent)? {
            self.db.execute(
                "UPDATE run SET spec=? WHERE id=?",
                params![self.vault.seal(&format!("spec:1:{id}"), &spec)?, id],
            )?;
        }
        self.db
            .execute("UPDATE queue SET resumed=1 WHERE run=?", [id])?;
        Ok(json!({"run":id,"state":"queued"}))
    }
    pub(super) fn poll(
        &self,
        job: &Job,
        acks: &[Value],
        sent: usize,
        ready: bool,
    ) -> Result<(bool, Option<Value>)> {
        let cancel:bool=self.db.query_one(
            "SELECT cancel FROM queue q JOIN run r ON r.id=q.run
             WHERE r.id=? AND r.state='running' AND r.epoch=? AND r.epoch=(SELECT epoch FROM runtime)",
            params![job.id,job.epoch],|r|r.get(0),
        )?;
        let mut items = self.inputs(&job.id)?;
        for ack in acks {
            let item = items
                .iter_mut()
                .take(sent)
                .find(|i| ack["id"] == i.id)
                .ok_or(Error::Protected)?;
            item.ack(ack["status"].as_str().ok_or(Error::Protected)?)?;
        }
        // Commit the possible handoff *before* touching the pipe. If the owner
        // dies, only untouched pending rows are definitively unsent.
        let frame = if ready && !cancel {
            items.get_mut(sent).map(|item| {
                item.status = "forwarding".into();
                json!({"id":item.id,"nudge":item.text})
            })
        } else {
            None
        };
        if !acks.is_empty() || frame.is_some() {
            self.save(&job.id, &items)?;
        }
        Ok((cancel, frame))
    }
}
