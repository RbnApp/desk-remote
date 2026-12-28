//! The signed-in user's files, for a panel that browses or fetches them. The service decides
//! whether the panel may; this process reads, so it never goes beyond the user's own rights.

use desk_error::{DeskError, DeskResult};
use desk_ipc::{IpcConnection, IpcMessage};
use desk_protocol::Message;
use desk_transfer::{listing, serve_fetch, Link};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Most file bytes on their way to the panel. It keeps the pipe free for picture and cursor.
const WINDOW: usize = 1024 * 1024;

/// Bytes sent and not yet confirmed by the service.
#[derive(Default)]
struct Window {
    in_flight: Mutex<usize>,
    changed: Condvar,
    closed: AtomicBool,
}

impl Window {
    fn update(&self, change: impl FnOnce(&mut usize)) {
        change(&mut self.in_flight.lock().unwrap_or_else(|p| p.into_inner()));
        self.changed.notify_all();
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.update(|_| {});
    }

    /// Waits for room, then counts `len` as sent; false once the fetch was stopped.
    fn take(&self, len: usize) -> bool {
        let mut used = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        while *used > 0 && *used + len > WINDOW && !self.closed.load(Ordering::SeqCst) {
            used = self
                .changed
                .wait(used)
                .unwrap_or_else(|p| p.into_inner());
        }
        *used += len;
        !self.closed.load(Ordering::SeqCst)
    }
}

struct PipeLink {
    conn: IpcConnection,
    replies: Receiver<Message>,
    window: Arc<Window>,
}

impl Link for PipeLink {
    fn send(&mut self, msg: &Message) -> DeskResult<()> {
        if let Message::FileChunk { data, .. } = msg {
            if !self.window.take(data.len()) {
                return Err(DeskError::Protocol("fetch stopped".to_string()));
            }
        }
        self.conn.send(&IpcMessage::Wire(msg.clone()))
    }

    fn recv(&mut self, timeout: Duration) -> DeskResult<Option<Message>> {
        match self.replies.recv_timeout(timeout) {
            Ok(msg) => Ok(Some(msg)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                Err(DeskError::Protocol("fetch stopped".to_string()))
            }
        }
    }
}

struct Fetch {
    id: String,
    tx: Sender<Message>,
    window: Arc<Window>,
}

/// Answers `FileList` and runs at most one `FileFetch` at a time.
pub struct FileShare {
    conn: IpcConnection,
    fetch: Option<Fetch>,
}

impl FileShare {
    pub fn new(conn: IpcConnection) -> Self {
        Self { conn, fetch: None }
    }

    /// Takes the messages that belong here; false leaves `msg` to the inbox.
    pub fn handle(&mut self, msg: &Message) -> bool {
        match msg {
            Message::FileList { transfer_id, path } => {
                let (conn, id, path) = (self.conn.clone(), transfer_id.clone(), path.clone());
                // A slow drive must not stall picture and input.
                std::thread::spawn(move || {
                    let _ = conn.send(&IpcMessage::Wire(listing(&id, &path)));
                });
                true
            }
            Message::FileFetch { transfer_id, path } => {
                self.start(transfer_id.clone(), path.clone());
                true
            }
            other => match &self.fetch {
                Some(f) if other.transfer_id() == Some(f.id.as_str()) => {
                    let _ = f.tx.send(other.clone());
                    true
                }
                _ => false,
            },
        }
    }

    fn start(&mut self, id: String, path: String) {
        self.stop_all();
        let (tx, replies) = channel();
        let window = Arc::new(Window::default());
        let mut link = PipeLink {
            conn: self.conn.clone(),
            replies,
            window: Arc::clone(&window),
        };
        self.fetch = Some(Fetch {
            id: id.clone(),
            tx,
            window: Arc::clone(&window),
        });
        std::thread::spawn(move || {
            if let Err(err) = serve_fetch(&mut link, &id, &path, &window.closed) {
                tracing::info!(code = %err.code(), "fetch ended early");
            }
        });
    }

    /// The service passed `bytes` on to the panel.
    pub fn credit(&self, transfer_id: &str, bytes: u32) {
        if let Some(f) = self.fetch.as_ref().filter(|f| f.id == transfer_id) {
            f.window
                .update(|used| *used = used.saturating_sub(bytes as usize));
        }
    }

    /// The panel of this fetch is gone.
    pub fn stop(&mut self, transfer_id: &str) {
        if self.fetch.as_ref().is_some_and(|f| f.id == transfer_id) {
            self.stop_all();
        }
    }

    pub fn stop_all(&mut self) {
        if let Some(fetch) = self.fetch.take() {
            fetch.window.close();
        }
    }
}
