use super::*;

fn exercise(tool: usize, turn: usize, count: usize, fits: bool, prior: bool) {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let settings =
        json!({"budgets":{"max_shell_output":tool,"max_tool_output":tool,"max_turn_output":turn}});
    std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
    let lead = delegate(root);
    let calls = [job("one", "discussion"), job("two", "discussion")];
    if prior {
        send_round(post(&l).0, &[("shell", json!({}))], "prior");
    }
    invoke(post(&l).0, &calls[..count]);
    let mut posts = vec![];
    let view = wait(|| {
        while let Ok((s, _)) = l.accept() {
            let (s, b) = read_body(s);
            posts.push(b);
            answer(s);
        }
        let v = get(root, &lead);
        if matches!(v["state"].as_str(), Some("running" | "queued")) {
            return None;
        }
        for child in v["children"].as_array().into_iter().flatten() {
            if matches!(
                get(root, child)["state"].as_str(),
                Some("running" | "queued")
            ) {
                return None;
            }
        }
        Some(v)
    });
    idle(root);
    assert!(l.accept().is_err());
    let results: Vec<_> = posts
        .iter()
        .flat_map(|b| b["messages"].as_array().unwrap())
        .filter(|m| m["role"] == "tool")
        .map(|m| {
            let envelope: Value = serde_json::from_str(m["content"].as_str().unwrap()).unwrap();
            envelope["quoted_data"].as_str().unwrap().to_owned()
        })
        .collect();
    if !fits {
        assert!(view["children"].is_null(), "{}: {results:?}", view["state"]);
        assert_ne!(view["state"], "succeeded");
        assert!(posts.is_empty());
        return;
    }
    assert_eq!(view["state"], "succeeded");
    assert_eq!(posts.len(), count + 1);
    assert_eq!(results.len(), count);
    assert!(results.iter().map(String::len).sum::<usize>() <= turn);
    let mut children = view["children"].as_array().unwrap().clone();
    for result in results {
        let body = result.split("\n\n").next().unwrap();
        assert!(result.len() <= tool);
        let receipt: Value = serde_json::from_str(body).unwrap();
        assert_eq!(receipt["ok"], true);
        let i = children
            .iter()
            .position(|c| c["session"] == receipt["session"] && c["run"] == receipt["run"])
            .unwrap();
        assert_eq!(end(root, &children.remove(i))["state"], "succeeded");
    }
    assert!(children.is_empty());
}

#[test]
fn neither_id() {
    exercise(160, 160, 1, false, false);
}
#[test]
fn only_run() {
    exercise(240, 240, 1, false, false);
}
#[test]
fn tool_cap() {
    exercise(160, 1024, 1, false, false);
}
#[test]
fn combined() {
    exercise(300, 400, 2, false, false);
}
#[test]
fn complete() {
    exercise(277, 277, 1, true, false);
    exercise(277, 512, 2, true, false);
}

#[test]
fn remaining() {
    exercise(300, 300, 1, false, true);
}
