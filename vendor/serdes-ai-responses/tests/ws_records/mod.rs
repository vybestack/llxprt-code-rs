use serdes_ai_core::ModelRequest;
use serdes_ai_models::history::{RecordFeed, RecordSource, SourceError};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

pub struct Feed {
    pub records: usize,
    pub fail_at_end: bool,
    pub opens: AtomicUsize,
}

impl RecordFeed for Feed {
    fn open(&self) -> Result<Box<dyn RecordSource>, SourceError> {
        self.opens.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(Pass {
            left: self.records,
            fail: self.fail_at_end,
            record: ModelRequest::new(),
        }))
    }
}

struct Pass {
    left: usize,
    fail: bool,
    record: ModelRequest,
}

impl RecordSource for Pass {
    fn advance(&mut self) -> Result<bool, SourceError> {
        if self.left == 0 {
            return if self.fail {
                Err(SourceError("broken record".into()))
            } else {
                Ok(false)
            };
        }
        self.left -= 1;
        self.record = ModelRequest::new();
        self.record.add_user_prompt("x".repeat(8192));
        Ok(true)
    }
    fn current(&self) -> &ModelRequest {
        &self.record
    }
}

/// Read below tungstenite's message reassembly. Keep at most one frame even on the server.
pub async fn read_fragments(stream: &mut TcpStream, mut consume: impl FnMut(&[u8])) -> bool {
    let mut first = true;
    loop {
        let Ok(header) = stream.read_u8().await else {
            assert!(!first, "expected a partial message before EOF");
            return false;
        };
        if header == 0x88 {
            assert!(!first);
            return false;
        }
        assert_eq!(header & 0x7f, u8::from(first));
        let fin = header & 0x80 != 0;
        assert!(!first || !fin, "initial text fragment must not have FIN");
        first = false;
        let length = stream.read_u8().await.unwrap();
        assert_ne!(length & 0x80, 0, "client frames must be masked");
        let len = match length & 0x7f {
            126 => u64::from(stream.read_u16().await.unwrap()),
            127 => stream.read_u64().await.unwrap(),
            n => u64::from(n),
        };
        assert!(len <= 64 * 1024);
        let mut mask = [0; 4];
        stream.read_exact(&mut mask).await.unwrap();
        let mut bytes = vec![0; len as usize];
        stream.read_exact(&mut bytes).await.unwrap();
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        consume(&bytes);
        if fin {
            return true;
        }
    }
}
