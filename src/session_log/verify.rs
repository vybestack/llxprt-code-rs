use super::{format::*, generations::list, ownership, LogError, LogFile};
use std::{collections::BTreeSet, path::Path};

fn at(generation: u64, offset: u64, source: LogError) -> LogError {
    match source {
        LogError::Busy => LogError::Busy,
        _ => LogError::At {
            generation,
            offset,
            source: Box::new(source),
        },
    }
}

/// Hold the retained logs through verification. Do not inspect the tail first:
/// damage later in the file must not hide an earlier error.
pub fn verify(root: &Path, name: &str) -> Result<(), LogError> {
    let dir = ownership::directory(root)?;
    let generations = list(&dir, name)?;
    if generations.is_empty() {
        return Err(LogError::Generation);
    }
    let mut held = Vec::new();
    for &generation in &generations {
        let log = LogFile::locked(dir.try_clone()?, name, generation, false)
            .map_err(|e| at(generation, 0, e))?;
        verify_records(&log)?;
        held.push(log);
    }
    if list(&dir, name)? != generations {
        return Err(LogError::Stale);
    }
    Ok(())
}

fn verify_records(log: &LogFile) -> Result<(), LogError> {
    let mut pos = Offset::FIRST.get();
    let mut previous = [0; TAG_SIZE];
    let mut starts = BTreeSet::new();
    while pos < log.end {
        let problem = |e| at(log.generation(), pos, e);
        let offset = Offset::new(pos).map_err(problem)?;
        let (record, tag) = log.sequential(offset, previous).map_err(problem)?;
        if record.back.is_some_and(|back| !starts.contains(&back)) {
            return Err(problem(LogError::Offset));
        }
        starts.insert(offset);
        previous = tag;
        pos += (OVERHEAD + record.body.len()) as u64;
    }
    Ok(())
}
