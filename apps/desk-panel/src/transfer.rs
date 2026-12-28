//! Moving files and folders between the panel and a paired PC.
//!
//! Every chosen path is one transfer: the command returns the ids at once and the work runs on
//! a thread per transfer. A transfer whose connection drops reconnects and continues. Transfers to the same PC run one after another (the receiver accepts one
//! at a time); different PCs run in parallel. Progress and the verdict reach the UI as the
//! `transfer://progress` and `transfer://done` events.

use crate::backend::{Backend, PairError};
use desk_config::PairedPc;
use desk_protocol::{Capability, FileRejectReason, Message};
use desk_transfer::{
    fetch_into, new_transfer_id, plan, prepare, send_plan, send_prepared, Receiver, SendError,
    SendProgress,
};
use desk_transport::Session;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Progress events are throttled to this interval (the last one is always sent).
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
/// Pause between attempts, and how long without any progress before giving up. The PC needs up
/// to a minute to notice that the old connection is dead.
const RETRY_PAUSE: Duration = Duration::from_secs(2);
const RETRY_FOR: Duration = Duration::from_secs(90);
/// How long the PC may take to list a folder.
const LIST_TIMEOUT: Duration = Duration::from_secs(25);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Delivers `(event name, payload)` to the UI.
pub type Emit = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// One row of `transfer_inspect`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileInfo {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
}

/// Name, size and kind of each path; paths that cannot be read are left out.
pub fn inspect(paths: &[String]) -> Vec<FileInfo> {
    paths
        .iter()
        .filter_map(|p| {
            let meta = std::fs::metadata(p).ok()?;
            let name = Path::new(p).file_name()?.to_string_lossy().into_owned();
            Some(FileInfo {
                path: p.clone(),
                name,
                size: if meta.is_dir() { 0 } else { meta.len() },
                is_dir: meta.is_dir(),
            })
        })
        .collect()
}

/// Running sends: a queue lock per PC and a cancel flag per transfer.
#[derive(Default)]
pub struct TransferManager {
    queues: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl TransferManager {
    /// Starts one upload per path towards `pc` and returns their ids in path order.
    pub fn send(
        self: &Arc<Self>,
        backend: &Arc<dyn Backend>,
        pc: &PairedPc,
        paths: Vec<String>,
        max_upload_mb: u32,
        emit: &Emit,
    ) -> Vec<String> {
        paths
            .into_iter()
            .map(|path| self.start(backend, pc, Work::Send(path), max_upload_mb, emit))
            .collect()
    }

    /// Starts fetching the file or folder `path` of `pc` into `into` and returns its id.
    pub fn fetch(
        self: &Arc<Self>,
        backend: &Arc<dyn Backend>,
        pc: &PairedPc,
        path: String,
        into: PathBuf,
        max_upload_mb: u32,
        emit: &Emit,
    ) -> String {
        self.start(backend, pc, Work::Fetch { path, into }, max_upload_mb, emit)
    }

    fn start(
        self: &Arc<Self>,
        backend: &Arc<dyn Backend>,
        pc: &PairedPc,
        work: Work,
        max_upload_mb: u32,
        emit: &Emit,
    ) -> String {
        let queue = Arc::clone(lock(&self.queues).entry(pc.id.clone()).or_default());
        let id = new_transfer_id();
        let cancel = Arc::new(AtomicBool::new(false));
        lock(&self.cancels).insert(id.clone(), Arc::clone(&cancel));
        let job = Job {
            id: id.clone(),
            work,
            pc: pc.clone(),
            max_upload_mb,
            cancel,
            backend: Arc::clone(backend),
            emit: Arc::clone(emit),
        };
        let manager = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("file-transfer".to_string())
            .spawn(move || {
                let _turn = lock(&queue);
                let id = job.id.clone();
                job.run();
                lock(&manager.cancels).remove(&id);
            });
        if let Err(e) = spawned {
            tracing::error!(error = %e, "cannot start the file transfer");
        }
        id
    }

    /// Stops a queued or running transfer; unknown ids are ignored.
    pub fn cancel(&self, transfer_id: &str) {
        if let Some(flag) = lock(&self.cancels).get(transfer_id) {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

/// The entries of one folder of `pc` (empty `path`: the starting places). The error is a
/// stable code.
pub fn remote_list(backend: &dyn Backend, pc: &PairedPc, path: String) -> Result<Value, String> {
    let mut session = open(backend, pc)?;
    if !session.peer_capabilities().has(Capability::Files) {
        return Err("old_version".to_string());
    }
    let id = new_transfer_id();
    let network = |_| "network".to_string();
    session
        .send(&Message::FileList {
            transfer_id: id.clone(),
            path,
        })
        .map_err(network)?;
    let started = Instant::now();
    while started.elapsed() < LIST_TIMEOUT {
        match session.recv_timeout(PROGRESS_EVERY).map_err(network)? {
            Some(Message::FileListing {
                transfer_id,
                path,
                entries,
                truncated,
                error,
            }) if transfer_id == id => {
                if let Some(code) = error {
                    return Err(code);
                }
                let rows: Vec<Value> = entries
                    .into_iter()
                    .map(|e| json!({"name": e.name, "is_dir": e.is_dir, "size": e.size}))
                    .collect();
                return Ok(json!({"path": path, "entries": rows, "truncated": truncated}));
            }
            _ => {}
        }
    }
    Err("no_answer".to_string())
}

fn open(backend: &dyn Backend, pc: &PairedPc) -> Result<Session, String> {
    backend
        .open_session(pc)
        .map_err(|e: PairError| e.code().to_string())
}

enum Work {
    Send(String),
    Fetch { path: String, into: PathBuf },
}

struct Job {
    id: String,
    work: Work,
    pc: PairedPc,
    max_upload_mb: u32,
    cancel: Arc<AtomicBool>,
    backend: Arc<dyn Backend>,
    emit: Emit,
}

/// What one attempt ended with: `retry` when another connection may continue it.
struct Failure {
    code: String,
    retry: bool,
}

impl From<SendError> for Failure {
    fn from(err: SendError) -> Self {
        Self {
            retry: matches!(
                err,
                SendError::Network(_) | SendError::Rejected(FileRejectReason::Busy)
            ),
            code: err.code(),
        }
    }
}

/// Throttled `transfer://progress` events of one job.
struct Meter<'a> {
    job: &'a Job,
    name: &'a str,
    last: Instant,
    /// Raised when an attempt moved data, so the retry window starts again.
    moved: Instant,
    sent: u64,
    /// The running attempt got as far as the file data.
    answered: bool,
}

impl Meter<'_> {
    fn update(&mut self, p: SendProgress) {
        self.answered = true;
        if p.sent > self.sent {
            self.moved = Instant::now();
        }
        let first = self.sent == 0 && p.sent == 0;
        self.sent = p.sent;
        if first || p.sent >= p.total || self.last.elapsed() >= PROGRESS_EVERY {
            self.last = Instant::now();
            (self.job.emit)(
                "transfer://progress",
                json!({"transfer_id": self.job.id, "name": self.name,
                       "sent": p.sent, "total": p.total}),
            );
        }
    }
}

impl Job {
    fn run(self) {
        let path = match &self.work {
            Work::Send(path) | Work::Fetch { path, .. } => path.as_str(),
        };
        let name = Path::new(path)
            .file_name()
            .map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned());
        let payload = match self.transfer(&name) {
            Ok(saved) => {
                json!({"transfer_id": self.id, "name": name, "ok": true, "saved": saved})
            }
            Err(code) => {
                json!({"transfer_id": self.id, "name": name, "ok": false, "error": code})
            }
        };
        (self.emit)("transfer://done", payload);
    }

    /// Repeats attempts while the connection is what failed; each continues the one before.
    /// The error value is the stable code shown in the UI.
    fn transfer(&self, name: &str) -> Result<Option<String>, String> {
        let mut meter = Meter {
            job: self,
            name,
            last: Instant::now(),
            moved: Instant::now(),
            sent: 0,
            answered: false,
        };
        // Once a connection worked, "cannot connect" is a drop too.
        let mut connected = false;
        // The connection dropped and no later attempt has moved data yet.
        let mut lost = false;
        loop {
            meter.answered = false;
            let failure = match self.attempt(&mut meter, &mut connected) {
                Ok(saved) => return Ok(saved),
                Err(failure) => failure,
            };
            lost &= !meter.answered;
            lost |= failure.retry && failure.code != FileRejectReason::Busy.code();
            // After data has moved, "no answer" means the PC is still starting up again, not
            // that someone ignored the question. A fetch refused right after a drop means the
            // viewer session is not back yet; a refusal of a running one is final.
            let waiting_for_viewer = lost
                && !meter.answered
                && matches!(self.work, Work::Fetch { .. })
                && failure.code == FileRejectReason::Denied.code();
            let retry = failure.retry
                || (meter.sent > 0
                    && (waiting_for_viewer || failure.code == FileRejectReason::NoAnswer.code()));
            if !(retry && connected && meter.moved.elapsed() < RETRY_FOR) {
                return Err(failure.code);
            }
            (self.emit)(
                "transfer://progress",
                json!({"transfer_id": self.id, "name": name, "retrying": true}),
            );
            let wait = Instant::now();
            while wait.elapsed() < RETRY_PAUSE {
                if self.cancel.load(Ordering::SeqCst) {
                    return Err(SendError::Cancelled.code());
                }
                std::thread::sleep(PROGRESS_EVERY);
            }
        }
    }

    fn attempt(
        &self,
        meter: &mut Meter<'_>,
        connected: &mut bool,
    ) -> Result<Option<String>, Failure> {
        let session =
            || open(self.backend.as_ref(), &self.pc).map_err(|code| Failure { code, retry: true });
        match &self.work {
            Work::Send(path) => {
                // Local checks first: a file over the limit never opens a connection.
                let id = Some(self.id.clone());
                let planned = plan(Path::new(path), Some(self.max_upload_mb), id)?;
                let mut session = session()?;
                *connected = true;
                if session.peer_capabilities().has(Capability::Files) {
                    send_plan(&mut session, &planned, &self.cancel, |p| meter.update(p))?;
                    return Ok(None);
                }
                // An older PC: one file at a time, from the start.
                *connected = false;
                let file = prepare(
                    Path::new(path),
                    self.max_upload_mb,
                    self.id.clone(),
                    &self.cancel,
                )?;
                send_prepared(&mut session, &file, &self.cancel, |p| meter.update(p))?;
                Ok(None)
            }
            Work::Fetch { path, into } => {
                let mut session = session()?;
                if !session.peer_capabilities().has(Capability::Files) {
                    return Err(Failure {
                        code: "old_version".to_string(),
                        retry: false,
                    });
                }
                *connected = true;
                let mut receiver = Receiver::new(into.clone(), self.max_upload_mb);
                let saved = fetch_into(
                    &mut session,
                    &mut receiver,
                    &self.id,
                    path,
                    &self.cancel,
                    |p| meter.update(p),
                )?;
                Ok(Some(saved.display().to_string()))
            }
        }
    }
}

#[cfg(test)]
#[path = "transfer_drop_tests.rs"]
mod drop_tests;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn inspect_reports_files_and_folders_and_skips_missing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bin");
        std::fs::write(&file, vec![0u8; 1234]).unwrap();
        let rows = inspect(&[
            file.to_string_lossy().into_owned(),
            dir.path().to_string_lossy().into_owned(),
            dir.path().join("gone").to_string_lossy().into_owned(),
        ]);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].name.as_str(), rows[0].size, rows[0].is_dir),
            ("a.bin", 1234, false)
        );
        assert!(rows[1].is_dir);
    }
}
