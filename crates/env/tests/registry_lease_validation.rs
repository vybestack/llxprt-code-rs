use std::os::unix::fs::{MetadataExt, PermissionsExt};

use llxprt_env::lease::{open_existing, validate_file};
use llxprt_env::registry::acquire_lease;

#[test]
fn acquire_lease_rejects_unsafe_files_and_accepts_a_private_regular_file() {
    let temp = tempfile::tempdir().unwrap();
    let registry = temp.path().join("registry");
    std::fs::create_dir(&registry).unwrap();
    std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o700)).unwrap();
    // This integration test runs alone, so one process-wide registry setting is safe.
    unsafe { std::env::set_var("LLXPRT_ENV_DIR", "relative-registry") };
    assert!(acquire_lease("relative").is_err());
    unsafe { std::env::set_var("LLXPRT_ENV_DIR", &registry) };

    let mut failures = Vec::new();
    for (name, mode) in [("badmode", 0o644), ("hardlink", 0o600)] {
        let path = registry.join(format!("{name}.lease"));
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        if name == "hardlink" {
            std::fs::hard_link(&path, registry.join("outside-link")).unwrap();
        }
        if acquire_lease(name).is_ok() {
            failures.push(format!("{name}: unsafe lease was accepted"));
        }
    }

    let symlink = registry.join("symlink.lease");
    std::fs::write(registry.join("symlink-target"), b"").unwrap();
    std::os::unix::fs::symlink(registry.join("symlink-target"), &symlink).unwrap();
    if acquire_lease("symlink").is_ok() {
        failures.push("symlink: lease symlink was accepted".to_string());
    }

    std::fs::create_dir(registry.join("directory.lease")).unwrap();
    if acquire_lease("directory").is_ok() {
        failures.push("directory: non-file lease was accepted".to_string());
    }

    let valid = registry.join("valid.lease");
    std::fs::write(&valid, b"").unwrap();
    std::fs::set_permissions(&valid, std::fs::Permissions::from_mode(0o600)).unwrap();
    match acquire_lease("valid") {
        Ok(guard) => {
            let meta = std::fs::metadata(&valid).unwrap();
            // Keep the test's intended ownership invariant explicit.
            if meta.uid() != unsafe { libc::getuid() } {
                failures.push("valid: test fixture has unexpected ownership".to_string());
            }
            drop(guard);
        }
        Err(error) => failures.push(format!("valid: safe lease was rejected: {error}")),
    }

    assert!(failures.is_empty(), "{}", failures.join("; "));
}

#[test]
fn shared_validation_requires_an_existing_safe_unchanged_inode() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing.lease");
    assert!(open_existing(&missing).is_err());
    assert!(!missing.exists(), "validation must not create a lease");

    let unsafe_path = temp.path().join("unsafe.lease");
    std::fs::write(&unsafe_path, b"").unwrap();
    std::fs::set_permissions(&unsafe_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(open_existing(&unsafe_path).is_err());

    let path = temp.path().join("lease.lease");
    std::fs::write(&path, b"").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let file = open_existing(&path).unwrap();
    std::fs::rename(&path, temp.path().join("old.lease")).unwrap();
    std::fs::write(&path, b"").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(validate_file(&file, &path).is_err());
}
