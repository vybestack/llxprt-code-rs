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

use crate::session::{
    BranchRecord, HistoryCursor, HistoryTurn, RoundRecord, SessionId, SessionStore,
};
use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::json;
use std::fmt::Write;
use std::path::Path;

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Read persisted turns and rounds, without creating or repairing session files.
    Transcript(Options),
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
    /// Read an older journal of this session by its ID. Without it only the active
    /// journal is read.
    #[arg(long)]
    pub journal: Option<String>,
}

impl Options {
    /// Read the manifest-selected state and render after releasing its read lock.
    pub fn render(&self) -> Result<String, Error> {
        let root = crate::config::std_profile_dir()
            .map_err(|e| Error::new(Code::Config, "config-home", e))?;
        self.render_at(&root)
    }

    fn render_at(&self, root: &Path) -> Result<String, Error> {
        let session =
            SessionId::parse(&self.session).map_err(|e| Error::new(Code::Usage, "session", e))?;
        let read =
            SessionStore::read_journal_transcript_at(&session, root, self.journal.as_deref())
                .map_err(|e| Error::new(Code::Session, "transcript", e.to_string()))?;
        let state = &read.state;
        let selected: Vec<_> = state
            .branches
            .iter()
            .enumerate()
            .filter(|(_, branch)| self.turn.is_none_or(|turn| turn == branch.turn))
            .map(|(index, branch)| (index, branch.round_count))
            .collect();
        if self.turn.is_some() && selected.is_empty() {
            return Err(Error::new(
                Code::Session,
                "transcript",
                "turn does not exist",
            ));
        }
        let branches: Vec<_> = selected
            .into_iter()
            .map(|(index, count)| (&state.branches[index], count))
            .collect();
        let cursor = HistoryCursor::new(
            branches
                .iter()
                .map(|(branch, count)| HistoryTurn {
                    turn: branch.turn,
                    attempt: branch.attempt,
                    branch_id: branch.branch_id.clone(),
                    prompt: branch.prompt.clone(),
                    round_count: *count,
                    assistant_bytes: branch.assistant_bytes,
                    argument_bytes: branch.argument_bytes,
                    result_bytes: branch.result_bytes,
                    summary: branch.summary.clone(),
                })
                .collect(),
        );
        let cancellations: Vec<_> = branches
            .iter()
            .map(|(branch, _)| {
                crate::session::interruption::read(&read.dir, branch).map_err(|error| {
                    Error::new(Code::Session, "cancellation-record", error.to_string())
                })
            })
            .collect::<Result<_, _>>()?;
        if self.json {
            return render_json(&read, &branches, &cancellations, &session, root, &cursor);
        }
        let mut output = String::new();
        for (branch_index, ((branch, round_count), cancellation)) in
            branches.into_iter().zip(cancellations).enumerate()
        {
            render_branch_heading(&mut output, branch, cancellation.as_ref());
            for index in 0..round_count {
                let round = cursor
                    .read_round_at(&session, root, &read.journal_id, branch_index, index)
                    .map_err(|error| Error::new(Code::Session, "transcript", error.to_string()))?;
                render_round(&mut output, &round, index, self.max_bytes);
            }
        }
        Ok(output)
    }
}

fn render_branch_heading(
    output: &mut String,
    branch: &BranchRecord,
    cancellation: Option<&crate::session::interruption::Cancellation>,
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

fn render_cancellation(
    output: &mut String,
    cancellation: Option<&crate::session::interruption::Cancellation>,
) {
    if let Some(cancellation) = cancellation {
        writeln!(output, "  cancelled by {}", cancellation.signal).expect("String write");
        if let Some(call) = &cancellation.in_flight {
            writeln!(
                output,
                "    In-flight round {}: {} ({}) started {}\n      args: {}",
                call.round, call.tool, call.id, call.started, call.args
            )
            .expect("String write");
        }
    }
}

fn append_json<T: Serialize>(output: &mut String, value: &T) {
    output.push_str(&serde_json::to_string(value).expect("serializable transcript value"));
}

fn render_json(
    read: &crate::session::JournalTranscript,
    branches: &[(&BranchRecord, usize)],
    cancellations: &[Option<crate::session::interruption::Cancellation>],
    session: &SessionId,
    root: &Path,
    cursor: &HistoryCursor,
) -> Result<String, Error> {
    let mut output = String::from("{\"generation\":");
    append_json(&mut output, &read.generation);
    output.push_str(",\"journal_id\":");
    append_json(&mut output, &read.journal_id);
    output.push_str(",\"session_id\":");
    append_json(&mut output, &read.state.session_id);
    output.push_str(",\"turns\":[");
    for (branch_index, ((branch, round_count), cancellation)) in
        branches.iter().zip(cancellations).enumerate()
    {
        if branch_index != 0 {
            output.push(',');
        }
        output.push_str("{\"attempt\":");
        append_json(&mut output, &branch.attempt);
        output.push_str(",\"branch_id\":");
        append_json(&mut output, &branch.branch_id);
        output.push_str(",\"cancellation\":");
        append_json(&mut output, cancellation);
        output.push_str(",\"error\":");
        append_json(&mut output, &branch.error);
        output.push_str(",\"lifecycle\":");
        if cancellation.is_some() {
            append_json(&mut output, &"cancelled");
        } else {
            append_json(&mut output, &branch.lifecycle);
        }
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
        for ordinal in 0..*round_count {
            if ordinal != 0 {
                output.push(',');
            }
            let round = cursor
                .read_round_at(session, root, &read.journal_id, branch_index, ordinal)
                .map_err(|error| Error::new(Code::Session, "transcript", error.to_string()))?;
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
            .checkpoint(&reserved, std::slice::from_ref(&round))
            .unwrap();
        let session_dir = store.session_dir().to_path_buf();
        drop(store);

        let head_path = std::fs::read_dir(&session_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with("-head.json"))
            })
            .unwrap();
        let mut head: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&head_path).unwrap()).unwrap();
        head["round_count"] = json!(0);
        std::fs::write(&head_path, serde_json::to_vec(&head).unwrap()).unwrap();
        let before = files(root.path());

        for json_mode in [false, true] {
            let output = Options {
                session: session.id.clone(),
                turn: None,
                json: json_mode,
                max_bytes: 4096,
                journal: None,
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
        assert_eq!(state.branches[0].lifecycle, Lifecycle::Pending);
        assert_eq!(state.branches[0].round_count, 1);
    }
}
