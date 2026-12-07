use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::Path;

use sha2::{Digest as _, Sha256};

use super::context_persist::ArtifactIdentity;
use super::context_publish::{check_artifact_limit, link_committed, ContextPublishError};
use super::open_regular_at;
use crate::context_policy::runtime::PolicyEvent;

const NAME: &str = "events.log";
const BUFFER: usize = 16 * 1024;

pub(super) struct PolicyLog {
    file: File,
    end: usize,
    hash: Sha256,
    modified: (i64, i64),
}

pub(super) fn open(dir: &openat::Dir, limit: usize) -> Result<(Option<PolicyLog>, u64), String> {
    let file = match open_regular_at(dir, NAME, libc::O_RDONLY, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, 0)),
        Err(error) => return Err(io_error(error)),
    };
    let metadata = file.metadata().map_err(io_error)?;
    let end =
        usize::try_from(metadata.len()).map_err(|_| "context policy events exceed read bound")?;
    check_artifact_limit(NAME, end, limit)
        .map_err(|error| format!("context policy events: {error}"))?;
    let mut reader = BufReader::with_capacity(BUFFER, (&file).take(end as u64));
    let mut line = Vec::new();
    let mut hash = Sha256::new();
    let mut logical_time = 0;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(io_error)? == 0 {
            break;
        }
        hash.update(&line);
        let text = std::str::from_utf8(&line)
            .map_err(|error| format!("context policy event is not utf-8: {error}"))?;
        if !text.trim().is_empty() {
            let value = serde_json::from_str(text)
                .map_err(|error| format!("context policy event corrupt: {error}"))?;
            logical_time = logical_time.max(PolicyEvent::from_json(&value)?.logical_time);
        }
    }
    if reader.into_inner().limit() != 0 {
        return Err("context policy events truncated during recovery".into());
    }
    Ok((
        Some(PolicyLog {
            file,
            end,
            hash,
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }),
        logical_time,
    ))
}

pub(super) fn stage(
    dir: &openat::Dir,
    stage: &Path,
    committed: &Path,
    prior: Option<&PolicyLog>,
    pending: &[PolicyEvent],
    limit: usize,
) -> Result<Option<PolicyLog>, ContextPublishError> {
    if let Some(prior) = prior {
        check_artifact_limit(NAME, prior.end, limit)?;
        if pending.is_empty() && prior.link(dir, stage, committed)? {
            return Ok(None);
        }
    }
    let file = open_regular_at(
        dir,
        NAME,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .map_err(io_error)?;
    let mut out = BufWriter::with_capacity(BUFFER, file);
    let mut hash = Sha256::new();
    let (mut end, mut separator) = match prior {
        Some(prior) => (prior.end, prior.copy(&mut out, &mut hash)?),
        None => (0, false),
    };
    let mut line = Vec::new();
    for event in pending {
        line.clear();
        if separator {
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, event)
            .map_err(|error| format!("encode policy event failed: {error}"))?;
        end += line.len();
        check_artifact_limit(NAME, end, limit)?;
        out.write_all(&line).map_err(io_error)?;
        hash.update(&line);
        separator = true;
    }
    out.flush().map_err(io_error)?;
    out.get_ref().sync_all().map_err(io_error)?;
    let file = open_regular_at(dir, NAME, libc::O_RDONLY, 0).map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    Ok(Some(PolicyLog {
        file,
        end,
        hash,
        modified: (metadata.mtime(), metadata.mtime_nsec()),
    }))
}

impl PolicyLog {
    fn link(&self, dir: &openat::Dir, stage: &Path, committed: &Path) -> Result<bool, String> {
        let metadata = self.file.metadata().map_err(io_error)?;
        if metadata.len() != self.end as u64
            || (metadata.mtime(), metadata.mtime_nsec()) != self.modified
        {
            return Err("context policy events changed after validation".into());
        }
        let identity = ArtifactIdentity::of(&self.file).map_err(io_error)?;
        if !link_committed(committed, stage, NAME, Some(identity)) {
            return Ok(false);
        }
        let linked = open_regular_at(dir, NAME, libc::O_RDONLY, 0).map_err(io_error)?;
        if ArtifactIdentity::of(&linked).map_err(io_error)? != identity {
            return Err("context policy events changed while linking".into());
        }
        Ok(true)
    }

    fn copy(&self, out: &mut impl Write, hash: &mut Sha256) -> Result<bool, String> {
        if self.file.metadata().map_err(io_error)?.len() != self.end as u64 {
            return Err("context policy events changed after validation".into());
        }
        let mut scratch = [0; BUFFER];
        let mut at = 0;
        let mut last = b'\n';
        while at < self.end {
            let n = (self.end - at).min(BUFFER);
            let bytes = &mut scratch[..n];
            self.file
                .read_exact_at(bytes, at as u64)
                .map_err(io_error)?;
            hash.update(&*bytes);
            out.write_all(bytes).map_err(io_error)?;
            last = bytes[n - 1];
            at += n;
        }
        if hash.clone().finalize() != self.hash.clone().finalize() {
            return Err("context policy events changed after validation".into());
        }
        Ok(last != b'\n')
    }
}

fn io_error(error: std::io::Error) -> String {
    format!("context policy events unreadable: {error}")
}
