//! The agent side of "get this from the PC": runs in the process of the signed-in user, so the
//! panel can read exactly what that user can.

use crate::{check_remote_path, plan, send_plan, Handled, Link, Receiver, SendError, SendProgress};
use desk_protocol::{FileRejectReason, Message};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// A fetch the PC stops talking about for this long is given up.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);

/// Sends the file or folder at `path` as transfer `id` over `link`. A failure the panel does
/// not already know about is reported to it.
pub fn serve_fetch(
    link: &mut dyn Link,
    id: &str,
    path: &str,
    cancel: &AtomicBool,
) -> Result<(), SendError> {
    let checked = check_remote_path(path).ok_or_else(|| SendError::Failed("bad_path".into()));
    let outcome = checked
        .and_then(|path| plan(&path, None, Some(id.to_string())))
        .and_then(|plan| send_plan(link, &plan, cancel, |_| {}));
    if let Err(err) = &outcome {
        if !matches!(err, SendError::Rejected(_) | SendError::Network(_)) {
            let _ = link.send(&failure(id, &err.code()));
        }
    }
    outcome
}

/// The panel side: asks for `path` on the PC and stores it through `receiver`, returning where
/// it landed. After a lost connection, calling again with the same `id` continues.
pub fn fetch_into(
    link: &mut dyn Link,
    receiver: &mut Receiver,
    id: &str,
    path: &str,
    cancel: &AtomicBool,
    mut progress: impl FnMut(SendProgress),
) -> Result<PathBuf, SendError> {
    let outcome = receive(link, receiver, id, path, cancel, &mut progress);
    match &outcome {
        Ok(_) => {}
        Err(SendError::Network(_)) => receiver.suspend(),
        Err(err) => {
            if matches!(err, SendError::Cancelled) {
                let _ = link.send(&Message::FileCancel {
                    transfer_id: id.to_string(),
                });
            }
            receiver.abort();
        }
    }
    outcome
}

fn receive(
    link: &mut dyn Link,
    receiver: &mut Receiver,
    id: &str,
    path: &str,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(SendProgress),
) -> Result<PathBuf, SendError> {
    let net = |e: desk_error::DeskError| SendError::Network(e.to_string());
    link.send(&Message::FileFetch {
        transfer_id: id.to_string(),
        path: path.to_string(),
    })
    .map_err(net)?;
    let (mut total, mut done, mut size) = (0u64, 0u64, 0u64);
    let mut heard = Instant::now();
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(SendError::Cancelled);
        }
        let Some(msg) = link.recv(POLL).map_err(net)? else {
            if heard.elapsed() > IDLE_TIMEOUT {
                return Err(SendError::Network("no answer".to_string()));
            }
            continue;
        };
        if msg.transfer_id() != Some(id) {
            continue;
        }
        heard = Instant::now();
        match &msg {
            Message::FileBatch { bytes, .. } => total = *bytes,
            Message::FileOffer { size: s, .. } => size = *s,
            Message::FileReject { reason, .. } => return Err(SendError::Rejected(*reason)),
            Message::FileCancel { .. } => {
                return Err(SendError::Failed("cancelled_by_peer".to_string()))
            }
            Message::FileResult {
                ok: false, error, ..
            } => return Err(failed(error.clone())),
            _ => {}
        }
        if let Some(reply) = receiver.open(&msg) {
            link.send(&reply).map_err(net)?;
            if let Message::FileReject { reason, .. } = reply {
                return Err(SendError::Rejected(reason));
            }
            continue;
        }
        match receiver.handle(&msg) {
            Handled::Reply { reply } => {
                match &reply {
                    Message::FileResume { offset, .. } => progress(SendProgress {
                        sent: done + offset,
                        total,
                    }),
                    _ => done += size,
                }
                link.send(&reply).map_err(net)?;
            }
            Handled::Progress { written } => progress(SendProgress {
                sent: done + written,
                total,
            }),
            Handled::Saved { reply, path } => {
                link.send(&reply).map_err(net)?;
                return Ok(path);
            }
            Handled::Failed { reply } => {
                link.send(&reply).map_err(net)?;
                return Err(match reply {
                    Message::FileResult { error, .. } => failed(error),
                    _ => failed(None),
                });
            }
            Handled::Nothing => {}
        }
    }
}

fn failed(code: Option<String>) -> SendError {
    SendError::Failed(code.unwrap_or_else(|| "failed".to_string()))
}

/// The answer that refuses a fetch before anything was read.
#[must_use]
pub fn refuse_fetch(id: &str) -> Message {
    Message::FileReject {
        transfer_id: id.to_string(),
        reason: FileRejectReason::Denied,
    }
}

fn failure(id: &str, code: &str) -> Message {
    Message::FileResult {
        transfer_id: id.to_string(),
        ok: false,
        error: Some(code.to_string()),
    }
}

/// The answer to a [`Message::FileList`].
#[must_use]
pub fn listing(id: &str, path: &str) -> Message {
    let (entries, truncated, error) = match crate::list(path) {
        Ok((entries, truncated)) => (entries, truncated, None),
        Err(code) => (Vec::new(), false, Some(code.to_string())),
    };
    Message::FileListing {
        transfer_id: id.to_string(),
        path: path.to_string(),
        entries,
        truncated,
        error,
    }
}
