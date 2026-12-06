use super::*;
use serdes_ai::core::{ModelRequestPart, ToolReturnPart, UserPromptPart};

fn segment(handle: &str) -> PrefixSegment {
    PrefixSegment {
        handle: handle.into(),
        digest: String::new(),
        requests: 1,
    }
}

#[test]
fn missing_base_is_corrupt() {
    let prefixes = [(
        "child".into(),
        RequestPrefix {
            epoch: 1,
            base: Some(("missing".into(), 1)),
            segments: vec![],
            requests: 1,
        },
    )]
    .into();
    assert!(resolved_segments(&prefixes, "child").is_err());
}

#[test]
fn cyclic_base_is_corrupt() {
    let prefixes = [
        (
            "a".into(),
            RequestPrefix {
                epoch: 1,
                base: Some(("b".into(), 1)),
                segments: vec![],
                requests: 1,
            },
        ),
        (
            "b".into(),
            RequestPrefix {
                epoch: 1,
                base: Some(("a".into(), 1)),
                segments: vec![],
                requests: 1,
            },
        ),
    ]
    .into();
    assert!(resolved_segments(&prefixes, "a").is_err());
}

#[test]
fn oversized_base_count_is_corrupt() {
    let prefixes = [
        (
            "parent".into(),
            RequestPrefix {
                epoch: 1,
                base: None,
                segments: vec![segment("s")],
                requests: 1,
            },
        ),
        (
            "child".into(),
            RequestPrefix {
                epoch: 1,
                base: Some(("parent".into(), 2)),
                segments: vec![],
                requests: 2,
            },
        ),
    ]
    .into();
    assert!(resolved_segments(&prefixes, "child").is_err());
}

#[test]
fn conflicting_descriptors_for_a_shared_handle_are_corrupt() {
    let first = segment("shared");
    let second = PrefixSegment {
        digest: "different digest".into(),
        ..first.clone()
    };
    let mut checked = std::collections::HashMap::new();
    assert!(check_shared_descriptor(&mut checked, &first).unwrap());
    let error = check_shared_descriptor(&mut checked, &second).unwrap_err();
    assert!(error.contains("conflicting descriptors"));
}

#[test]
fn recovered_counts_are_checked_and_ancestry_is_bounded() {
    let overflow = [(
        "root".into(),
        RequestPrefix {
            epoch: 1,
            base: None,
            segments: vec![
                PrefixSegment {
                    requests: usize::MAX,
                    ..segment("a")
                },
                segment("b"),
            ],
            requests: 0,
        },
    )]
    .into();
    assert!(resolved_segments(&overflow, "root").is_err());

    let mut deep = RequestPrefixes::new();
    deep.insert(
        "root".into(),
        RequestPrefix {
            epoch: 1,
            base: None,
            segments: vec![segment("root")],
            requests: 1,
        },
    );
    for index in 1..=4096 {
        let branch = format!("branch-{index}");
        deep.insert(
            branch.clone(),
            RequestPrefix {
                epoch: 1,
                base: Some((
                    if index == 1 {
                        "root".into()
                    } else {
                        format!("branch-{}", index - 1)
                    },
                    1,
                )),
                segments: vec![],
                requests: 1,
            },
        );
    }
    assert!(resolved_segments(&deep, "branch-4096").is_err());
}

#[test]
fn retirement_resolves_every_root_before_erasing_and_keeps_shared_ancestors() {
    let mut state = super::super::context_persist::new_context_state([0; 32].into());
    let handle = state.store.vault_put(b"prefix", "request-prefix").unwrap();
    let old_segment = segment(&handle);
    let old = RequestPrefix {
        epoch: 1,
        base: None,
        segments: vec![old_segment.clone()],
        requests: 1,
    };
    let next = RequestPrefix {
        epoch: 1,
        base: None,
        segments: Vec::new(),
        requests: 0,
    };
    state.request_prefixes.insert(
        "broken".into(),
        RequestPrefix {
            epoch: 1,
            base: Some(("missing".into(), 1)),
            segments: Vec::new(),
            requests: 1,
        },
    );
    let error = retire(&mut state, "target", Some(&old), &next).unwrap_err();
    assert!(error.to_string().contains("base is missing"));
    assert_eq!(state.store.vault_get(&handle).unwrap(), b"prefix");

    state.request_prefixes.clear();
    state.request_prefixes.insert(
        "ancestor".into(),
        RequestPrefix {
            epoch: 1,
            base: None,
            segments: vec![old_segment],
            requests: 1,
        },
    );
    retire(&mut state, "target", Some(&old), &next).unwrap();
    assert_eq!(state.store.vault_get(&handle).unwrap(), b"prefix");
}

#[test]
fn stored_segments_grow_linearly_across_a_branch_chain() {
    let count = 80;
    let mut prefixes = RequestPrefixes::new();
    for index in 0..count {
        let branch = format!("branch-{index}");
        let base = (index > 0).then(|| (format!("branch-{}", index - 1), index));
        prefixes.insert(
            branch.clone(),
            RequestPrefix {
                epoch: 1,
                base,
                segments: vec![segment(&format!("segment-{index}"))],
                requests: index + 1,
            },
        );
    }
    assert_eq!(
        prefixes
            .values()
            .map(|prefix| prefix.segments.len())
            .sum::<usize>(),
        count
    );
    assert_eq!(
        resolved_segments(&prefixes, "branch-79").unwrap().len(),
        count
    );
}

#[test]
fn streaming_request_digest_matches_vec_encoding() {
    let requests = [
        Vec::new(),
        vec![ModelRequest::with_parts(vec![
            ModelRequestPart::UserPrompt(UserPromptPart::new("plain request")),
        ])],
        vec![
            ModelRequest::with_parts(vec![ModelRequestPart::UserPrompt(UserPromptPart::new(
                "こんにちは, café 🌱",
            ))]),
            ModelRequest::with_parts(vec![ModelRequestPart::ToolReturn(
                ToolReturnPart::success("read_file", "résumé contents").with_tool_call_id("call-1"),
            )]),
        ],
    ];

    for requests in &requests {
        let bytes = serde_json::to_vec(requests).unwrap();
        let (streamed_digest, streamed_len) = encoded_digest(requests).unwrap();
        assert_eq!(streamed_digest, digest(&bytes));
        assert_eq!(streamed_len, bytes.len());
    }
}

#[test]
fn prefix_metadata_has_no_unkeyed_suffix_fingerprint() {
    let request = |text: &str| {
        ModelRequest::with_parts(vec![ModelRequestPart::UserPrompt(UserPromptPart::new(
            text,
        ))])
    };
    let mut state = super::super::context_persist::new_context_state([7; 32].into());
    let suffix = vec![request("shared short suffix")];
    let plain = digest(&encode(&suffix).unwrap());
    let first = seal(&mut state, &suffix).unwrap();
    let second = seal(&mut state, &suffix).unwrap();
    assert_ne!(first.digest, plain);
    assert_ne!(second.digest, plain);
    assert_ne!(
        first.digest, second.digest,
        "equal content must not share a digest"
    );
    for (branch, head, sealed) in [("a", "head a", &first), ("b", "head b", &second)] {
        let head = seal(&mut state, &[request(head)]).unwrap();
        state.request_prefixes.insert(
            branch.into(),
            RequestPrefix {
                epoch: 1,
                base: None,
                segments: vec![head, sealed.clone()],
                requests: 2,
            },
        );
    }
    let metadata = serde_json::to_string(&state.request_prefixes).unwrap();
    assert!(
        !metadata.contains(&plain),
        "plain suffix digest leaked: {metadata}"
    );
    // The keyed digests still authenticate loads and append matching.
    assert_eq!(load(&state, "a").unwrap()[1], suffix[0]);
    let mut extended = load(&state, "b").unwrap();
    assert!(is_append(
        &state.request_prefixes,
        &state.prefix_digest_key,
        "b",
        &extended
    )
    .unwrap());
    extended[1] = request("different suffix");
    assert!(!is_append(
        &state.request_prefixes,
        &state.prefix_digest_key,
        "b",
        &extended
    )
    .unwrap());
}

#[test]
fn tampered_or_unkeyed_segment_digest_is_refused() {
    let mut state = super::super::context_persist::new_context_state([7; 32].into());
    let requests = vec![ModelRequest::with_parts(vec![
        ModelRequestPart::UserPrompt(UserPromptPart::new("sealed")),
    ])];
    let mut sealed = seal(&mut state, &requests).unwrap();
    assert!(open_segment(&state, &sealed).is_ok());
    sealed.digest = digest(&encode(&requests).unwrap());
    assert!(matches!(
        open_segment(&state, &sealed),
        Err(StoreError::Corrupt(_))
    ));
}
