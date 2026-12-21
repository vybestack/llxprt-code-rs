//! Isolated test binary: count live heap across the serializer worker, client and raw drain.
mod ws_records;
use futures::SinkExt;
use serdes_ai_models::model::Model;
use serdes_ai_responses::{CreateResponseRequest, OpenResponsesModel, ResponseObject, StreamEvent};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

struct Counting;
#[global_allocator]
static ALLOC: Counting = Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: delegate the original pointer and layout to System, counting successful allocations.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(live, Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }
}

async fn peak(records: usize) -> usize {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model = OpenResponsesModel::new(
        "fixture",
        format!("ws://{}", listener.local_addr().unwrap()),
    );
    let server = tokio::spawn(async move {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let mut bytes = 0;
        assert!(ws_records::read_fragments(ws.get_mut(), |part| bytes += part.len()).await);
        assert!(bytes >= records * 8192);
        let request: CreateResponseRequest =
            serde_json::from_str(r#"{"model":"fixture"}"#).unwrap();
        let mut response =
            ResponseObject::in_progress("resp_1", 0, request.model.clone(), &request);
        response.status = serdes_ai_responses::types::ResponseStatus::Completed;
        let event = StreamEvent::ResponseCompleted {
            sequence_number: 1,
            response,
        };
        ws.send(Message::Text(serde_json::to_string(&event).unwrap().into()))
            .await
            .unwrap();
    });
    let feed = Arc::new(ws_records::Feed {
        records,
        fail_at_end: false,
        opens: Default::default(),
    });
    let baseline = LIVE.load(Relaxed);
    PEAK.store(baseline, Relaxed);
    model
        .request_records(feed, &Default::default(), &Default::default())
        .await
        .unwrap();
    server.await.unwrap();
    PEAK.load(Relaxed) - baseline
}

#[tokio::test]
async fn send_peak_is_independent_of_history_length() {
    peak(8).await; // warm the runtime and worker pool
    let small = peak(64).await;
    let large = peak(1024).await;
    eprintln!("WebSocket peak live bytes: 64 x 8192: {small}; 1024 x 8192: {large}");
    assert!(large < small + 256 * 1024);
}
