use serde_json::{json, Value};
use std::io::Write as _;
use std::process::{Command, Stdio};

fn request(root: &std::path::Path, op: &str, data: Value) -> (i32, Value) {
    query(root, json!({"v":1,"id":"auth-test","op":op,"data":data}))
}
fn query(root: &std::path::Path, request: Value) -> (i32, Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .args(["ui", "--api-version", "1"])
        .env("LLXPRT_CONFIG_HOME", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{}", request).unwrap();
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap(),
        serde_json::from_slice(&output.stdout).unwrap(),
    )
}

fn root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let canonical = root.path().canonicalize().unwrap();
    std::fs::write(
        canonical.join("connections.json"),
        json!({
            "version": 1,
            "items": [{
                "id": "codex", "name": "Codex", "implementation": "codex",
                "api": "responses", "endpoint": "https://example.invalid/v1",
                "auth_source": {"kind": "local-oauth"}, "revision": 3
            }]
        })
        .to_string(),
    )
    .unwrap();
    root
}

#[test]
fn saved_connections_report_sign_in_instructions_without_creating_credentials() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().canonicalize().unwrap();
    for (id, implementation, api, kind, code) in [
        (
            "local",
            "openai-compatible",
            "chat",
            "none",
            "unsupported_auth",
        ),
        (
            "device",
            "codex",
            "responses",
            "local-oauth",
            "auth_login_required",
        ),
    ] {
        let (status, saved) = request(
            &path,
            "providers.save",
            json!({
                "id": id,
                "name": id,
                "implementation": implementation,
                "api": api,
                "endpoint": "https://example.invalid/v1",
                "auth_source": {"kind": kind},
            }),
        );
        assert_eq!(status, 0, "{saved}");
        let target = json!({"id": id, "revision": saved["data"]["revision"]});
        let (status, result) = request(&path, "auth.status", target.clone());
        assert_eq!(status, 0, "{result}");
        assert_eq!(result["data"]["id"], id);
        assert_eq!(result["data"]["kind"], kind);
        assert_eq!(result["data"]["revision"], target["revision"]);
        assert_eq!(result["data"]["verified"], false);
        assert_eq!(result["data"]["present"], false, "auth source: {kind}");
        let (status, login) = request(&path, "auth.login", target);
        assert_eq!(status, 2);
        assert_eq!(login["error"]["code"], code);
        if kind == "local-oauth" {
            assert!(login["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--localoauth --oauth-login"));
        }
        assert!(!path.join("oauth").exists());
    }
}

#[test]
fn status_does_not_create_oauth_store_and_logout_refuses_symlink() {
    let root = root();
    let path = root.path().canonicalize().unwrap();
    let (status, reply) = request(&path, "auth.status", json!({"id": "codex"}));
    assert_eq!(status, 0);
    assert_eq!(reply["data"]["present"], false);
    assert_eq!(reply["data"]["verified"], false);
    assert!(!path.join("oauth").exists());

    std::fs::create_dir(path.join("oauth")).unwrap();
    std::fs::set_permissions(
        path.join("oauth"),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let external = path.join("external-token");
    std::fs::write(&external, b"synthetic fake token").unwrap();
    std::os::unix::fs::symlink(&external, path.join("oauth/codex.json")).unwrap();
    let (status, reply) = request(&path, "auth.status", json!({"id": "codex"}));
    assert_ne!(status, 0);
    assert_eq!(reply["error"]["code"], "auth_store");
    assert!(path.join("oauth/codex.json").symlink_metadata().is_ok());

    let (status, reply) = request(
        &path,
        "auth.logout",
        json!({"id": "codex", "confirm": true, "revision": 3}),
    );
    assert_ne!(status, 0);
    assert_eq!(reply["error"]["code"], "auth_store");
    assert!(path.join("oauth/codex.json").symlink_metadata().is_ok());
    assert_eq!(std::fs::read(external).unwrap(), b"synthetic fake token");
}

#[test]
fn only_confirmed_current_revision_can_clear_the_local_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = root();
    let path = root.path().canonicalize().unwrap();
    let oauth = path.join("oauth");
    let token = oauth.join("codex.json");
    std::fs::create_dir(&oauth).unwrap();
    std::fs::set_permissions(&oauth, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(&token, b"synthetic fixture").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();

    for op in ["auth.status", "auth.login", "auth.logout"] {
        let (status, stale) = request(
            &path,
            op,
            json!({"id": "codex", "revision": 2, "confirm": true}),
        );
        assert_eq!(status, 2);
        assert_eq!(stale["error"]["code"], "stale_revision");
    }
    let data = json!({"id":"codex", "revision":3});
    let (status, blocked) = request(&path, "auth.logout", data.clone());
    assert_eq!(status, 2);
    assert_eq!(blocked["error"]["code"], "confirmation_required");
    assert_eq!(std::fs::read(&token).unwrap(), b"synthetic fixture");
    let (status, before) = request(&path, "auth.status", data.clone());
    assert_eq!(status, 0);
    assert_eq!(before["data"]["present"], true);
    assert_eq!(before["data"]["verified"], false);
    let (status, removed) = request(
        &path,
        "auth.logout",
        json!({"id":"codex", "revision":3, "confirm":true}),
    );
    assert_eq!(status, 0);
    assert_eq!(removed["data"]["local_state_removed"], true);
    assert_eq!(removed["data"]["external_revoked"], false);
    assert!(!token.exists());
    let (status, after) = request(&path, "auth.status", data);
    assert_eq!(status, 0);
    assert_eq!(after["data"]["present"], false);
}

#[test]
fn logout_checks_revision_rejects_external_methods_and_is_idempotent() {
    let root = root();
    let path = root.path().canonicalize().unwrap();
    let (status, stale) = request(
        &path,
        "auth.logout",
        json!({"id": "codex", "confirm": true, "revision": 2}),
    );
    assert_ne!(status, 0);
    assert_eq!(stale["error"]["code"], "stale_revision");

    let (status, reply) = request(
        &path,
        "auth.logout",
        json!({"id": "codex", "confirm": true, "revision": 3}),
    );
    assert_eq!(status, 0);
    assert_eq!(reply["data"]["local_state_removed"], false);
    assert_eq!(reply["data"]["external_revoked"], false);

    let connections =
        serde_json::from_slice::<Value>(&std::fs::read(path.join("connections.json")).unwrap())
            .unwrap();
    let mut connections = connections;
    connections["items"][0]["auth_source"] = json!({"kind": "none"});
    std::fs::write(path.join("connections.json"), connections.to_string()).unwrap();
    let (status, reply) = request(
        &path,
        "auth.logout",
        json!({"id": "codex", "confirm": true}),
    );
    assert_ne!(status, 0);
    assert_eq!(reply["error"]["code"], "unsupported_auth");
}

#[test]
fn codex_status_without_saved_connections_is_read_only_and_redacted() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let check = |expected: &str| {
        let (code, reply) = query(
            &home,
            json!({"v":1,"id":"codex","op":"auth.status","profile":"","localoauth":true}),
        );
        assert_eq!(code, 0);
        assert_eq!(reply["data"], json!({"status":expected,"store":"local"}));
        assert!(!reply.to_string().contains("sensitive"));
    };
    check("signed_out");
    let dir = home.join("oauth");
    assert!(!dir.exists());
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let token = dir.join("codex.json");
    for (expiry, status) in [(1_i64, "expired"), (4_102_444_800, "unverified")] {
        let text=json!({"access_token":"sensitive","account_id":"sensitive","token_type":"Bearer","expiry":expiry}).to_string();
        std::fs::write(&token, &text).unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        check(status);
        assert_eq!(std::fs::read_to_string(&token).unwrap(), text);
    }
    std::fs::write(&token, "sensitive").unwrap();
    check("unavailable");
}
