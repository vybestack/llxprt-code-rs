use serdes_ai::core::{ModelRequest, ModelRequestPart, UserPromptPart};
use serdes_ai::models::history::SharedHistory;
use serdes_ai::models::openai::OpenAIChatModel;
use serdes_ai::models::Model;
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const ITEM_BYTES: usize = 65_539;
// The body is written on a blocking worker, so the census covers every thread.
static COUNTING: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct ScratchCounter;

fn note(size: usize, delta: isize) {
    if size == ITEM_BYTES && COUNTING.load(Ordering::Relaxed) {
        let live = if delta > 0 {
            LIVE.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            LIVE.fetch_sub(1, Ordering::Relaxed) - 1
        };
        PEAK.fetch_max(live, Ordering::Relaxed);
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
    let history = SharedHistory::new(history);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let model = OpenAIChatModel::new("test-model", "fixture-key")
        .with_base_url(format!("http://{}/v1", listener.local_addr().unwrap()));
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = std::io::BufReader::new(stream);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let mut received = 0;
        let mut size = String::new();
        loop {
            size.clear();
            reader.read_line(&mut size).unwrap();
            let size = usize::from_str_radix(size.trim(), 16).unwrap();
            if size == 0 {
                break;
            }
            std::io::copy(
                &mut (&mut reader).take(size as u64 + 2),
                &mut std::io::sink(),
            )
            .unwrap();
            received += size;
        }
        write!(
            reader.get_mut(),
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        received
    });
    LIVE.store(0, Ordering::Relaxed);
    PEAK.store(0, Ordering::Relaxed);
    COUNTING.store(true, Ordering::Relaxed);
    let result = model
        .request_shared(&history, &Default::default(), &Default::default())
        .await;
    COUNTING.store(false, Ordering::Relaxed);
    assert!(result.is_err(), "the peer rejects the request");
    assert!(server.join().unwrap() > 64 * ITEM_BYTES);
    assert_eq!(LIVE.load(Ordering::Relaxed), 0);
    let peak = PEAK.load(Ordering::Relaxed);
    assert!(
        peak <= 1,
        "{peak} item-sized allocations were live together"
    );
}
