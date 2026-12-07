use serdes_ai::core::{ModelRequest, ModelRequestPart, UserPromptPart};
use serdes_ai::models::openai::OpenAIChatModel;
use serdes_ai::models::{telemetry::Collector, Model, ModelError};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

const ITEM_BYTES: usize = 65_539;
thread_local! {
    static ITEMS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

struct ScratchCounter;

fn note(size: usize, delta: isize) {
    if size == ITEM_BYTES {
        let _ = ITEMS.try_with(|items| {
            if let Some((live, peak)) = items.get() {
                let live = live.saturating_add_signed(delta);
                items.set(Some((live, peak.max(live))));
            }
        });
    }
}

// SAFETY: all pointers and layouts are passed unchanged to the system allocator.
unsafe impl GlobalAlloc for ScratchCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            note(layout.size(), 1);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note(layout.size(), -1);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            note(layout.size(), -1);
            note(size, 1);
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: ScratchCounter = ScratchCounter;

#[tokio::test]
async fn chat_send_keeps_at_most_one_converted_item_live() {
    let text = "x".repeat(ITEM_BYTES);
    let history: Vec<_> = (0..64)
        .map(|_| {
            ModelRequest::with_parts(vec![ModelRequestPart::UserPrompt(UserPromptPart::new(
                text.clone(),
            ))])
        })
        .collect();
    let model =
        OpenAIChatModel::new("test-model", "fixture-key").with_base_url("http://127.0.0.1:9/v1");
    let collector = Collector::with_wire_gate(|wire| {
        assert!(wire.len() > 64 * ITEM_BYTES);
        Err(ModelError::RequestBound { limit: 1 })
    });
    ITEMS.set(Some((0, 0)));
    let error = collector
        .scope(model.request(&history, &Default::default(), &Default::default()))
        .await
        .unwrap_err();
    let (live, peak) = ITEMS.take().unwrap();
    assert!(matches!(error, ModelError::RequestBound { limit: 1 }));
    assert_eq!(live, 0);
    assert!(
        peak <= 1,
        "{peak} item-sized allocations were live together"
    );
}
