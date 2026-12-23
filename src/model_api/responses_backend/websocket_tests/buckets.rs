//! Bucket switching over the WebSocket transport.
use super::*;
use crate::model_api::credentials::{fake_keychain::FakeKeychain, SystemClock};
use crate::model_api::failover::Buckets;
use std::sync::Arc;

const SECRETS: [&str; 6] = [
    "fake-one",
    "pair-one",
    "fake-two",
    "pair-two",
    "fake-three",
    "pair-three",
];
const NAMES: [&str; 3] = ["one", "two", "three"];

pub(super) fn pooled(url: String) -> Box<dyn ChatBackend> {
    let owner = FakeKeychain::default();
    for name in NAMES {
        owner.write(
            name,
            &json!({"access_token":format!("fake-{name}"),"account_id":format!("pair-{name}"),
                "expiry":i64::MAX,"token_type":"Bearer"}),
        );
    }
    let buckets = Buckets::new(
        Arc::new(owner.other_client()),
        Arc::new(SystemClock),
        NAMES.map(String::from).to_vec(),
    );
    production(ResponsesBackend::new(codex(url), ModelSettings::default()).with_buckets(buckets))
}

/// The bucket whose bearer and account header the handshake carried.
fn bucket(headers: &HeaderMap) -> &'static str {
    assert_eq!(headers.get_all("authorization").iter().count(), 1);
    assert_eq!(headers.get_all("chatgpt-account-id").iter().count(), 1);
    NAMES
        .into_iter()
        .find(|name| {
            headers["authorization"] == format!("Bearer fake-{name}").as_str()
                && headers["chatgpt-account-id"] == format!("pair-{name}").as_str()
        })
        .expect("expected paired fixture headers")
}

fn assert_private(text: &str) {
    for secret in SECRETS {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
}

#[test]
fn quota_before_output_moves_to_a_new_socket_with_the_full_history() {
    let (listener, url) = listen();
    let server = loopback::spawn(listener, |listener| {
        let (mut first, headers) = upgrade(&listener);
        assert_eq!(bucket(&headers), "one");
        read_turn(&mut first);
        send(&mut first, &calls("resp_1", &["call_1"], false));
        let chained = read_turn(&mut first);
        send(&mut first, &calls("resp_2", &["call_2"], false));
        let refused = read_turn(&mut first);
        send(
            &mut first,
            &[json!({"type":"error","status_code":429,"error":{
                "code":"usage_limit_reached","message":"fake-one pair-one"
            }})],
        );
        assert_abandoned(first);
        let (mut second, headers) = upgrade(&listener);
        assert_eq!(bucket(&headers), "two");
        let switched = read_turn(&mut second);
        send(&mut second, &answer("resp_3"));
        listener.expect_no_more_requests();
        (chained, refused, switched)
    });
    let session = Session::new();
    let run = session.run(pooled(url)).unwrap();
    assert_eq!(run.summary, "all done");
    let (chained, refused, switched) = server.join().unwrap();
    assert_chained(&chained, "resp_1", &["call_1"]);
    assert_chained(&refused, "resp_2", &["call_2"]);
    assert_full(&switched, &["call_1", "call_2"]);
    for turn in [chained, refused, switched] {
        assert_private(&turn.to_string());
    }
    let served = session.store().log().unwrap().codex_bucket().unwrap();
    assert_eq!(served.name, "two");
    assert_eq!(served.failed.to_string(), "one: quota");
    session.assert_logs_omit(&SECRETS);
}

#[test]
fn a_refused_credential_switches_bucket_and_stays_on_the_websocket() {
    for status in [401, 403] {
        let (listener, url) = listen();
        let server = loopback::spawn(listener, move |listener| {
            let refused = refuse(&listener, status, "fake-one pair-one");
            assert_eq!(bucket(&refused), "one");
            // A POST to the fallback would fail this upgrade.
            let (mut socket, headers) = upgrade(&listener);
            assert_eq!(bucket(&headers), "two");
            read_turn(&mut socket);
            send(&mut socket, &calls("resp_1", &["call_1"], false));
            let next = read_turn(&mut socket);
            send(&mut socket, &answer("resp_2"));
            listener.expect_no_more_requests();
            next
        });
        let session = Session::new();
        let run = session.run(pooled(url)).unwrap();
        assert_eq!(run.summary, "all done");
        assert_chained(&server.join().unwrap(), "resp_1", &["call_1"]);
        // The next round starts on the bucket that served the refused one.
        let served = session.store().log().unwrap().codex_bucket().unwrap();
        assert_eq!(served.name, "two");
        session.assert_logs_omit(&SECRETS);
    }
}

#[test]
fn every_credential_refused_exhausts_the_pool_without_a_post() {
    let (listener, url) = listen();
    let server = loopback::spawn(listener, |listener| {
        let refused = [401, 403, 401].map(|status| {
            let headers = refuse(&listener, status, "fake-one pair-one private");
            bucket(&headers)
        });
        listener.expect_no_more_requests();
        refused
    });
    let session = Session::new();
    let Err(error) = session.run(pooled(url)) else {
        panic!("no bucket is accepted")
    };
    assert_eq!(server.join().unwrap(), NAMES);
    assert_eq!(error.envelope_code, Some("model-buckets-exhausted"));
    assert!(error.message.contains("one: auth, two: auth, three: auth"));
    assert!(!error.message.contains("private"), "{}", error.message);
    assert_private(&error.message);
    session.assert_logs_omit(&SECRETS);
}

/// Matches `partial_transport_loss_is_terminal_for_a_pool` over SSE.
#[test]
fn a_partial_reply_is_terminal_for_a_pool() {
    let (listener, url) = listen();
    let server = loopback::spawn(listener, |listener| {
        let (mut socket, _) = upgrade(&listener);
        read_turn(&mut socket);
        send(&mut socket, &partial());
        drop(socket);
        listener.expect_no_more_requests();
    });
    let session = Session::new();
    let Err(error) = session.run(pooled(url)) else {
        panic!("partial output is not replayed")
    };
    server.join().unwrap();
    assert!(error.message.contains("not replayed"), "{}", error.message);
    assert!(!error.message.contains("partial-secret"));
    assert_private(&error.message);
    assert!(!session.workspace.path().join("must-not-exist").exists());
    assert!(session.stream_retries().is_empty());
    session.assert_logs_omit(&["partial-secret"]);
    session.assert_logs_omit(&SECRETS);
}
