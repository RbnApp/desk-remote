//! A panel looking at, and fetching from, this PC's files. The service only decides and relays:
//! the files are read by the signed-in user's helper (in this process when the panel itself
//! hosts), so a panel never sees more than that user does.

use crate::hub::Hub;
use crate::pace::Pacer;
use crate::transfer::{drain, give_way};
use desk_error::{DeskError, DeskResult};
use desk_ipc::{IpcMessage, PeerActivityKind};
use desk_protocol::{FileRejectReason, Message};
use desk_transfer::{listing, refuse_fetch, serve_fetch, Link};
use desk_transport::Session;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the helper may take to list a folder.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// A fetch in which neither side says anything for this long is abandoned.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest wait of one relay round for the helper; also how quickly the panel is heard.
const SLICE: Duration = Duration::from_millis(5);

/// Serves one connection whose first message was `FileList` or `FileFetch`.
pub(crate) fn serve(
    session: &mut Session,
    hub: &Arc<Hub>,
    stop: &AtomicBool,
    request: Message,
    peer_name: &str,
    device_id: &str,
) -> DeskResult<()> {
    let id = request.transfer_id().unwrap_or_default().to_string();
    let allowed = || !stop.load(Ordering::SeqCst) && hub.remote_files_open(device_id);
    let result = match &request {
        Message::FileList { path, .. } => {
            let answer = if !allowed() {
                refused_listing(&id, path, "not_allowed")
            } else if hub.consent_gate_enabled() {
                listing(&id, path)
            } else {
                list_through_helper(hub, &id, request.clone())
                    .unwrap_or_else(|| refused_listing(&id, path, "no_answer"))
            };
            session.send(&answer)
        }
        Message::FileFetch { path, .. } => {
            let state = hub.transfers();
            let slot = state.claim(&id);
            if !allowed() {
                session.send(&refuse_fetch(&id))
            } else if slot.is_none() {
                session.send(&reject(&id, FileRejectReason::Busy))
            } else {
                // Every fetch is named on the tray and in the audit log.
                hub.record_peer_activity(PeerActivityKind::FileFetched, peer_name, &shown(path));
                if hub.consent_gate_enabled() {
                    let mut link = Gated {
                        session,
                        allowed: &allowed,
                        hub,
                        pacer: Pacer::default(),
                    };
                    let cancel = AtomicBool::new(false);
                    if let Err(err) = serve_fetch(&mut link, &id, path, &cancel) {
                        tracing::info!(code = %err.code(), "fetch ended early");
                    }
                    Ok(())
                } else {
                    relay(session, hub, &id, request.clone(), &allowed)
                }
            }
        }
        _ => Ok(()),
    };
    drain(session);
    result
}

/// The path as logged and shown: control characters dropped, the end kept.
fn shown(path: &str) -> String {
    let chars: Vec<char> = path.chars().filter(|c| !c.is_control()).collect();
    chars[chars.len().saturating_sub(120)..].iter().collect()
}

fn reject(id: &str, reason: FileRejectReason) -> Message {
    Message::FileReject {
        transfer_id: id.to_string(),
        reason,
    }
}

fn refused_listing(id: &str, path: &str, code: &str) -> Message {
    Message::FileListing {
        transfer_id: id.to_string(),
        path: path.to_string(),
        entries: Vec::new(),
        truncated: false,
        error: Some(code.to_string()),
    }
}

fn list_through_helper(hub: &Hub, id: &str, request: Message) -> Option<Message> {
    let state = hub.transfers();
    let replies = state.open_route(id);
    let answer = hub
        .send_to_helper(&IpcMessage::Wire(request))
        .then(|| replies.recv_timeout(LIST_TIMEOUT).ok())
        .flatten();
    state.close_route(id);
    answer
}

/// Moves a fetch between the panel and the helper. The helper only reads on as its bytes leave
/// for the panel, so a slow link never piles a file up in this process.
fn relay(
    session: &mut Session,
    hub: &Hub,
    id: &str,
    request: Message,
    allowed: &dyn Fn() -> bool,
) -> DeskResult<()> {
    let state = hub.transfers();
    let replies = state.open_route(id);
    let to_helper = |msg: IpcMessage| hub.send_to_helper(&msg);
    let outcome = (|| {
        if !to_helper(IpcMessage::Wire(request)) {
            return session.send(&reject(id, FileRejectReason::NoAnswer));
        }
        let mut last = Instant::now();
        let mut pacer = Pacer::default();
        while allowed() && last.elapsed() < IDLE_TIMEOUT {
            match replies.recv_timeout(SLICE) {
                Ok(reply) => {
                    last = Instant::now();
                    session.send(&reply)?;
                    if let Message::FileChunk { data, .. } = &reply {
                        give_way(&mut pacer, hub, data.len());
                        to_helper(IpcMessage::FileCredit {
                            transfer_id: id.to_string(),
                            bytes: u32::try_from(data.len()).unwrap_or(u32::MAX),
                        });
                        continue;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            match session.recv_timeout(Duration::from_millis(1)) {
                Ok(Some(msg)) if msg.transfer_id() == Some(id) => {
                    last = Instant::now();
                    to_helper(IpcMessage::Wire(msg));
                }
                Ok(_) => {}
                // The panel is done, or gone.
                Err(_) => return Ok(()),
            }
        }
        if !allowed() {
            session.send(&refuse_fetch(id))?;
        }
        Ok(())
    })();
    to_helper(IpcMessage::FileSuspended {
        transfer_id: id.to_string(),
    });
    state.close_route(id);
    outcome
}

/// The session of an in-process fetch: nothing more leaves once the permission is gone.
struct Gated<'a> {
    session: &'a mut Session,
    allowed: &'a dyn Fn() -> bool,
    hub: &'a Hub,
    pacer: Pacer,
}

impl Link for Gated<'_> {
    fn send(&mut self, msg: &Message) -> DeskResult<()> {
        if !(self.allowed)() {
            return Err(DeskError::Protocol("file access was withdrawn".to_string()));
        }
        self.session.send(msg)?;
        if let Message::FileChunk { data, .. } = msg {
            give_way(&mut self.pacer, self.hub, data.len());
        }
        Ok(())
    }

    fn recv(&mut self, timeout: Duration) -> DeskResult<Option<Message>> {
        self.session.recv_timeout(timeout)
    }
}
