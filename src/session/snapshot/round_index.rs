//! Bounded copy-on-write round-index artifact I/O.
//!
//! Callers hold the session writer lock. Pages and the small branch head use
//! atomic copy-on-write publication; the head advances only after its page is durable.
use super::*;

const INDEX_ARTIFACT_CAP: usize = 64 * 1024;

pub(crate) fn read_index_artifact(
    dir: &openat::Dir,
    name: &str,
) -> Result<Option<Vec<u8>>, StoreError> {
    let mut bytes = Vec::new();
    Ok(read_index_artifact_into(dir, name, &mut bytes)?.then_some(bytes))
}

pub(in crate::session) fn read_index_artifact_into(
    dir: &openat::Dir,
    name: &str,
    bytes: &mut Vec<u8>,
) -> Result<bool, StoreError> {
    validate_local_name(name)?;
    let Some(file) = recovery::inspect_file(dir, name)? else {
        return Ok(false);
    };
    super::read_bounded_into(file, name, INDEX_ARTIFACT_CAP, bytes)?;
    Ok(true)
}

#[cfg(test)]
fn publish_immutable_index_artifact(
    dir: &openat::Dir,
    name: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    validate_local_name(name)?;
    if bytes.len() > INDEX_ARTIFACT_CAP {
        return Err(StoreError::Invalid(
            "round index artifact exceeds its byte cap".into(),
        ));
    }
    if let Some(existing) = read_index_artifact(dir, name)? {
        return if existing == bytes {
            Ok(())
        } else {
            Err(StoreError::Corrupt(
                "immutable round index artifact conflicts with existing bytes".into(),
            ))
        };
    }
    let temp = format!(".{name}.tmp");
    validate_local_name(&temp)?;
    super::write_temp_rename(dir, &temp, name, bytes)
}

pub(crate) fn publish_round_index_page(
    dir: &openat::Dir,
    name: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    validate_local_name(name)?;
    if bytes.len() > INDEX_ARTIFACT_CAP {
        return Err(StoreError::Invalid(
            "round index page exceeds its byte cap".into(),
        ));
    }
    let temp = format!(".{name}.tmp");
    validate_local_name(&temp)?;
    super::write_temp_rename(dir, &temp, name, bytes)
}

pub(crate) fn publish_round_index_head(
    dir: &openat::Dir,
    name: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    validate_local_name(name)?;
    if bytes.len() > INDEX_ARTIFACT_CAP {
        return Err(StoreError::Invalid(
            "round index head exceeds its byte cap".into(),
        ));
    }
    let temp = format!(".{name}.tmp");
    validate_local_name(&temp)?;
    super::write_temp_rename(dir, &temp, name, bytes)
}

fn validate_local_name(name: &str) -> Result<(), StoreError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 240
        || !name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-_".contains(&byte)
        })
    {
        return Err(StoreError::Corrupt(
            "round index artifact name is invalid".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immutable_index_artifacts_refuse_conflicts_and_heads_replace() {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
        publish_immutable_index_artifact(&dir, "round-index-test-page.json", b"page-v1").unwrap();
        publish_immutable_index_artifact(&dir, "round-index-test-page.json", b"page-v1").unwrap();
        assert!(matches!(
            publish_immutable_index_artifact(&dir, "round-index-test-page.json", b"page-v2"),
            Err(StoreError::Corrupt(_))
        ));
        publish_round_index_head(&dir, "round-index-test-head.json", b"head-v1").unwrap();
        publish_round_index_head(&dir, "round-index-test-head.json", b"head-v2").unwrap();
        assert_eq!(
            read_index_artifact(&dir, "round-index-test-head.json")
                .unwrap()
                .unwrap(),
            b"head-v2"
        );
        assert!(read_index_artifact(&dir, "../outside").is_err());
    }
}
