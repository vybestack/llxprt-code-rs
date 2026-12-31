use super::{ownership, writer::log_name, LogError, LogFile, RecordKind};
use openat::Dir;
use std::{os::unix::ffi::OsStrExt, path::Path};

pub fn discover(root: &Path, name: &str) -> Result<Vec<u64>, LogError> {
    list(&ownership::directory(root)?, name)
}

pub(super) fn list(dir: &Dir, name: &str) -> Result<Vec<u64>, LogError> {
    log_name(name, 1)?;
    let mut generations = Vec::new();
    let prefix = format!("{name}.");
    for entry in dir.list_dir(".")? {
        let entry = entry?;
        let file = entry.file_name().as_bytes();
        let Some(field) = file
            .strip_prefix(prefix.as_bytes())
            .and_then(|s| s.strip_suffix(b".log"))
        else {
            continue;
        };
        // Dots in the stem belong to a different (longer) session name.
        if field.contains(&b'.') {
            continue;
        }
        let n = std::str::from_utf8(field)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or(LogError::Generation)?;
        if file != log_name(name, n)?.as_bytes() {
            return Err(LogError::Generation);
        }
        generations.push(n);
    }
    generations.sort_unstable();
    Ok(generations)
}

fn retained(dir: &Dir, name: &str) -> Result<(Option<u64>, u64), LogError> {
    let generations = list(dir, name)?;
    let Some(&latest) = generations.last() else {
        return Err(LogError::Generation);
    };
    for pair in generations.windows(2) {
        if pair[1] != pair[0].checked_add(1).ok_or(LogError::Generation)? {
            return Err(LogError::Generation);
        }
    }
    let previous = (generations.len() > 1).then_some(latest - 1);
    Ok((previous, latest))
}

fn remove_locked(dir: &Dir, path: &str, file: &std::fs::File) -> Result<(), LogError> {
    ownership::revalidate(dir, path, file)?;
    dir.remove_file(path)?;
    ownership::sync_dir(dir)?;
    Ok(())
}

pub fn create_next(prev: &LogFile) -> Result<LogFile, LogError> {
    prev.check_writer()?;
    let dir = &prev.dir;
    let name = &prev.name;
    let (previous, n) = retained(dir, name)?;
    if n != prev.generation {
        return Err(LogError::Stale);
    }
    let next = n.checked_add(1).ok_or(LogError::Generation)?;
    ownership::revalidate(dir, &log_name(name, n)?, &prev.file)?;
    if previous.is_some() && prev.scan_back_to(RecordKind::Head)?.found.is_none() {
        return Err(LogError::IncompleteRollover(n));
    }
    LogFile::create_in(dir.try_clone()?, name, next, prev.version())
}

impl LogFile {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn open_latest(root: &Path, name: &str) -> Result<Self, LogError> {
        Self::select(root, name, true, false)
    }

    pub fn open_latest_read_only(root: &Path, name: &str) -> Result<Self, LogError> {
        Self::select(root, name, false, false)
    }

    pub(super) fn open_transcript(root: &Path, name: &str) -> Result<Self, LogError> {
        Self::select(root, name, false, true)
    }

    fn select(root: &Path, name: &str, writable: bool, preview: bool) -> Result<Self, LogError> {
        let dir = ownership::directory(root)?;
        let (previous, n) = retained(&dir, name)?;
        let mut latest = Self::locked(dir.try_clone()?, name, n, writable)?;
        if retained(&dir, name)? != (previous, n) {
            return Err(LogError::Stale);
        }
        match latest.restore_tail() {
            // A transcript may inspect the authenticated prefix under the same
            // lock. Only a writer repairs it; verify still reports the tear.
            Err(LogError::IncompleteTail(at)) if preview => latest.end = at.get(),
            result => result?,
        }
        let Some(previous) = previous else {
            return Ok(latest);
        };
        if latest.scan_back_to(RecordKind::Head)?.found.is_some() {
            return Ok(latest);
        }
        if !writable {
            return Err(LogError::IncompleteRollover(n));
        }
        let mut old = Self::locked(dir.try_clone()?, name, previous, true)?;
        old.restore_tail()?;
        remove_locked(&dir, &log_name(name, n)?, &latest.file)?;
        Ok(old)
    }
}
