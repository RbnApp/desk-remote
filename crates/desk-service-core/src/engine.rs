//! Network side: accepts viewer connections, authenticates them and bridges them to the hub.

use crate::hub::{Hub, ViewerId};
use crate::link_rate::LinkEstimator;
use crate::outbox::Outbox;
use desk_error::DeskResult;
use desk_protocol::Message;
use desk_transport::{Listener, Session, SessionWriter};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a fresh connection may stay silent before it is treated as a viewer.
const FIRST_MESSAGE_WAIT: Duration = Duration::from_millis(500);
/// How often the writer of a watching viewer checks for the end of the connection.
const WATCH_SLICE: Duration = Duration::from_millis(5);
/// How often the link is probed while a transfer runs, so it can give way on a still screen.
const PROBE_EVERY: Duration = Duration::from_millis(100);
/// The same while a viewer is connected but not watching.
const IDLE_SLICE: Duration = Duration::from_millis(100);

/// Most connections that may sit in the (unauthenticated) handshake at the same time.
/// A handshake lasts seconds at most, so legitimate use never comes close; the limit keeps
/// a flood of idle sockets from exhausting threads. Authenticated viewers are not counted.
pub const MAX_PENDING_HANDSHAKES: usize = 16;

/// Releases one handshake slot when dropped (also on early error return or panic).
struct PendingSlot(Arc<AtomicUsize>);

impl PendingSlot {
    /// Takes a slot unless `limit` handshakes are already pending.
    fn acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let taken = counter.fetch_add(1, Ordering::SeqCst);
        if taken >= limit {
            counter.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self(Arc::clone(counter)))
    }
}

impl Drop for PendingSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Accept loop; returns when `stop` is set (the caller wakes the listener).
pub fn accept_loop(listener: &Listener, hub: &Arc<Hub>, stop: &Arc<AtomicBool>) {
    accept_loop_limited(listener, hub, stop, MAX_PENDING_HANDSHAKES);
}

fn accept_loop_limited(
    listener: &Listener,
    hub: &Arc<Hub>,
    stop: &Arc<AtomicBool>,
    pending_limit: usize,
) {
    let pending = Arc::new(AtomicUsize::new(0));
    loop {
        let session = listener.accept();
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match session {
            Ok(session) => {
                let Some(slot) = PendingSlot::acquire(&pending, pending_limit) else {
                    tracing::warn!(
                        peer = %session.peer_addr(),
                        limit = pending_limit,
                        "too many pending handshakes, connection closed"
                    );
                    continue;
                };
                let hub = Arc::clone(hub);
                let stop = Arc::clone(stop);
                let spawned = std::thread::Builder::new()
                    .name("desk-viewer".to_string())
                    .spawn(move || {
                        if let Err(e) = serve_viewer(session, &hub, &stop, slot) {
                            tracing::info!(error = %e, "viewer connection ended");
                        }
                    });
                if let Err(e) = spawned {
                    tracing::error!(error = %e, "cannot start viewer thread");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "accept failed");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn serve_viewer(
    mut session: Session,
    hub: &Arc<Hub>,
    stop: &Arc<AtomicBool>,
    slot: PendingSlot,
) -> DeskResult<()> {
    let peer = session.peer_addr();
    // The pairing state is locked only for the short steps inside the handshake, never
    // while waiting for the peer, so one stalled client cannot block the others.
    session.authenticate_as_host(hub.pairing(), hub.identity())?;
    drop(slot);
    let device_id = session.peer_device_id().unwrap_or_default();
    if device_id == hub.identity().device_id() {
        return Err(desk_error::DeskError::Transport(
            "cannot connect to self".to_string(),
        ));
    }
    tracing::info!(%peer, device = %device_id, "viewer authenticated");
    let host_pc_name = hub.control().device_name();
    session.send(&Message::Hello {
        device_id: hub.identity().device_id(),
        version: desk_version::CURRENT.to_string(),
        peer_name: Some(host_pc_name),
    })?;
    let peer_name = session.peer_name().map(str::to_string);
    let shown_name = peer_name.clone().unwrap_or_else(|| "?".to_string());
    // A file sender announces itself with its first message; everyone else is a viewer.
    // Deciding before registration keeps a transfer from raising a viewer consent prompt.
    let first = session.recv_timeout(FIRST_MESSAGE_WAIT)?;
    if first.as_ref().is_some_and(|m| m.transfer_id().is_some()) {
        let sender = peer_name.as_deref().unwrap_or("?");
        return match first {
            Some(request @ (Message::FileList { .. } | Message::FileFetch { .. })) => {
                crate::remote::serve(&mut session, hub, stop, request, sender, &device_id)
            }
            Some(offer) => crate::transfer::serve(&mut session, hub, stop, offer, sender),
            None => Ok(()),
        };
    }
    // "Remove my pairing": acts on this authenticated device only, then the link ends.
    if matches!(first, Some(Message::Unpair)) {
        hub.unpair_device(&device_id);
        return Ok(());
    }
    let peer_fingerprint = session.peer_fingerprint();
    // The paired panel is let in without a question: leave a trace and tell the PC's user.
    hub.record_peer_connected(&device_id, &shown_name);
    let (id, rx) = hub.register_viewer_full(
        &device_id,
        &peer.to_string(),
        peer_name.as_deref(),
        peer_fingerprint.as_deref(),
    );
    if let Some(req) = hub.pending_request() {
        hub.spawn_consent_timeout(req.request_id, id);
    }
    let result = bridge(session, hub, stop, id, rx, first);
    hub.remove_viewer(id);
    hub.peer_link_closed(&device_id);
    result
}

/// What the reading side of a viewer connection needs.
struct Inbound {
    hub: Arc<Hub>,
    id: ViewerId,
    link: Arc<Mutex<LinkEstimator>>,
    watching: AtomicBool,
    /// Set by whichever side notices the end first.
    gone: AtomicBool,
}

impl Inbound {
    fn handle(&self, msg: Message) {
        match msg {
            Message::ViewerJoin => {
                self.watching.store(true, Ordering::SeqCst);
                self.hub.viewer_join(self.id);
            }
            Message::ViewerLeave => {
                self.watching.store(false, Ordering::SeqCst);
                self.hub.viewer_leave(self.id);
            }
            Message::Ping { ts } => self.hub.send_to_viewer(self.id, Message::Pong { ts }),
            // The echo of a probe sent behind a video frame.
            Message::Pong { ts } => {
                if let Ok(mut link) = self.link.lock() {
                    link.on_echo(Instant::now(), ts);
                }
                self.hub.update_rate();
            }
            m @ (Message::InputEvent(_)
            | Message::RequestKeyframe
            | Message::Clipboard(_)
            | Message::SelectMonitor { .. }
            | Message::SystemAction(_)) => self.hub.forward_from_viewer(self.id, m),
            _ => {}
        }
    }
}

/// Reads and writes on separate threads, so input never waits for video to be sent.
fn bridge(
    session: Session,
    hub: &Arc<Hub>,
    stop: &Arc<AtomicBool>,
    id: ViewerId,
    rx: Receiver<Message>,
    first: Option<Message>,
) -> DeskResult<()> {
    let Some(link) = hub.viewer_link(id) else {
        return Ok(());
    };
    let inbound = Arc::new(Inbound {
        hub: Arc::clone(hub),
        id,
        link,
        watching: AtomicBool::new(false),
        gone: AtomicBool::new(false),
    });
    let (mut reader, mut writer) = session.split()?;
    if let Some(msg) = first {
        inbound.handle(msg);
    }
    let shared = Arc::clone(&inbound);
    std::thread::Builder::new()
        .name("desk-viewer-read".to_string())
        .spawn(move || {
            while !shared.gone.load(Ordering::SeqCst) {
                match reader.recv() {
                    Ok(msg) if !shared.gone.load(Ordering::SeqCst) => shared.handle(msg),
                    Ok(_) => break,
                    Err(e) => {
                        tracing::debug!(error = %e, "viewer read ended");
                        break;
                    }
                }
            }
            shared.gone.store(true, Ordering::SeqCst);
        })
        .map_err(desk_error::DeskError::Io)?;
    let result = write_loop(&mut writer, stop, &inbound, &rx);
    inbound.gone.store(true, Ordering::SeqCst);
    writer.shutdown();
    result
}

fn write_loop(
    writer: &mut SessionWriter,
    stop: &AtomicBool,
    inbound: &Inbound,
    rx: &Receiver<Message>,
) -> DeskResult<()> {
    // A probe on the still empty link: the delay every later one is compared with.
    if let Some(ts) = inbound
        .link
        .lock()
        .ok()
        .map(|mut l| l.on_sent(Instant::now(), 0))
    {
        writer.send(&Message::Ping { ts })?;
    }
    let mut outbox = Outbox::default();
    let mut probed = Instant::now();
    let queue = |outbox: &mut Outbox, msg| {
        if outbox.push(msg) {
            inbound
                .hub
                .forward_from_viewer(inbound.id, Message::RequestKeyframe);
        }
    };
    while !stop.load(Ordering::SeqCst) && !inbound.gone.load(Ordering::SeqCst) {
        let slice = if inbound.watching.load(Ordering::SeqCst) {
            WATCH_SLICE
        } else {
            IDLE_SLICE
        };
        if probed.elapsed() >= PROBE_EVERY
            && inbound.watching.load(Ordering::SeqCst)
            && inbound.hub.transfers().busy()
        {
            probed = Instant::now();
            if let Ok(ts) = inbound.link.lock().map(|mut l| l.on_sent(probed, 0)) {
                writer.send(&Message::Ping { ts })?;
            }
        }
        let mut closed = false;
        match rx.recv_timeout(slice) {
            Ok(msg) => queue(&mut outbox, msg),
            Err(RecvTimeoutError::Timeout) => {}
            // The hub dropped this viewer ("disconnect all"): the queue is flushed.
            Err(RecvTimeoutError::Disconnected) => closed = true,
        }
        loop {
            while let Ok(msg) = rx.try_recv() {
                queue(&mut outbox, msg);
            }
            let Some(msg) = outbox.pop() else {
                break;
            };
            write(writer, inbound, &msg)?;
        }
        if closed {
            break;
        }
    }
    Ok(())
}

/// Sends one message; a video frame is followed by a probe that measures the link.
fn write(writer: &mut SessionWriter, inbound: &Inbound, msg: &Message) -> DeskResult<()> {
    let probe = match msg {
        Message::VideoFrame { data, .. } => inbound
            .link
            .lock()
            .ok()
            .map(|mut link| link.on_sent(Instant::now(), data.len())),
        _ => None,
    };
    writer.send(msg)?;
    if let Some(ts) = probe {
        writer.send(&Message::Ping { ts })?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use desk_crypto::{DeviceIdentity, PairingManager, TrustStore};
    use desk_ipc::IpcMessage;
    use desk_protocol::ClipboardMessage;
    use desk_transport::{connect, PeerTarget};

    struct Rig {
        hub: Arc<Hub>,
        port: u16,
        stop: Arc<AtomicBool>,
        listener: Arc<Listener>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Rig {
        fn start(limit: usize) -> DeskResult<Self> {
            let hub = Arc::new(Hub::new(DeviceIdentity::generate()?, PairingManager::new()));
            let listener = Arc::new(Listener::bind_loopback(0)?);
            let port = listener.local_port()?;
            let stop = Arc::new(AtomicBool::new(false));
            let (l, h, s) = (Arc::clone(&listener), Arc::clone(&hub), Arc::clone(&stop));
            let thread = std::thread::spawn(move || accept_loop_limited(&l, &h, &s, limit));
            Ok(Self {
                hub,
                port,
                stop,
                listener,
                thread: Some(thread),
            })
        }

        /// A connection that never sends its preamble: the host waits in the handshake.
        fn stalled_client(&self) -> DeskResult<Session> {
            connect(PeerTarget::loopback(self.port))
        }

        /// A well-behaved first-time pairing with `code`.
        fn pair_with(&self, code: &str) -> DeskResult<Duration> {
            let dir = tempfile::tempdir().map_err(desk_error::DeskError::Io)?;
            let mut trust = TrustStore::open(&dir.path().join("trust.json"))?;
            let identity = DeviceIdentity::generate()?;
            let started = Instant::now();
            let mut session = self.stalled_client()?;
            session.authenticate_as_client(&identity, &mut trust, Some(code))?;
            Ok(started.elapsed())
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            self.listener.wake();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    #[test]
    fn a_stalled_handshake_does_not_block_another_viewer_from_pairing() -> DeskResult<()> {
        let rig = Rig::start(MAX_PENDING_HANDSHAKES)?;
        let code = rig.hub.with_pairing(PairingManager::create_pairing_code)?;
        let _stalled = rig.stalled_client()?;
        std::thread::sleep(Duration::from_millis(300)); // the stalled one is in the host
        let took = rig.pair_with(&code)?;
        assert!(
            took < Duration::from_secs(5),
            "second viewer waited {took:?} for the stalled handshake"
        );
        Ok(())
    }

    #[test]
    fn connections_beyond_the_pending_limit_are_refused_and_slots_are_freed() -> DeskResult<()> {
        let rig = Rig::start(2)?;
        let code = rig.hub.with_pairing(PairingManager::create_pairing_code)?;
        let first = rig.stalled_client()?;
        let _second = rig.stalled_client()?;
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            rig.pair_with(&code).is_err(),
            "a third pending connection must be closed by the host"
        );
        drop(first);
        std::thread::sleep(Duration::from_millis(500)); // the host sees EOF and frees the slot
        assert!(
            rig.pair_with(&code).is_ok(),
            "a freed slot must accept a new viewer"
        );
        Ok(())
    }

    /// The reading thread of a real connection must hand clipboard messages to the hub; a
    /// missing arm there compiles fine and silently ends the shared clipboard.
    #[test]
    fn clipboard_messages_of_a_real_connection_reach_the_hub() -> DeskResult<()> {
        let rig = Rig::start(MAX_PENDING_HANDSHAKES)?;
        let (service_end, helper) = crate::hub::tests::pipe_pair()?;
        rig.hub.attach_helper(service_end);
        let code = rig.hub.with_pairing(PairingManager::create_pairing_code)?;
        let dir = tempfile::tempdir().map_err(desk_error::DeskError::Io)?;
        let mut trust = TrustStore::open(&dir.path().join("trust.json"))?;
        let mut session = rig.stalled_client()?;
        session.authenticate_as_client(&DeviceIdentity::generate()?, &mut trust, Some(&code))?;
        let text = |t: &str| Message::Clipboard(ClipboardMessage::Text(t.to_string()));
        session.send(&Message::ViewerJoin)?;
        session.send(&Message::Clipboard(ClipboardMessage::Share(true)))?;
        session.send(&text("from the panel"))?;

        let wanted = IpcMessage::Wire(text("from the panel"));
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < until, "the text never reached the helper");
            if helper.recv_timeout(Duration::from_millis(100))? == Some(wanted.clone()) {
                break;
            }
        }
        rig.hub
            .on_user_helper_message(IpcMessage::Wire(text("from the PC")));
        loop {
            assert!(Instant::now() < until, "the text never reached the panel");
            if session.recv_timeout(Duration::from_millis(100))? == Some(text("from the PC")) {
                break;
            }
        }
        Ok(())
    }

    #[test]
    fn self_connection_is_rejected() -> DeskResult<()> {
        let rig = Rig::start(MAX_PENDING_HANDSHAKES)?;
        let code = rig.hub.with_pairing(PairingManager::create_pairing_code)?;
        let mut session = rig.stalled_client()?;
        let dir = tempfile::tempdir().map_err(desk_error::DeskError::Io)?;
        let mut trust = TrustStore::open(&dir.path().join("trust.json"))?;
        // Client uses the SAME identity as the host!
        let host_identity = rig.hub.identity().clone();
        let auth_res = session.authenticate_as_client(&host_identity, &mut trust, Some(&code));
        // Should either fail authentication or host immediately closes connection
        if auth_res.is_ok() {
            // If handshake finished, receiving next message should be Err because host rejected
            let msg = session.recv_timeout(Duration::from_millis(500));
            assert!(msg.is_err() || msg.unwrap().is_none());
        }
        Ok(())
    }
}
