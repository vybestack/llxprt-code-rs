use llxprt_code_rs::adapter::{openai_chat_model, user_request};
use serdes_ai::models::{telemetry::Collector, Model, ModelError};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[tokio::test]
async fn refused_send_shares_gate_storage_across_snapshots_and_measures_each_attempt() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let model = openai_chat_model(
        "test-model",
        "fixture-key",
        &format!("http://{}/v1", listener.local_addr().unwrap()),
        Duration::from_secs(5),
    );
    let captured = Arc::new(Mutex::new(None));
    let gate_capture = Arc::clone(&captured);
    let collector = Collector::with_wire_gate(move |body| {
        *gate_capture.lock().unwrap() = Some((body.as_ptr() as usize, body.len()));
        Err(ModelError::RequestBound { limit: 1 })
    });
    let mut previous_len = 0;
    for prompt in ["first", "second attempt, a different body"] {
        let history = [user_request("prior message"), user_request(prompt)];
        let error = collector
            .scope(model.request(&history, &Default::default(), &Default::default()))
            .await
            .unwrap_err();
        assert!(matches!(error, ModelError::RequestBound { limit: 1 }));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        let (gate_pointer, gate_len) = captured.lock().unwrap().take().unwrap();
        let observation = collector.snapshot();
        let first = observation.wire.unwrap();
        let second = collector.snapshot().wire.unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), gate_len);
        assert_ne!(first.len(), previous_len);
        previous_len = first.len();
        assert_eq!(
            first.as_ptr() as usize,
            gate_pointer,
            "snapshot copied the send body"
        );
        assert_eq!(
            first.as_ptr(),
            second.as_ptr(),
            "snapshots use different allocations"
        );
    }
}
