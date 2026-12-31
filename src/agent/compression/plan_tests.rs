use super::plan::{Kind, Plan, SUMMARY_REF};
use crate::adapter::{persisted_round_requests, system_request, user_request};
use crate::session::{RoundRecord, ToolCallRecord};
use serdes_ai::core::{ModelRequest, ModelRequestPart};

fn tool_round(id: &str) -> Vec<ModelRequest> {
    let requests = persisted_round_requests(&RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: format!("calling {id}"),
        calls: vec![ToolCallRecord {
            id: id.into(),
            name: "read_file".into(),
            args: "{}".into(),
            ok: true,
            refused: false,
            result: format!("result of {id}"),
            result_live: format!("result of {id}"),
        }],
    });
    assert_eq!(requests.len(), 2, "one reply and one result");
    requests
}

fn reply(text: &str) -> Vec<ModelRequest> {
    persisted_round_requests(&RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: text.into(),
        calls: Vec::new(),
    })
}

fn summary(text: &str) -> ModelRequest {
    let mut request = system_request(text);
    let [ModelRequestPart::SystemPrompt(part)] = request.parts.as_mut_slice() else {
        panic!("a system request has one system part");
    };
    part.dynamic_ref = Some(SUMMARY_REF.into());
    request
}

/// A turn of four messages: prompt, tool call, tool result, reply.
fn turn(n: usize) -> Vec<ModelRequest> {
    let mut requests = vec![user_request(&format!("prompt {n}"))];
    requests.extend(tool_round(&format!("call-{n}")));
    requests.extend(reply(&format!("answer {n}")));
    assert_eq!(requests.len(), 4);
    requests
}

fn kept(requests: &[ModelRequest], target: usize) -> Option<Vec<usize>> {
    kept_within(requests, target, usize::MAX)
}

fn kept_within(requests: &[ModelRequest], target: usize, limit: usize) -> Option<Vec<usize>> {
    let sizes = vec![10; requests.len()];
    let kinds: Vec<Kind> = requests.iter().map(Kind::of).collect();
    Plan::new(&kinds, &sizes, target, limit).map(|plan| {
        (0..requests.len())
            .filter(|&at| plan.keep[at])
            .collect::<Vec<_>>()
    })
}

#[test]
fn keeps_the_first_message_two_finished_turns_and_the_current_turn() {
    let mut requests = vec![system_request("system")];
    (1..=4).for_each(|n| requests.extend(turn(n)));
    requests.push(user_request("prompt 5"));
    // Turn 1 is 1..5, turn 2 is 5..9, turn 3 is 9..13, turn 4 is 13..17.
    let expected: Vec<usize> = [0, 1].into_iter().chain(9..=17).collect();
    assert_eq!(kept(&requests, usize::MAX), Some(expected));
}

#[test]
fn an_earlier_summary_is_folded_into_the_next_one() {
    let mut requests = vec![system_request("system"), user_request("prompt 1")];
    requests.push(summary("earlier"));
    (2..=4).for_each(|n| requests.extend(turn(n)));
    requests.push(user_request("prompt 5"));
    // Turn 2 (3..7) joins the earlier summary at 2.
    let expected: Vec<usize> = [0, 1].into_iter().chain(7..=15).collect();
    assert_eq!(kept(&requests, usize::MAX), Some(expected));
}

#[test]
fn an_earlier_summary_alone_is_not_summarized_again() {
    let mut requests = vec![system_request("system"), user_request("prompt 1")];
    requests.push(summary("earlier"));
    (2..=3).for_each(|n| requests.extend(turn(n)));
    requests.push(user_request("prompt 4"));
    assert_eq!(kept(&requests, usize::MAX), None);
}

#[test]
fn a_long_current_turn_gives_up_its_older_tool_calls_in_pairs() {
    let mut requests = vec![system_request("system"), user_request("prompt 1")];
    (0..4).for_each(|n| requests.extend(tool_round(&format!("call-{n}"))));
    // 100 bytes in total; two rounds of 20 have to go to reach 60.
    assert_eq!(kept(&requests, 60), Some(vec![0, 1, 6, 7, 8, 9]));
    // The newest round stays even when the target cannot be met.
    assert_eq!(kept(&requests, 1), Some(vec![0, 1, 8, 9]));
}

#[test]
fn finished_turns_give_up_tool_calls_only_when_they_cannot_fit() {
    let mut requests = vec![system_request("system")];
    (1..=2).for_each(|n| requests.extend(turn(n)));
    requests.push(user_request("prompt 3"));
    // Turn 1 is 1..5, turn 2 is 5..9. All 100 bytes fit the limit, so nothing goes.
    assert_eq!(kept_within(&requests, 60, 100), None);
    // The oldest round goes first. Prompts and replies stay.
    assert_eq!(
        kept_within(&requests, 80, 90),
        Some(vec![0, 1, 4, 5, 6, 7, 8, 9])
    );
    assert_eq!(kept_within(&requests, 60, 90), Some(vec![0, 1, 4, 5, 8, 9]));
}

#[test]
fn finished_turns_go_whole_only_when_they_cannot_fit() {
    let mut requests = vec![system_request("system")];
    (1..=3).for_each(|n| requests.extend(turn(n)));
    requests.push(user_request("prompt 4"));
    // Without their tool rounds, turns 2 (5..9) and 3 (9..13) leave 70 bytes.
    assert_eq!(
        kept_within(&requests, 0, 70),
        Some(vec![0, 1, 5, 8, 9, 12, 13])
    );
    assert_eq!(kept_within(&requests, 0, 60), Some(vec![0, 1, 9, 12, 13]));
    // The first message and the current turn stay whatever the limit is.
    assert_eq!(kept_within(&requests, 0, 0), Some(vec![0, 1, 13]));
}

#[test]
fn prompts_added_by_the_turn_loop_do_not_start_a_turn() {
    let mut requests = vec![system_request("system")];
    (1..=3).for_each(|n| requests.extend(turn(n)));
    requests.push(user_request("prompt 4"));
    requests.push(user_request(crate::agent::prompts::get("retry-short")));
    requests.push(crate::agent::final_summary_request());
    // Turn 2 starts at 5 and is one of the two finished turns that stay.
    let expected: Vec<usize> = [0, 1].into_iter().chain(5..=15).collect();
    assert_eq!(kept(&requests, usize::MAX), Some(expected));
}

/// A round with two calls: one reply and two results.
fn double_round(n: usize) -> Vec<ModelRequest> {
    let call = |id: String| ToolCallRecord {
        id,
        name: "read_file".into(),
        args: "{}".into(),
        ok: true,
        refused: false,
        result: "result".into(),
        result_live: "result".into(),
    };
    let requests = persisted_round_requests(&RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: String::new(),
        calls: vec![call(format!("{n}-a")), call(format!("{n}-b"))],
    });
    assert_eq!(requests.len(), 3, "one reply and two results");
    requests
}

#[test]
fn a_call_and_all_of_its_results_stay_or_go_together() {
    let mut requests = vec![system_request("system")];
    let mut rounds = Vec::new();
    for n in 0..4 {
        requests.push(user_request(&format!("prompt {n}")));
        for part in 0..2 {
            let start = requests.len();
            requests.extend(double_round(n * 2 + part));
            rounds.push(start..requests.len());
        }
    }
    let sizes = vec![10; requests.len()];
    let total = 10 * requests.len();
    let kinds: Vec<Kind> = requests.iter().map(Kind::of).collect();
    for limit in (0..=total).step_by(10) {
        for target in [limit / 2, limit] {
            let Some(plan) = Plan::new(&kinds, &sizes, target, limit) else {
                continue;
            };
            for round in &rounds {
                let kept = plan.keep[round.clone()].iter().filter(|keep| **keep);
                assert!([0, 3].contains(&kept.count()), "{limit} {target} {round:?}");
            }
            let newest = rounds.last().unwrap().clone();
            assert!(plan.keep[newest].iter().all(|keep| *keep));
        }
    }
}

#[test]
fn nudge_keeps_the_current_prompt_and_latest_pair_together() {
    let mut requests = vec![system_request("system"), user_request("same")];
    requests.extend(tool_round("old"));
    requests.extend(tool_round("latest"));
    requests.push(
        crate::session::log_file::nudge::Input {
            id: "n".into(),
            nudge: "same".into(),
        }
        .message(),
    );
    assert_eq!(kept(&requests, 1), Some(vec![0, 1, 4, 5, 6]));
    assert!(!crate::agent::over_limit::is_prompt(&requests[6], "same"));
}
