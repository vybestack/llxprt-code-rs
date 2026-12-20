use serdes_ai::models::{telemetry::Collector, Model};
use std::net::TcpListener;

#[tokio::test]
async fn malformed_responses_history_opens_no_socket_and_has_no_request_digest() {
    use serdes_ai::core::{messages::ToolReturnPart, ModelRequest, ModelRequestPart};
    use serdes_ai::models::openai::OpenAIResponsesModel;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let model = OpenAIResponsesModel::new("test-model", "fixture-key")
        .with_base_url(format!("http://{}/v1", listener.local_addr().unwrap()));
    let history = [ModelRequest::with_parts(vec![
        ModelRequestPart::ToolReturn(
            ToolReturnPart::success("lookup", "orphaned output").with_tool_call_id("no-prior-call"),
        ),
    ])];
    let collector = Collector::default();
    let error = collector
        .scope(model.request(&history, &Default::default(), &Default::default()))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Model API error");
    assert!(collector.snapshot().request.is_none());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
