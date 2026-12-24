use crate::envelope::Code;

/// A look-back error, translated to the standard envelope by the CLI boundary.
pub struct Error {
    pub code: Code,
    pub key: &'static str,
    pub message: String,
}

impl Error {
    fn new(code: Code, key: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            key,
            message: message.into(),
        }
    }
}

use crate::session::log_file::{
    Cancellation, TranscriptBranch, TranscriptSelection, TranscriptView,
};
use crate::session::{RoundRecord, SessionId, SessionStore};
use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::json;
use std::fmt::Write;
use std::path::Path;

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Read persisted turns and rounds, without creating or repairing session files.
    Transcript(Options),
    /// Check all frames and retained generation links without repairing files.
    Verify {
        #[arg(long)]
        session: String,
    },
}

#[derive(Debug, Clone, Args)]
pub struct Options {
    /// Session identifier to read. The session must already exist.
    #[arg(long)]
    pub session: String,
    /// Select a 1-based turn, including all its branch attempts.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub turn: Option<u32>,
    /// Print exactly one JSON object with complete persisted text, args and results.
    #[arg(long)]
    pub json: bool,
    /// Maximum bytes displayed per result in human output only; never changes storage.
    #[arg(long, default_value_t = 4096)]
    pub max_bytes: usize,
    /// Read an older journal of this session by its ID, from any
    /// retained generation. Without it only the active journal is read.
    #[arg(long)]
    pub journal: Option<String>,
    /// Read the immediately preceding retained generation.
    #[arg(long, conflicts_with = "journal")]
    pub previous: bool,
    /// Display just this attempt in the selected generation.
    #[arg(long)]
    pub branch: Option<String>,
}

impl Options {
    /// Render from a single read-only log handle.
    pub fn render(&self) -> Result<String, Error> {
        let root = crate::config::std_profile_dir()
            .map_err(|e| Error::new(Code::Config, "config-home", e))?;
        self.render_at(&root)
    }

    fn render_at(&self, root: &Path) -> Result<String, Error> {
        let session =
            SessionId::parse(&self.session).map_err(|e| Error::new(Code::Usage, "session", e))?;
        let error =
            |e: crate::session::StoreError| Error::new(Code::Session, "transcript", e.to_string());
        let root = crate::session_location::root(root, &session)
            .map_err(|e| Error::new(Code::Session, "transcript", e.to_string()))?;
        let store = SessionStore::open_in(&session, &root, None, true).map_err(error)?;
        let log = store.log().map_err(error)?;
        let selection = self
            .branch
            .as_deref()
            .map_or(TranscriptSelection::All, TranscriptSelection::Branch);
        let mut read = if self.previous {
            log.previous_transcript(selection)
        } else if let Some(journal) = &self.journal {
            log.journal_transcript(journal, selection)
        } else {
            log.transcript(selection)
        }
        .map_err(|e| error(e.into()))?;
        if self
            .journal
            .as_ref()
            .is_some_and(|id| id != &read.journal_id)
        {
            return Err(Error::new(
                Code::Session,
                "transcript",
                "journal not retained",
            ));
        }
        if let Some(turn) = self.turn {
            read.branches.retain(|b| b.turn == turn);
            if read.branches.is_empty() {
                return Err(Error::new(
                    Code::Session,
                    "transcript",
                    "turn does not exist",
                ));
            }
        }
        if self.json {
            return render_json(&read);
        }
        let mut output = String::new();
        for branch in &read.branches {
            render_branch_heading(&mut output, branch, branch.cancellation.as_ref());
            for (index, round) in branch.rounds.iter().enumerate() {
                render_round(&mut output, round, index, self.max_bytes);
            }
        }
        Ok(output)
    }
}

impl Command {
    pub fn session(&self) -> &str {
        match self {
            Self::Transcript(opts) => &opts.session,
            Self::Verify { session } => session,
        }
    }
    pub fn render(&self) -> Result<String, Error> {
        match self {
            Self::Transcript(opts) => opts.render(),
            Self::Verify { session } => {
                let id =
                    SessionId::parse(session).map_err(|e| Error::new(Code::Usage, "session", e))?;
                let root = crate::config::std_profile_dir()
                    .map_err(|e| Error::new(Code::Config, "config-home", e))?;
                let root = crate::session_location::root(&root, &id)
                    .map_err(|e| Error::new(Code::Session, "verify", e.to_string()))?;
                SessionStore::verify_at(&id, &root)
                    .map_err(|e| Error::new(Code::Session, "verify", e.to_string()))?;
                Ok(format!(
                    "{}\n",
                    json!({"session_id":session,"status":"ok","session_state_version":crate::session::STORE_VERSION})
                ))
            }
        }
    }
}

fn render_branch_heading(
    output: &mut String,
    branch: &TranscriptBranch,
    cancellation: Option<&Cancellation>,
) {
    writeln!(
        output,
        "Turn {} / branch {} (parent {:?}, {:?})\n{}",
        branch.turn, branch.branch_id, branch.parent_branch, branch.lifecycle, branch.prompt
    )
    .expect("String write");
    render_cancellation(output, cancellation);
    for retry in &branch.stream_retries {
        writeln!(
            output,
            "  Model retry {} / round {}: SSE transport interrupted ({} events); backoff {}ms",
            retry.retry, retry.round, retry.events, retry.delay_ms
        )
        .expect("String write");
    }
}

fn render_round(output: &mut String, round: &RoundRecord, index: usize, cap: usize) {
    writeln!(output, "  Round {}\n{}", index + 1, round.assistant).expect("String write");
    render_thinking(output, round, cap);
    for call in &round.calls {
        let result = crate::redact::truncate_utf8(call.result.clone(), cap);
        writeln!(
            output,
            "    Call {} {}\n      args: {}\n      ok={} refused={}\n      result: {}",
            call.id,
            call.name,
            call.args,
            call.ok,
            call.refused,
            result.replace('\n', "\n      ")
        )
        .expect("String write");
    }
}

fn render_thinking(output: &mut String, round: &RoundRecord, cap: usize) {
    if !round.thinking.is_empty() {
        writeln!(
            output,
            "    Thinking: {}",
            crate::redact::truncate_utf8(round.thinking.clone(), cap)
        )
        .expect("String write");
    }
}

fn render_cancellation(output: &mut String, cancellation: Option<&Cancellation>) {
    if let Some(cancellation) = cancellation {
        if cancellation.send.is_some() {
            writeln!(output, "  Interrupted provider send").expect("String write");
        }
        for call in &cancellation.tools {
            writeln!(
                output,
                "    In-flight round {}: {} ({})\n      args: {}",
                call.round, call.tool, call.id, call.args
            )
            .expect("String write");
        }
    }
}

fn append_json<T: Serialize>(output: &mut String, value: &T) {
    output.push_str(&serde_json::to_string(value).expect("serializable transcript value"));
}

fn render_json(read: &TranscriptView) -> Result<String, Error> {
    let mut output = String::from("{\"generation\":");
    append_json(&mut output, &read.generation);
    output.push_str(",\"journal_id\":");
    append_json(&mut output, &read.journal_id);
    output.push_str(",\"session_id\":");
    append_json(&mut output, &read.session_id);
    output.push_str(",\"turns\":[");
    for (branch_index, branch) in read.branches.iter().enumerate() {
        if branch_index != 0 {
            output.push(',');
        }
        output.push_str("{\"attempt\":");
        append_json(&mut output, &branch.attempt);
        output.push_str(",\"branch_id\":");
        append_json(&mut output, &branch.branch_id);
        output.push_str(",\"cancellation\":");
        append_json(&mut output, &branch.cancellation);
        output.push_str(",\"error\":");
        append_json(&mut output, &branch.error);
        output.push_str(",\"lifecycle\":");
        append_json(&mut output, &branch.lifecycle);
        output.push_str(",\"model_retries\":");
        append_json(&mut output, &branch.stream_retries);
        output.push_str(",\"parent_attempt\":");
        append_json(&mut output, &branch.parent_attempt);
        output.push_str(",\"parent_branch\":");
        append_json(&mut output, &branch.parent_branch);
        output.push_str(",\"parent_turn\":");
        append_json(&mut output, &branch.parent_turn);
        output.push_str(",\"prompt\":");
        append_json(&mut output, &branch.prompt);
        output.push_str(",\"rounds\":[");
        for (ordinal, round) in branch.rounds.iter().enumerate() {
            if ordinal != 0 {
                output.push(',');
            }
            let calls: Vec<_> = round
                .calls
                .iter()
                .enumerate()
                .map(|(index, call)| {
                    json!({
                        "id":call.id,"name":call.name,"args":call.args,"index":index,"of":round.calls.len(),
                        "ok":call.ok,"refused":call.refused,"result":call.result
                    })
                })
                .collect();
            append_json(
                &mut output,
                &json!({"round":ordinal+1,"thinking":round.thinking,"text":round.assistant,"calls":calls}),
            );
        }
        output.push_str("],\"summary\":");
        append_json(&mut output, &branch.summary);
        output.push_str(",\"turn\":");
        append_json(&mut output, &branch.turn);
        output.push('}');
    }
    output.push_str("]}\n");
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_fixture::Fixture;
    use crate::session::{Lifecycle, ToolCallRecord};

    fn files(path: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut output = Vec::new();
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let item = entry.path();
            if item.is_dir() {
                output.extend(files(&item));
            } else {
                output.push((item.clone(), std::fs::read(item).unwrap()));
            }
        }
        output.sort_by(|left, right| left.0.cmp(&right.0));
        output
    }

    #[test]
    fn read_only_transcript_shows_synced_round_before_head_publication() {
        let root = tempfile::tempdir().unwrap();
        let session = SessionId::fresh();
        let store = SessionStore::load_at(&session, root.path()).unwrap();
        let reserved = store
            .start_request(None, None, "prompt", root.path())
            .unwrap();
        let round = RoundRecord {
            thinking: "thinking".into(),
            continuation: None,
            assistant: "synced response".into(),
            calls: vec![ToolCallRecord {
                id: "call-1".into(),
                name: "write_file".into(),
                args: r#"{"path":"x","content":"y"}"#.into(),
                ok: true,
                refused: false,
                result: "written".into(),
                result_live: "written".into(),
            }],
        };
        store
            .publish(&reserved, std::slice::from_ref(&round))
            .unwrap();
        let log = store.session_dir().with_extension("0001.log");
        drop(store);
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(log)
            .unwrap()
            .write_all(&[64, 0, 0])
            .unwrap();
        let before = files(root.path());

        for json_mode in [false, true] {
            let output = Options {
                session: session.id.clone(),
                turn: None,
                json: json_mode,
                max_bytes: 4096,
                journal: None,
                previous: false,
                branch: None,
            }
            .render_at(root.path())
            .unwrap_or_else(|error| panic!("{}", error.message));
            if json_mode {
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&output).unwrap()["turns"][0]
                        ["rounds"][0]["text"],
                    "synced response"
                );
            } else {
                assert!(output.contains("Round 1"));
                assert!(output.contains("synced response"));
            }
        }
        assert_eq!(files(root.path()), before);
        let state = SessionStore::read_transcript_at(&session, root.path()).unwrap();
        assert_eq!(state.branches[0].lifecycle, Lifecycle::Interrupted);
        assert_eq!(state.branches[0].round_count, 1);
    }
}
