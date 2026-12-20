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
        let mut log = LogFile::locked(dir.try_clone()?, name, generation, false)
            .map_err(|e| at(generation, 0, e))?;
        verify_records(&log)?;
        log.restore_tail()?;
        if let Some(old) = held.last() {
            use super::{
                records::{Head, Payload},
                rollover::Seed,
            };
            let frame = log.read_at(Offset::FIRST)?;
            // Low-level LogFile users may store opaque bodies. A published
            // Store head always requires a typed link, even for a malformed Seed.
            let published = log
                .scan_back_to(RecordKind::Head)?
                .found
                .is_some_and(|h| Head::decode(&h).is_ok());
            if published || Seed::decode(&frame).is_ok() {
                let seed = Seed::decode(&frame).map_err(|_| LogError::Generation)?;
                seed.check(old)
                    .map_err(|e| at(generation, Offset::FIRST.get(), e))?;
            }
        }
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
