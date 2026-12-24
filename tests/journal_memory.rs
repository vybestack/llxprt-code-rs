//! Production-path probes. Run ignored tests in release, serially. The reduced
//! control is a separate test and cannot change the acceptance matrix.
mod journal_probe;
use journal_probe::*;

#[test]
fn profile_counts_real_allocations_at_each_boundary() {
    use llxprt_code_rs::memory_profile::Profiler;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("counts.jsonl");
    let profiler = Profiler::initialize(&path).unwrap();
    let mut data = vec![1u8];
    data.reserve_exact(4096);
    drop(std::hint::black_box(data));
    profiler.event("probe", Default::default()).unwrap();
    profiler.finalize("ok").unwrap();
    let events = read_events(&path);
    for field in [
        "heap_alloc_count",
        "heap_free_count",
        "heap_realloc_count",
        "heap_phase_peak_live_bytes",
    ] {
        assert!(
            events[1][field].as_u64().is_some_and(|n| n > 0),
            "{field}: {}",
            events[1]
        );
    }
}

#[test]
fn two_post_oracle_reopens_the_same_selected_lineage() {
    fixed_pairs("wire", &[1, 8], 1, check_fixed);
}

#[test]
#[ignore = "release control only: not the five-pair acceptance run"]
fn reduced_retained_control() {
    require_release();
    fixed_pairs("reduced", &[40], 1, check_fixed);
}

#[test]
#[ignore = "release matrix: real CLI processes and native stores"]
fn inactive_siblings_keep_heap_and_io_flat() {
    require_release();
    fixed_pairs("fixed", DEPTHS, 5, check_fixed);
}

#[test]
#[ignore = "release matrix: tune selected input with host telemetry"]
fn active_input_scaling() {
    require_release();
    // Anthropic joins once its OAuth route is ported (#439).
    for provider in ["openai", "openai-responses"] {
        // The largest input stays under the default compression threshold of the window.
        active_pairs(provider, &[32768, 131072, 212992], 5);
    }
}

const KIB: u64 = 1024;
const SLACK: u64 = 8192;
const LIVE: &str = "heap_live_bytes";
const PEAK: &str = "heap_interval_peak_live_bytes";

fn median(mut values: Vec<u64>) -> u64 {
    values.sort_unstable();
    values[values.len() / 2]
}

fn growth(
    pairs: &[Pair],
    label: &str,
    get: impl Fn(&Sample) -> u64,
    limit: u64,
    failures: &mut Vec<String>,
) {
    let deltas: Vec<_> = pairs
        .iter()
        .map(|(a, b)| get(b).saturating_sub(get(a)))
        .collect();
    let max = *deltas.iter().max().unwrap();
    let mid = median(deltas);
    println!(
        "{label}: paired median growth={mid} max={max} limits={limit}/{}",
        2 * limit
    );
    if mid > limit || max > 2 * limit {
        failures.push(format!("{label} median {mid} max {max}"));
    }
}

fn check_fixed(depth: usize, pairs: &[Pair]) {
    let mut failures = Vec::new();
    let reference = &pairs[0].0.events;
    for (a, b) in pairs {
        for s in [a, b] {
            assert_eq!(s.events.len(), reference.len());
            for (e, r) in s.events.iter().zip(reference) {
                assert_eq!(e["phase"], r["phase"]);
                assert_eq!(e["call_index"], r["call_index"]);
            }
        }
    }
    for (i, e) in reference.iter().enumerate() {
        let label = format!("depth {depth} phase {i} {}", e["phase"]);
        growth(
            pairs,
            &label,
            |s| s.events[i][LIVE].as_u64().unwrap(),
            256 * KIB,
            &mut failures,
        );
        if e["phase"] == "model_call_after" {
            growth(
                pairs,
                &format!("{label} peak"),
                |s| s.events[i][PEAK].as_u64().unwrap(),
                512 * KIB,
                &mut failures,
            );
        }
    }
    growth(
        pairs,
        "full-run peak",
        |s| {
            s.events.last().unwrap()["heap_peak_live_bytes"]
                .as_u64()
                .unwrap()
        },
        512 * KIB,
        &mut failures,
    );
    if depth == 161 {
        let peak = median(
            pairs
                .iter()
                .map(|(_, s)| s.phase("model_call_after")[1][PEAK].as_u64().unwrap())
                .collect(),
        );
        if peak > 1536 * KIB {
            failures.push(format!("second call median peak {peak} > 1.5 MiB"));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

fn estimate(s: &Sample) -> u64 {
    s.telemetry["rounds"][0]["request_token_estimate"]
        .as_u64()
        .unwrap()
}

fn active_pairs(provider: &'static str, targets: &[u64], repeats: usize) {
    let f = Fixture::new(&format!("active-{provider}"), provider, 1024);
    let mut seed = f.seed(262144);
    let mut fixtures = Vec::new();
    let mut tokens = estimate(&f.probe(seed.path(), None, "empty"));
    let mut turn = 0;
    for &target in targets {
        // Tune with host counts on native history, not bytes on the wire or
        // simulated provider usage. Leave space for the encoded record envelope.
        // Each padding turn also adds a tool exchange of about 4K tokens, so
        // stop at the last turn that stays under the target.
        'tune: while tokens + SLACK < target {
            turn += 1;
            let mut padding = 7168;
            loop {
                let trial = duplicate(seed.path());
                let s = f.run(
                    trial.path(),
                    None,
                    &format!("pad-{turn}"),
                    &"a".repeat(padding),
                    None,
                );
                let next = s.telemetry["rounds"][1]["request_token_estimate"]
                    .as_u64()
                    .unwrap()
                    + (padding as u64).div_ceil(3);
                let achieved = if next + 5000 >= target {
                    estimate(&f.probe(
                        trial.path(),
                        None,
                        &format!("tune-{target}-{turn}-{padding}"),
                    ))
                } else {
                    next
                };
                if achieved > target {
                    if padding == 1 {
                        break 'tune;
                    }
                    padding = padding
                        .saturating_sub(((achieved - target) * 3) as usize)
                        .max(1);
                    continue;
                }
                assert!(achieved > tokens, "selected history stopped growing");
                tokens = achieved;
                seed = trial;
                break;
            }
        }
        fixtures.push(duplicate(seed.path()));
    }
    let mut pairs = Vec::new();
    for i in 0..repeats {
        let mut samples = Vec::new();
        for j in 0..targets.len() {
            let index = if i % 2 == 0 { j } else { targets.len() - 1 - j };
            let target = targets[index];
            let sample = f.probe(fixtures[index].path(), None, &format!("{target}-{i}"));
            let actual = estimate(&sample);
            println!(
                "{provider} target={target} estimate={actual} bound={} configured reserve=4096",
                sample.telemetry["rounds"][0]["request_bound"]
            );
            for round in sample.telemetry["rounds"].as_array().unwrap() {
                let estimated = round["request_token_estimate"].as_u64().unwrap();
                assert!(
                    estimated <= target && target - estimated <= SLACK,
                    "target {target} actual {estimated}"
                );
                assert!(estimated + 4096 <= 262144);
            }
            let body = std::str::from_utf8(&sample.posts[0]).unwrap();
            assert!(body.contains("report pad-1."));
            assert!(sample.summaries.is_empty());
            samples.push(sample);
        }
        if i % 2 != 0 {
            samples.reverse();
        }
        pairs.push((samples.remove(0), samples.pop().unwrap()));
    }
    let mut failures = Vec::new();
    for i in 0..2 {
        growth(
            &pairs,
            "active pre-POST",
            |s| s.phase("model_call_before")[i][LIVE].as_u64().unwrap(),
            96 * KIB,
            &mut failures,
        );
        growth(
            &pairs,
            "active call peak",
            |s| s.phase("model_call_after")[i][PEAK].as_u64().unwrap(),
            2048 * KIB,
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
#[ignore = "short release control for the selected-input builder"]
fn reduced_active_control() {
    require_release();
    for provider in ["openai", "openai-responses", "anthropic"] {
        active_pairs(provider, &[32768, 65536], 1);
    }
}

#[test]
#[ignore = "release matrix: five sequences of 100 cold CLI compressions"]
fn compression_does_not_ratchet_live_heap() {
    require_release();
    for sequence in 0..5 {
        pressure_sequence(sequence, 100);
    }
}

#[test]
fn reduced_pressure_control() {
    pressure_sequence(0, 4);
}

fn pressure_sequence(sequence: usize, cycles: usize) {
    let f = Fixture::new(&format!("pressure-{sequence}"), "openai", 256);
    let seed = f.seed(262144);
    let mut cuts = Vec::new();
    for i in 0..cycles {
        let prior_groups = cuts.last().map_or(0, |s: &Sample| tool_groups(&s.posts[1]));
        f.window(seed.path(), 262144);
        let additions = if i == 0 { 4 } else { 2 };
        for j in 0..additions {
            let id = format!("add-{i:04}-{j}");
            let added = f.run(seed.path(), None, &id, "done", None);
            assert_eq!(check_files(seed.path()), i as u64 + 1);
            let body = std::str::from_utf8(&added.posts[1]).unwrap();
            // The two turns the last cut kept still carry their narration.
            let kept = if i == 0 { 0 } else { 2 };
            assert_eq!(body.matches(&"n".repeat(12288)).count(), kept + j + 1);
            assert_eq!(tool_groups(&added.posts[1]), prior_groups + j + 1);
        }
        // Room for the two kept turns, but not for the four since the last cut.
        f.window(seed.path(), 24576);
        let id = format!("cycle-{i:04}");
        let s = f.run(seed.path(), None, &id, "done", Some(&format!("turn-{i}")));
        let generation = check_files(seed.path());
        assert_eq!(generation, i as u64 + 2);
        assert_eq!(
            counter(&s.events.last().unwrap()["journal_io"], "rotations"),
            1
        );
        println!(
            "cycle={i} first POST bytes={} groups={}",
            s.posts[0].len(),
            tool_groups(&s.posts[0])
        );
        let before = s.phase("model_call_before");
        let after = s.phase("model_call_after");
        println!("sequence={sequence} generation={generation} exit={} before={},{} call_peak={},{} compression_peak={} run_peak={}",
            s.phase("pre_exit")[0][LIVE], before[0][LIVE], before[1][LIVE], after[0][PEAK], after[1][PEAK],
            s.phase("requests_materialized")[0]["heap_phase_peak_live_bytes"], s.events.last().unwrap()["heap_peak_live_bytes"]);
        cuts.push(s);
    }
    for (i, cut) in cuts.iter().enumerate() {
        check_pressure_posts(cut, i);
    }
    if cycles == 100 {
        // Format 14 publishes the seed inside preflight, between session_read
        // and requests_materialized. Charge the whole phase to compression.
        for (phase, field, count, budget) in [
            ("pre_exit", LIVE, 1, 256 * KIB),
            ("profile_complete", "heap_peak_live_bytes", 1, 512 * KIB),
            ("model_call_before", LIVE, 2, 256 * KIB),
            ("model_call_after", PEAK, 2, 512 * KIB),
            (
                "requests_materialized",
                "heap_phase_peak_live_bytes",
                1,
                1024 * KIB,
            ),
        ] {
            for i in 0..count {
                let get = |s: &Sample| s.phase(phase)[i][field].as_u64().unwrap();
                let early: Vec<_> = cuts[..10].iter().map(get).collect();
                let late: Vec<_> = cuts[90..].iter().map(get).collect();
                assert!(
                    *late.iter().max().unwrap() <= early.iter().max().unwrap() + 2 * budget,
                    "{phase} maximum"
                );
                // Compare twice the medians without rounding half bytes.
                let center = |mut v: Vec<u64>| {
                    v.sort_unstable();
                    u128::from(v[4]) + u128::from(v[5])
                };
                assert!(
                    center(late) <= center(early) + u128::from(2 * budget),
                    "{phase} median"
                );
            }
        }
    }
}

fn check_pressure_posts(s: &Sample, i: usize) {
    let id = format!("cycle-{i:04}");
    let j = if i == 0 { 2 } else { 0 };
    let prompts = [
        "Read fixture.txt and report add-0000-0.".to_string(),
        format!("Read fixture.txt and report add-{i:04}-{j}."),
        format!("Read fixture.txt and report add-{i:04}-{}.", j + 1),
        format!("Read fixture.txt and report {id}."),
    ];
    let [first, second] =
        [0, 1].map(|i| serde_json::from_slice::<serde_json::Value>(&s.posts[i]).unwrap());
    let messages = first["messages"].as_array().unwrap();
    let next = second["messages"].as_array().unwrap();
    assert_eq!(next.len(), messages.len() + 2);
    assert_eq!(&next[..messages.len()], messages);
    assert_eq!(next[messages.len()]["tool_calls"][0]["id"], id);
    assert_eq!(next[messages.len()]["content"], "Reading.");
    assert_eq!(messages[2]["role"], "system");
    assert!(messages[2]["content"]
        .as_str()
        .unwrap()
        .ends_with(wire::SUMMARY));
    let users: Vec<_> = messages
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(users, prompts);
    assert!(messages
        .iter()
        .filter(|m| m["tool_calls"].is_array())
        .all(|m| m["content"] == "n".repeat(12288)));
    assert_eq!(tool_groups(&s.posts[0]), 2);
    assert_eq!(tool_groups(&s.posts[1]), 3);
    // Each summary is written from the last one and the turns that left the context since.
    assert!(!s.summaries.is_empty());
    let read: String = s
        .summaries
        .iter()
        .map(|body| std::str::from_utf8(body).unwrap())
        .collect();
    if i > 0 {
        assert!(read.contains(&format!("cycle-{:04}", i - 1)));
        assert!(read.contains("report each id."));
    } else {
        assert!(read.contains("add-0000-1"));
    }
}

fn tool_groups(body: &[u8]) -> usize {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    let messages = v["messages"].as_array().unwrap();
    let calls: Vec<_> = messages
        .iter()
        .filter_map(|m| m["tool_calls"][0]["id"].as_str())
        .collect();
    let results: Vec<_> = messages
        .iter()
        .filter_map(|m| m["tool_call_id"].as_str())
        .collect();
    assert_eq!(calls, results);
    calls.len()
}
