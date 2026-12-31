use super::*;
use storage::Directory;

// An alias that disappears or changes must not silently rebind on restoration.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub(super) struct ProfileRevision {
    revision: String,
    since: u64,
}
pub(super) type Inventory = BTreeMap<String, ProfileRevision>;

pub(super) struct Context<'a> {
    pub home: &'a std::path::Path,
    pub db: &'a Connection,
    pub vault: &'a Vault,
    pub config: &'a Directory,
    pub profiles: Inventory,
    pub rev: u64,
}
#[derive(Serialize, Deserialize)]
struct Project {
    name: String,
    workspace: Directory,
    defaults: Defaults,
}
#[derive(Serialize, Deserialize)]
struct Member {
    #[serde(default)]
    writer: Option<llxprt_env_primitives::writer::Pin>,
    name: String,
    profile: Option<String>,
    revision: Option<ProfileRevision>,
}

pub(super) fn reference(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
}
fn alias(s: &str) -> bool {
    reference(s) && !s.contains(['.', ':'])
}
fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
pub(super) fn fresh(prefix: &str) -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| Error::Unavailable)?;
    Ok(format!("{prefix}-{:032x}", u128::from_le_bytes(bytes)))
}
impl Command {
    fn valid_runtime(&self) -> bool {
        match self {
            Submit {
                tools,
                prompt,
                wall_ms,
                predecessor,
                project,
                session,
            } => {
                identifier(project)
                    && predecessor.as_deref().is_none_or(identifier)
                    && identifier(session)
                    && (matches!(
                        tools.as_str(),
                        "none" | "gpu-test" | "delegate" | "delegate:blue"
                    ) || tools.strip_prefix("writer:").is_some_and(identifier))
                    && !prompt.trim().is_empty()
                    && prompt.len() <= 512 * 1024
                    && (1..=900000).contains(&wall_ms.unwrap_or(900000))
            }
            Nudge { run, epoch, text } => {
                identifier(run) && *epoch > 0 && !text.trim().is_empty() && text.len() <= 8192
            }
            Cancel { run, .. } => identifier(run),
            Resume { run, predecessor } => identifier(run) && identifier(predecessor),
            Run { run, control } => identifier(run) && control.as_deref().is_none_or(identifier),
            Events { run, .. } => identifier(run),
            _ => true,
        }
    }
    pub(super) fn validate(&self) -> Result<()> {
        let refs = |names: &[&Option<String>]| names.iter().all(|s| s.as_deref().is_none_or(alias));
        let label =
            |s: &str| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
        let page = |limit: Option<usize>, search: &Option<String>| {
            (1..=100).contains(&limit.unwrap_or(50))
                && search.as_ref().is_none_or(|s| s.len() <= 256)
        };
        let valid = match self {
            Create {
                name,
                session,
                profile,
                launch,
                defaults,
                workspace,
            } => {
                workspace.is_absolute()
                    && label(name)
                    && session.as_deref().is_none_or(identifier)
                    && refs(&[profile, launch, &defaults.project, &defaults.coordinator])
            }
            Register {
                name,
                session,
                profile,
                launch,
                ..
            } => {
                label(name) && session.as_deref().is_none_or(identifier) && refs(&[profile, launch])
            }
            SetDefaults { defaults, .. } => refs(&[&defaults.project, &defaults.coordinator]),
            Bind { profile, .. } => refs(&[profile]),
            SetProfiles { profiles } => {
                profiles.len() <= 512 && profiles.iter().all(|(k, v)| alias(k) && reference(v))
            }
            Projects { limit, search, .. } | Sessions { limit, search, .. } => page(*limit, search),
            _ => self.valid_runtime(),
        };
        if !valid {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
impl Member {
    fn new(name: String, profile: Option<String>, profiles: &Inventory) -> Self {
        let revision = profile.as_ref().and_then(|p| profiles.get(p)).cloned();
        Self {
            writer: None,
            name,
            profile,
            revision,
        }
    }
    fn view(
        &self,
        id: &str,
        project: &str,
        coordinator: &str,
        archived: bool,
        profiles: &Inventory,
    ) -> Value {
        let status = match (&self.profile, &self.revision) {
            (Some(p), Some(rev)) if profiles.get(p) == Some(rev) => "bound",
            (_, Some(_)) => "stale",
            _ => "unbound",
        };
        json!({
          "session":id, "project":project, "name":self.name,
          "coordinator":coordinator==id, "archived":archived,
          "profile":self.profile, "revision":self.revision.as_ref().map(|v| &v.revision), "binding":status
        })
    }
}
impl Context<'_> {
    fn project(&self, id: &str) -> Result<(usize, String, Project)> {
        let (rank, coord, data): (usize, String, Vec<u8>) = self
            .db
            .query_row(
                "SELECT rank,coordinator,config FROM project WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let p: Project = self
            .vault
            .open(&format!("project:1:{id}:{rank}:{coord}"), &data)?;
        p.workspace.verify()?;
        if self.member(id, &coord)?.0 {
            return Err(Error::Protected);
        }
        Ok((rank, coord, p))
    }
    fn save_project(&self, id: &str, rank: usize, coord: &str, p: &Project) -> Result<()> {
        let data = self
            .vault
            .seal(&format!("project:1:{id}:{rank}:{coord}"), p)?;
        self.db.execute(
            "INSERT INTO project VALUES(?,?,?,?) ON CONFLICT(id) DO UPDATE SET
             rank=excluded.rank, coordinator=excluded.coordinator, config=excluded.config",
            params![id, rank, coord, data],
        )?;
        Ok(())
    }
    fn member(&self, project: &str, id: &str) -> Result<(bool, Member)> {
        let (archived, data): (bool, Vec<u8>) = self
            .db
            .query_row(
                "SELECT archived,binding FROM member WHERE project=? AND id=?",
                [project, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        Ok((
            archived,
            self.vault
                .open(&format!("member:1:{project}:{id}:{archived}"), &data)?,
        ))
    }
    pub(super) fn pin_writer(
        &self,
        project: &str,
        id: &str,
        pin: &llxprt_env_primitives::writer::Pin,
    ) -> Result<()> {
        let (archived, mut member) = self.member(project, id)?;
        if let Some(bound) = member.writer {
            return if bound == *pin {
                Ok(())
            } else {
                Err(Error::Identity)
            };
        }
        member.writer = Some(pin.clone());
        self.save_member(project, id, archived, &member, false)
    }
    fn save_member(
        &self,
        project: &str,
        id: &str,
        archived: bool,
        m: &Member,
        new: bool,
    ) -> Result<()> {
        let data = self
            .vault
            .seal(&format!("member:1:{project}:{id}:{archived}"), m)?;
        if new {
            if self.db.execute(
                "INSERT INTO member VALUES(?,?,?,?) ON CONFLICT(id) DO NOTHING",
                params![id, project, archived, data],
            )? != 1
            {
                return Err(Error::Membership);
            }
        } else {
            self.db.execute(
                "UPDATE member SET archived=?,binding=? WHERE id=? AND project=?",
                params![archived, data, id, project],
            )?;
        }
        Ok(())
    }
    fn project_view(&self, id: &str) -> Result<Value> {
        let (rank, coord, p) = self.project(id)?;
        Ok(
            json!({"project":id,"name":p.name,"coordinator":coord,"rank":rank,"defaults":p.defaults,"workspace":p.workspace.path}),
        )
    }
    fn move_project(&self, id: &str, target: usize) -> Result<()> {
        let (from, _, _) = self.project(id)?;
        let mut stmt = self
            .db
            .prepare("SELECT id FROM project WHERE rank BETWEEN ? AND ? ORDER BY rank")?;
        let mut ids = stmt
            .query_map(params![from.min(target), from.max(target)], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ids.len() != from.abs_diff(target) + 1 {
            return Err(Error::Invalid);
        }
        if from < target {
            ids.rotate_left(1)
        } else {
            ids.rotate_right(1)
        }
        let rows = ids
            .iter()
            .map(|i| self.project(i))
            .collect::<Result<Vec<_>>>()?;
        // Temporarily vacate the affected unique ranks, then authenticate their new positions.
        self.db.execute(
            "UPDATE project SET rank=-rank-1 WHERE rank BETWEEN ? AND ?",
            params![from.min(target), from.max(target)],
        )?;
        for (index, (pid, (_, coord, p))) in ids.iter().zip(rows).enumerate() {
            self.save_project(pid, from.min(target) + index, &coord, &p)?;
        }
        Ok(())
    }
    fn page(
        &self,
        scope: Option<(&str, Option<bool>)>,
        search: Option<String>,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<Value> {
        let mut stmt;
        let mut rows;
        let skip = offset.unwrap_or(0);
        let size = limit.unwrap_or(50);
        let query = search.unwrap_or_default().to_lowercase();
        let start = if query.is_empty() { skip } else { 0 };
        // Search must scan labels in memory; a plaintext SQL index would leak them.
        let sql_limit = if query.is_empty() {
            (size + 1) as i64
        } else {
            -1
        };
        let mut remaining = skip - start;
        let coord;
        if let Some((project, archived)) = scope {
            coord = self.project(project)?.1;
            stmt = self.db.prepare(
                "SELECT id FROM member WHERE project=?1 AND (?2 IS NULL OR archived=?2)
                 ORDER BY id LIMIT ?4 OFFSET ?3",
            )?;
            rows = stmt.query(params![project, archived, start, sql_limit])?;
        } else {
            coord = String::new();
            stmt = self
                .db
                .prepare("SELECT id FROM project ORDER BY rank LIMIT ?1 OFFSET ?2")?;
            rows = stmt.query(params![sql_limit, start])?;
        }
        let mut items = Vec::new();
        let mut next = None;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let item = if let Some((project, _)) = scope {
                let (a, m) = self.member(project, &id)?;
                m.view(&id, project, &coord, a, &self.profiles)
            } else {
                self.project_view(&id)?
            };
            if !id.to_lowercase().contains(&query)
                && !item["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&query)
            {
                continue;
            }
            if remaining > 0 {
                remaining -= 1;
                continue;
            }
            if items.len() == size {
                next = Some(skip + size);
                break;
            }
            items.push(item);
        }
        let field = if scope.is_some() {
            "sessions"
        } else {
            "projects"
        };
        Ok(json!({(field):items,"next_offset":next}))
    }
    pub fn apply(&mut self, cmd: Command) -> Result<Value> {
        match cmd {
            Resources {} => Ok(llxprt_env_primitives::writer::inventory(
                &self.home.join(".config/llxprt-env"),
            )),
            Submit {
                project,
                session,
                prompt,
                wall_ms,
                predecessor,
                tools,
            } => self.submit(
                &tools,
                project,
                session,
                prompt,
                wall_ms.unwrap_or(900000),
                predecessor,
            ),
            Nudge { run, epoch, text } => self.control(&run, epoch, Some(text)),
            Cancel { run, epoch } => self.control(&run, epoch, None),
            Resume { run, predecessor } => self.resume(&run, &predecessor),
            Run {
                run,
                control: Some(id),
            } => self.draft(&run, &id),
            Run { run, control: None } => self.observe(&run, None),
            Events { run, after_seq } => self.observe(&run, Some(after_seq.unwrap_or(0))),
            catalog => self.apply_catalog(catalog),
        }
    }
    fn apply_catalog(&mut self, cmd: Command) -> Result<Value> {
        match cmd {
            Create {
                name,
                workspace,
                session,
                profile,
                launch,
                defaults,
            } => {
                let project = fresh("project")?;
                let id = session.map_or_else(|| fresh("session"), Ok)?;
                let profile = profile
                    .or_else(|| defaults.coordinator.clone())
                    .or_else(|| defaults.project.clone())
                    .or(launch);
                let member = Member::new(name.clone(), profile, &self.profiles);
                let p = Project {
                    name,
                    workspace: Directory::pin(&workspace).map_err(|_| Error::Identity)?,
                    defaults,
                };
                let rank = self
                    .db
                    .query_row("SELECT count(*) FROM project", [], |r| r.get(0))?;
                self.save_project(&project, rank, &id, &p)?;
                self.save_member(&project, &id, false, &member, true)?;
                Ok(json!({"project":project,"session":id,"rank":rank}))
            }
            Get { project } => self.project_view(&project),
            Projects {
                search,
                offset,
                limit,
            } => self.page(None, search, offset, limit),
            Sessions {
                project,
                archived,
                search,
                offset,
                limit,
            } => self.page(Some((&project, archived)), search, offset, limit),
            Move { project, rank } => {
                self.move_project(&project, rank)?;
                Ok(json!({"project":project,"rank":rank}))
            }
            SetDefaults { project, defaults } => {
                let (rank, coord, mut p) = self.project(&project)?;
                p.defaults = defaults;
                self.save_project(&project, rank, &coord, &p)?;
                Ok(json!({"project":project}))
            }
            SetProfiles { profiles } => {
                self.profiles = profiles
                    .into_iter()
                    .map(|(name, revision)| {
                        let since = self
                            .profiles
                            .get(&name)
                            .filter(|old| old.revision == revision)
                            .map_or(self.rev + 1, |old| old.since);
                        (name, ProfileRevision { revision, since })
                    })
                    .collect();
                Ok(json!({}))
            }
            member => self.apply_member(member),
        }
    }
    fn apply_member(&mut self, cmd: Command) -> Result<Value> {
        match cmd {
            Register {
                project,
                name,
                session,
                profile,
                launch,
            } => {
                let (_, _, p) = self.project(&project)?;
                let id = session.map_or_else(|| fresh("session"), Ok)?;
                let m = Member::new(
                    name,
                    profile.or(p.defaults.project).or(launch),
                    &self.profiles,
                );
                self.save_member(&project, &id, false, &m, true)?;
                Ok(json!({"project":project,"session":id}))
            }
            Session { project, session } => {
                let (_, coord, _) = self.project(&project)?;
                let (a, m) = self.member(&project, &session)?;
                Ok(m.view(&session, &project, &coord, a, &self.profiles))
            }
            Designate { project, session } => {
                let (rank, _, p) = self.project(&project)?;
                if self.member(&project, &session)?.0 {
                    return Err(Error::Coordinator);
                }
                self.save_project(&project, rank, &session, &p)?;
                Ok(json!({"project":project,"session":session}))
            }
            Archive {
                project,
                session,
                archived,
            } => {
                let (_, coord, _) = self.project(&project)?;
                if coord == session && archived {
                    return Err(Error::Coordinator);
                }
                let (_, m) = self.member(&project, &session)?;
                self.save_member(&project, &session, archived, &m, false)?;
                Ok(json!({"project":project,"session":session}))
            }
            Bind {
                project,
                session,
                profile,
            } => {
                self.project(&project)?;
                let (a, m) = self.member(&project, &session)?;
                self.save_member(
                    &project,
                    &session,
                    a,
                    &Member {
                        writer: m.writer,
                        ..Member::new(m.name, profile, &self.profiles)
                    },
                    false,
                )?;
                Ok(json!({"project":project,"session":session}))
            }
            _ => Err(Error::Invalid),
        }
    }
}

impl Context<'_> {
    pub(super) fn require_coordinator(&self, project: &str, session: &str) -> Result<()> {
        if self.project(project)?.1 != session {
            return Err(Error::Coordinator);
        }
        Ok(())
    }
    pub(super) fn destination(&self, project: &str, session: &str) -> Result<runtime::Destination> {
        let (_, _, p) = self.project(project)?;
        let (archived, m) = self.member(project, session)?;
        let profile = m.profile.ok_or(Error::Invalid)?;
        let revision = m.revision.ok_or(Error::Invalid)?;
        if archived || self.profiles.get(&profile) != Some(&revision) {
            return Err(Error::Invalid);
        }
        let number = revision.revision.parse().map_err(|_| Error::Invalid)?;
        if number == 0 {
            return Err(Error::Invalid);
        }
        Ok(runtime::Destination {
            workspace: p.workspace,
            profile,
            revision: number,
            since: revision.since,
        })
    }
}
