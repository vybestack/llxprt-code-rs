//! Codex's fixed production endpoint cannot be redirected by a CLI profile.
//! Exercise its real HTTP backend and assembler, without adding a production override.
use super::*;
use crate::test_loopback as loopback;
use serdes_ai::core::messages::ModelRequestPart;
use std::io::Write;

fn raw_field<'a>(body: &'a str, name: &str) -> &'a str {
    let start = body.find(&format!("\"{name}\":")).unwrap() + name.len() + 3;
    let rest = &body[start..];
    let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
    stream.next().unwrap().unwrap();
    &rest[..stream.byte_offset()]
}

#[test]
fn codex_exact_http_head_rounds_turns_off_and_missing_cache_usage() {
    for enabled in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = loopback::spawn(listener, move |listener| {
            let mut bodies = Vec::new();
            for round in 0..4 {
                let (mut socket, _) = listener.accept().unwrap();
                let bytes = super::tests::read_codex_request(&mut socket);
                let start = super::tests::find_body_start(&bytes).unwrap();
                bodies.push(String::from_utf8(bytes[start..].to_vec()).unwrap());
                let mut payload = super::tests::codex_turn_sse_payload(round);
                if round == 0 {
                    payload = payload.replace("\"cached_tokens\":6", "\"other_detail\":6");
                }
                socket.write_all(payload.as_bytes()).unwrap();
            }
            bodies
        });
        let mut history = ModelRequest::default();
        history.add_system_prompt(crate::agent::coding_system_prompt(
            std::path::Path::new("/fixture"),
            "",
            false,
            Some(8),
        ));
        history.add_user_prompt("first turn");
        let retained = tempfile::NamedTempFile::new().unwrap();
        for turn in 0..2 {
            std::fs::write(retained.path(), serde_json::to_vec(&history).unwrap()).unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "model_api::responses_backend::cache_tests::codex_cache_child_turn",
                    "--nocapture",
                ])
                .env("ISSUE79_CHILD_HISTORY", retained.path())
                .env("ISSUE79_CHILD_ADDRESS", address.to_string())
                .env("ISSUE79_CHILD_ENABLED", enabled.to_string())
                .env("ISSUE79_CHILD_TURN", turn.to_string())
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stderr)
            );
            assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
            history = serde_json::from_slice(&std::fs::read(retained.path()).unwrap()).unwrap();
        }
        let bodies = server.join().unwrap();
        for (index, body) in bodies.iter().enumerate() {
            assert_eq!(raw_field(body, "tools"), raw_field(&bodies[0], "tools"));
            assert_eq!(
                raw_field(body, "instructions"),
                raw_field(&bodies[0], "instructions")
            );
            let value: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(
                value.get("prompt_cache_key"),
                enabled.then_some(&serde_json::json!("session-fixture"))
            );
            assert!(value.get("previous_response_id").is_none());
            if index > 0 {
                let previous = raw_field(&bodies[index - 1], "input");
                assert!(raw_field(body, "input").starts_with(&previous[..previous.len() - 1]));
            }
        }
        let instructions = raw_field(&bodies[0], "instructions");
        assert_ne!(
            instructions,
            instructions.replace("You", "Timestamp: 1. You")
        );
    }
}

// Invoked by the parent fixture as a fresh OS process on each turn. No production
// endpoint override: the loopback endpoint is restricted to this test executable.
#[test]
fn codex_cache_child_turn() {
    let Ok(path) = std::env::var("ISSUE79_CHILD_HISTORY") else {
        return;
    };
    let mut history: ModelRequest = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let address = std::env::var("ISSUE79_CHILD_ADDRESS").unwrap();
    let enabled = std::env::var("ISSUE79_CHILD_ENABLED").unwrap() == "true";
    let turn: usize = std::env::var("ISSUE79_CHILD_TURN")
        .unwrap()
        .parse()
        .unwrap();
    let tools = crate::tools::tool_specs(false);
    let model = OpenResponsesModel::new("fixture", format!("http://{address}/responses"))
        .with_http_client(reqwest::Client::builder().no_proxy().build().unwrap())
        .codex_http()
        .with_prompt_cache_key(enabled.then(|| "session-fixture".to_string()));
    let backend = ResponsesBackend::new(
        model,
        ModelSettings {
            timeout: Some(std::time::Duration::from_secs(10)),
            ..Default::default()
        },
    );
    for round in 0..2 {
        let reply = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(backend.request(&[history.clone()], &tools))
            .unwrap();
        let expected = (turn != 0 || round != 0).then_some(6);
        assert_eq!(reply.usage.cache_read_tokens, expected);
        history.parts.push(ModelRequestPart::ToolReturn(
            serdes_ai::core::ToolReturnPart::new("read_file", "stable fixture contents")
                .with_tool_call_id(format!("fixture-{turn}-{round}")),
        ));
        history.parts.push(ModelRequestPart::UserPrompt(
            serdes_ai::core::messages::UserPromptPart::new(format!("appended {turn}/{round}")),
        ));
    }
    std::fs::write(path, serde_json::to_vec(&history).unwrap()).unwrap();
}

#[test]
fn codex_resumed_prefix_tracks_saved_tool_policy_switches() {
    use crate::agent::CodingAgent;
    use crate::session::{SessionId, SessionStore};

    let root = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = loopback::spawn(listener, move |listener| {
        let mut bodies = Vec::new();
        for round in 0..4 {
            let (mut socket, _) = listener.accept().unwrap();
            let bytes = super::tests::read_codex_request(&mut socket);
            let start = super::tests::find_body_start(&bytes).unwrap();
            bodies.push(serde_json::from_slice::<serde_json::Value>(&bytes[start..]).unwrap());
            let payload = super::tests::codex_turn_sse_payload(round);
            socket.write_all(payload.as_bytes()).unwrap();
        }
        bodies
    });

    let session_id = SessionId::parse("codex-policy-switches").unwrap();
    let turns = [
        ("First policy turn.", false, false),
        ("Second policy turn.", false, true),
        ("Third policy turn.", true, true),
        ("Fourth policy turn.", false, false),
    ];
    for (prompt, shell_on, tools_enabled) in turns {
        let store = SessionStore::load_at(&session_id, root.path()).unwrap();
        let reserved = store
            .start_request(None, None, prompt, root.path())
            .unwrap();
        let model = OpenResponsesModel::new("fixture", format!("http://{address}/responses"))
            .with_http_client(reqwest::Client::builder().no_proxy().build().unwrap())
            .codex_http();
        let backend = ResponsesBackend::new(
            model,
            ModelSettings {
                timeout: Some(std::time::Duration::from_secs(10)),
                ..Default::default()
            },
        );
        let agent = CodingAgent::with_backend(Box::new(backend), root.path().to_owned(), shell_on)
            .with_tools_disabled(!tools_enabled);
        agent.run(&store, &reserved).unwrap();
        // `store` is deliberately dropped and reopened on the next iteration, matching
        // a worker resuming the same durable session with a newly resolved policy.
    }

    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), turns.len());
    for (index, body) in bodies.iter().enumerate() {
        let instructions = body["instructions"].as_str().unwrap();
        let tool_names: Vec<_> = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        let input = body["input"].as_array().unwrap();
        let user_items: Vec<_> = input.iter().filter(|item| item["role"] == "user").collect();
        assert_eq!(user_items.len(), index + 1);
        for (item, (prompt, _, _)) in user_items.iter().zip(&turns[..=index]) {
            assert!(item.to_string().contains(prompt));
        }
        assert_policy(index, instructions, &tool_names);
    }
}

fn assert_policy(index: usize, instructions: &str, tool_names: &[&str]) {
    match index {
        0 | 3 => {
            assert!(instructions.contains("Tools are disabled for this discussion"));
            assert!(instructions.contains("Tool budget: at most 0 tool calls"));
            assert!(tool_names.is_empty());
        }
        1 => {
            assert!(instructions.contains("Shell execution is disabled"));
            assert!(instructions.contains("Tool budget: no fixed tool-call limit"));
            assert!(tool_names.contains(&"read_file"));
            assert!(!tool_names.contains(&"run_shell_command"));
        }
        2 => {
            assert!(instructions.contains("Shell commands run with the user’s privileges"));
            assert!(instructions.contains("Tool budget: no fixed tool-call limit"));
            assert!(tool_names.contains(&"read_file"));
            assert!(tool_names.contains(&"run_shell_command"));
        }
        _ => unreachable!(),
    }
}
