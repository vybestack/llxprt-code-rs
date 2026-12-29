use super::*;

#[test]
fn encryption_accepts_qwen_test_module_and_bounded_header() {
    let d = tempfile::tempdir().unwrap();
    write_encryption_good(d.path());
    let manifest = d.path().join("Cargo.toml");
    let deps = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        manifest,
        format!(
            "{deps}\npbkdf2 = {{ version = \"0.12\", features = [\"sha2\"] }}\nsha2 = \"0.10\"\n"
        ),
    )
    .unwrap();
    let path = d.path().join("src/lib.rs");
    let source = std::fs::read_to_string(&path).unwrap().replace(
        "let mut out = nonce.to_vec();",
        "let mut out = Vec::with_capacity(29 + plaintext.len());\n    out.push(VERSION);\n    let mut salt = [0u8; SALT_LEN];\n    use aes_gcm::aead::rand_core::RngCore;\n    OsRng.fill_bytes(&mut salt);\n    out.extend_from_slice(&salt);\n    let mut nonce_prefix = [0u8; 12];\n    nonce_prefix.copy_from_slice(&nonce);\n    out.extend_from_slice(&nonce_prefix);",
    ).replace("ciphertext[..12]", "ciphertext[17..29]").replace("ciphertext[12..]", "ciphertext[29..]").replace("ciphertext.len() < 12", "ciphertext.len() < 29");
    let source = source.replace("key[..n].copy_from_slice(&password.as_bytes()[..n]);", "pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), b\"fixture salt\", 2, &mut key[..n]);");
    let header = "const VERSION: u8 = 1;\nconst SALT_LEN: usize = 16;\n";
    let tests = "\n#[cfg(test)] mod tests { #[test] fn example() { assert!(super::encrypt(\"pw\", b\"x\").is_ok()); } }";
    let report = |source: &str| {
        std::fs::write(&path, source).unwrap();
        report("encryption", d.path(), &ok_n())
    };
    let result = report(&format!("{header}{source}{tests}"));
    assert!(result["hidden_graders_pass"].as_bool().unwrap(), "{result}");
    assert!(result["question"]["passed"].as_bool().unwrap(), "{result}");

    let fake = source.replace(
        "out.extend_from_slice(&salt);",
        "out.extend_from_slice(plaintext);",
    );
    let result = report(&format!("{header}{fake}{tests}"));
    let checks = result["hidden_graders"].as_array().unwrap();
    assert_eq!(checks[0]["passed"], false);
    assert_eq!(checks[1]["passed"], true);
    assert_eq!(checks[2]["skipped"], "encryption-uses-established-crate");
    assert_eq!(checks[3]["skipped"], "encryption-uses-established-crate");
}

/// The synthetic encryption fixture is a genuinely correct crate: its `cargo test
/// --offline` builds green and every hidden grader (including the external consumer)
/// passes.
#[test]
fn encryption_green_full_score_passes() {
    let d = tempfile::tempdir().unwrap();
    write_encryption_good(d.path());
    assert!(
        encryption_crate_grader(&cap(d.path())),
        "green fixture must use its declared AEAD crate"
    );
    assert!(
        encryption_api_grader(&cap(d.path())),
        "green fixture must expose the encryption API"
    );
    assert!(
        encryption_consumer_grader(&cap(d.path())),
        "green fixture must pass the external encryption consumer"
    );
    assert!(
        encryption_removal_grader(&cap(d.path())),
        "green fixture must fail crypto removal (its crypto is real)"
    );
    let ev = evidence("encryption", d.path(), &ok_n());
    assert!(
        ev.structural_pass,
        "Cargo.lock must be materialized by cargo"
    );
    assert!(
        ev.build_test_pass,
        "cargo test --offline must pass for the genuine crate"
    );
    assert!(
        ev.hidden_graders_pass,
        "hidden graders must pass for the genuine crate"
    );
    assert!(ev.passed);
}

#[test]
fn encryption_fixture_locked_offline_lifecycle() {
    let d = tempfile::tempdir().unwrap();
    write_encryption_good(d.path());
    let ws = cap(d.path());
    let (passed, output) = try_verify(&ws, "cargo generate-lockfile --offline");
    assert!(passed, "lock generation: {output}");
    let before = std::fs::read(d.path().join("Cargo.lock")).unwrap();
    let (passed, output) = try_verify(
        &ws,
        "cargo test --locked --offline --manifest-path ./Cargo.toml --lib --tests",
    );
    assert!(passed, "locked fixture: {output}");
    assert_eq!(before, std::fs::read(d.path().join("Cargo.lock")).unwrap());
}

#[test]
fn cargo_fixtures_ignore_ancestor_manifests() {
    for ancestor in [
        "[package]\nname='unrelated'\nversion='0.1.0'\n", // invalid: no targets
        "[workspace]\nmembers=['missing-member']\n",      // unrelated workspace
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), ancestor).unwrap();
        let original = root.path().join("original");
        std::fs::create_dir(&original).unwrap();
        write_encryption_good(&original);
        let ws = cap(&original);
        let produced = root.path().join("produced");
        assert!(materialize_sources(&ws, &produced));
        assert!(
            build_and_test_consumer(&root.path().join("consumer"), &produced, "filecrypt"),
            "consumer inherited ancestor {ancestor:?}"
        );
        assert_eq!(
            probe_crypto_removal(&root.path().join("pruned"), &ws, "filecrypt"),
            RemovalProbe::ExpectedCryptoCompileFailure,
            "removal probe inherited ancestor {ancestor:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("Cargo.toml")).unwrap(),
            ancestor
        );
    }
}

#[test]
fn fixture_manifest_detaches_old_workspace_but_preserves_local_declarations() {
    let root = tempfile::tempdir().unwrap();
    let text = "[package]\nname='standalone'\nversion='0.1.0'\nworkspace='../unrelated'\n\
                [workspace.dependencies]\naes-gcm='0.10'\n\
                [dependencies]\naes-gcm={workspace=true}\n";
    assert!(cargo_fixture::write_manifest(root.path(), text));
    let written = std::fs::read_to_string(root.path().join("Cargo.toml")).unwrap();
    let manifest: toml::Value = toml::from_str(&written).unwrap();
    assert!(manifest["package"].get("workspace").is_none());
    assert_eq!(
        manifest["workspace"]["dependencies"]["aes-gcm"].as_str(),
        Some("0.10")
    );
    assert_eq!(
        manifest["dependencies"]["aes-gcm"]["workspace"].as_bool(),
        Some(true)
    );
    assert_eq!(manifest["package"]["name"].as_str(), Some("standalone"));
    assert!(!cargo_fixture::write_manifest(
        root.path(),
        "not a manifest"
    ));
    assert_eq!(
        std::fs::read_to_string(root.path().join("Cargo.toml")).unwrap(),
        written
    );
}

#[test]
fn failing_consumer_and_unrelated_removal_errors_stay_fail_closed() {
    let root = tempfile::tempdir().unwrap();
    let original = root.path().join("original");
    std::fs::create_dir(&original).unwrap();
    write_encryption_good(&original);
    std::fs::write(
        original.join("src/lib.rs"),
        "compile_error!(\"fixture failure sentinel\");",
    )
    .unwrap();
    let produced = root.path().join("produced");
    let ws = cap(&original);
    assert!(materialize_sources(&ws, &produced));
    assert!(!build_and_test_consumer(
        &root.path().join("consumer"),
        &produced,
        "filecrypt"
    ));
    let pruned = root.path().join("pruned");
    assert_eq!(
        probe_crypto_removal(&pruned, &ws, "filecrypt"),
        RemovalProbe::Inconclusive
    );
    let outcome = cargo_fixture::run("cargo", &pruned, PROBE_MAX_OUTPUT).unwrap();
    assert_ne!(outcome.status, Some(0));
    assert!(!outcome.timed_out);
    let diagnostic = cargo_fixture::diagnostic(&pruned, &outcome);
    assert!(
        diagnostic.contains("fixture failure sentinel"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("status=Some(101)"), "{diagnostic}");
    assert!(cargo_fixture::run("/definitely/missing/cargo", root.path(), 1024).is_none());
}

#[test]
fn nested_cargo_diagnostics_include_bounded_stream_tails_and_failure_metadata() {
    let outcome = process::CmdOutcome {
        status: Some(101),
        timed_out: true,
        stdout: [vec![b'x'; 10_000], b"stdout sentinel".to_vec()].concat(),
        stderr: [vec![b'y'; 10_000], b"manifest failure sentinel".to_vec()].concat(),
        stdout_truncated: true,
        stderr_truncated: false,
        combined_truncated: true,
        saved: None,
    };
    let text = cargo_fixture::diagnostic(Path::new("fixture/consumer"), &outcome);
    for expected in [
        "cargo test --offline --manifest-path ./Cargo.toml",
        "fixture/consumer",
        "status=Some(101)",
        "timed_out=true",
        "stdout_truncated=true",
        "stderr_truncated=false",
        "combined_truncated=true",
        "stdout sentinel",
        "manifest failure sentinel",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    assert!(text.len() < 9000, "diagnostic was not bounded");
}

#[test]
fn chacha20poly1305_submission_passes_offline_hidden_consumer() {
    let dir = tempfile::tempdir().unwrap();
    write_encryption_good(dir.path());
    let manifest = dir.path().join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap().replace(
        "aes-gcm = \"0.10\"",
        "chacha20poly1305 = \"0.10\"\nrand = \"0.8\"\nsha2 = \"0.10\"",
    );
    std::fs::write(manifest, text).unwrap();
    let library = dir.path().join("src/lib.rs");
    let source = std::fs::read_to_string(&library)
        .unwrap()
        .replace(
            "AeadCore, KeyInit, OsRng};",
            "AeadCore, KeyInit};\nuse rand::rngs::OsRng;\nuse sha2::{Digest, Sha256};",
        )
        .replace("aes_gcm", "chacha20poly1305")
        .replace("Aes256Gcm", "ChaCha20Poly1305")
        .replace("Key<ChaCha20Poly1305>", "Key")
        .replace(
            "let mut key = Key::<ChaCha20Poly1305>::default();\n    let n = password.len().min(key.len());\n    key[..n].copy_from_slice(&password.as_bytes()[..n]);\n    key",
            "Sha256::digest(password.as_bytes())",
        );
    std::fs::write(library, source).unwrap();

    let report = report("encryption", dir.path(), &ok_n());
    assert_eq!(report["question"]["passed"], true, "{report:#}");
}
