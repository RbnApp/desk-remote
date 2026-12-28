//! Routing core between authenticated viewers (network) and the session helper (IPC).
//!
//! Frames flow helper -> hub -> every joined viewer; input and viewer lifecycle flow
//! viewer -> hub -> helper. The hub owns no sockets and no processes, which keeps the
//! routing rules unit-testable.

use crate::control::Control;
use crate::link_rate::{LinkEstimator, Load, Rate};
use crate::transfer::TransferState;
use desk_crypto::{DeviceIdentity, PairingManager, PAIRING_CODE_TTL};
use desk_ipc::{
    IpcConnection, IpcMessage, PairedPeerInfo, PeerActivityKind, ServiceStart, SettingChange,
};
use desk_protocol::{ClipboardMessage, Message, NoticeKind, SystemAction, CLIPBOARD_TEXT_MAX};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Frames queued per viewer before the slowest viewer starts dropping (and asks for an IDR).
const VIEWER_QUEUE: usize = 90;

/// Identifies one authenticated viewer connection inside the hub.
pub type ViewerId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    View,
    Control,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerConsent {
    Pending,
    Granted(SessionMode),
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConsentRequest {
    pub request_id: String,
    pub peer_name: String,
    pub fingerprint: String,
    pub known: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveSessionInfo {
    pub peer_name: String,
    pub fingerprint: String,
    pub mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsentEvent {
    Request(ConsentRequest),
    Session(ActiveSessionInfo),
    Ended { reason: String },
}

pub type ConsentListener = Arc<dyn Fn(ConsentEvent) + Send + Sync + 'static>;

struct Viewer {
    device_id: String,
    tx: SyncSender<Message>,
    joined: bool,
    wants_join: bool,
    consent: ViewerConsent,
    peer_name: String,
    fingerprint: String,
    request_id: Option<String>,
    link: Arc<Mutex<LinkEstimator>>,
    /// The panel takes part in the shared clipboard right now (its setting and focused tab).
    shares_clipboard: bool,
}

/// One connected helper.
struct HelperLink {
    token: u64,
    conn: IpcConnection,
    /// Video rate this helper applies: the last one sent over this connection. A new
    /// connection is a new helper process, which starts without a limit.
    rate: Rate,
}

impl HelperLink {
    fn new(token: u64, conn: IpcConnection) -> Self {
        Self {
            token,
            conn,
            rate: Rate::default(),
        }
    }
}

#[derive(Default)]
struct State {
    viewers: HashMap<ViewerId, Viewer>,
    helper: Option<HelperLink>,
    /// SYSTEM helper that captures and drives the secure desktop (UAC prompt, lock screen).
    secure: Option<HelperLink>,
    last_config: Option<Message>,
    /// Screen a viewer asked for, replayed to a helper that (re)connects.
    selected_screen: Option<String>,
    /// Settings > Security: remote access ends while the screen is locked (nobody at the PC).
    deny_unattended: bool,
    /// Settings > Security "Shared clipboard" is off (inverted so the default is on).
    clipboard_off: bool,
    remote_files_off: bool,
    session_locked: bool,
    helper_locked: bool,
    no_display: bool,
    pending_request: Option<ConsentRequest>,
    active_session: Option<ActiveSessionInfo>,
    next_req_id: u64,
}

impl State {
    fn available(&self) -> bool {
        // A locked screen or UAC prompt does not make the PC unavailable: the secure-desktop
        // helper shows it (DAPP-118), so the viewer's link never drops for it.
        self.helper.is_some() && !self.no_display && !self.unattended_denied()
    }

    /// The screen is locked and the user does not allow remote access in that state.
    fn unattended_denied(&self) -> bool {
        self.deny_unattended && self.session_locked
    }

    /// The user's desktop cannot be captured right now (lock screen, UAC prompt).
    fn secure_wanted(&self) -> bool {
        (self.session_locked && !self.deny_unattended) || self.helper_locked
    }

    /// The secure-desktop helper is the one the viewers watch and drive.
    fn secure_active(&self) -> bool {
        self.secure.is_some() && self.secure_wanted()
    }

    /// Whether copied text may move between this PC and `viewer`: the setting is on, the
    /// session is in front with control, and the user's own desktop is the one in use.
    fn clipboard_open(&self, viewer: &Viewer, view_only: bool) -> bool {
        !(self.clipboard_off || view_only || self.session_locked || self.helper_locked)
            && viewer.joined
            && viewer.shares_clipboard
            && matches!(viewer.consent, ViewerConsent::Granted(SessionMode::Control))
    }

    /// Whether the panel `device_id` may look at and fetch this PC's files: the setting is on
    /// and it has an open session with control, with the user's own desktop unlocked. A session
    /// whose picture is paused (`ViewerLeave`, a background tab) is still open; one that never
    /// asked to watch is not a session.
    fn remote_files_open(&self, device_id: &str, view_only: bool) -> bool {
        !(self.remote_files_off || view_only || self.session_locked || self.helper_locked)
            && self.viewers.values().any(|v| {
                v.device_id == device_id
                    && v.wants_join
                    && matches!(v.consent, ViewerConsent::Granted(SessionMode::Control))
            })
    }

    /// Link that carries picture and input right now.
    fn media_link(&mut self) -> Option<&mut HelperLink> {
        if self.secure_active() {
            self.secure.as_mut()
        } else {
            self.helper.as_mut()
        }
    }

    fn media(&mut self) -> Option<IpcConnection> {
        self.media_link().map(|l| l.conn.clone())
    }

    /// Every connected helper (viewer counts must stay right on both).
    fn links(&self) -> Vec<IpcConnection> {
        self.helper
            .iter()
            .chain(self.secure.iter())
            .map(|l| l.conn.clone())
            .collect()
    }

    fn status(&self) -> Message {
        Message::Status {
            online: self.available(),
            latency_ms: 0,
        }
    }

    fn joined_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .viewers
            .values()
            .filter(|v| v.joined && matches!(v.consent, ViewerConsent::Granted(_)))
            .map(|v| v.device_id.clone())
            .collect();
        ids.sort();
        ids
    }

    fn broadcast(&self, msg: &Message) -> bool {
        let mut dropped = false;
        for viewer in self
            .viewers
            .values()
            .filter(|v| v.joined && matches!(v.consent, ViewerConsent::Granted(_)))
        {
            if let Err(TrySendError::Full(_)) = viewer.tx.try_send(msg.clone()) {
                dropped = true;
            }
        }
        dropped
    }
}

/// Tells a refused panel that the PC's user said no, so it does not reconnect by itself.
fn refuse(tx: &SyncSender<Message>) {
    let _ = tx.try_send(Message::Status {
        online: false,
        latency_ms: 0,
    });
    let _ = tx.try_send(Message::Notice {
        kind: NoticeKind::DisconnectedByHost,
    });
}

/// Shared service state: viewers, the helper link and pairing.
pub struct Hub {
    state: Mutex<State>,
    /// Held from choosing a video rate until it is written, so two threads cannot deliver
    /// their rates in the wrong order. Taken before `state`, never while holding it.
    rate_gate: Mutex<()>,
    pairing: Mutex<PairingManager>,
    identity: DeviceIdentity,
    control: Arc<Control>,
    next_id: AtomicU64,
    consent_gate_enabled: bool,
    consent_listener: Mutex<Option<ConsentListener>>,
    /// Called when the tray asks for an update check (set by the agent's self-update).
    update_handler: Mutex<Option<UpdateHandler>>,
    /// Raises Ctrl+Alt+Del in service mode; a field so a test never reaches Windows.
    secure_attention: Mutex<fn() -> Option<NoticeKind>>,
    /// Saves an accepted setting (set by the host); `false` = it could not be saved or applied.
    settings_handler: Mutex<Option<SettingsHandler>>,
    transfers: TransferState,
    /// Connection sessions of paired panels, so the tray balloon shows once per session (DAPP-119).
    sessions: Mutex<HashMap<String, PanelSession>>,
}

/// A panel stays in the same connection session while it has a live link or comes back within
/// this time (reconnect attempts, network flaps). After it, a new connection is a new session.
const SESSION_GRACE: Duration = Duration::from_secs(120);

/// Live links of one paired panel and when the last one ended.
#[derive(Default)]
struct PanelSession {
    live: usize,
    last_gone: Option<std::time::Instant>,
}

/// Reacts to a tray "check for updates" click; must return quickly (it runs on the IPC thread).
pub type UpdateHandler = Arc<dyn Fn() + Send + Sync>;

/// Saves one accepted Settings change (service config file, service start type).
pub type SettingsHandler = Arc<dyn Fn(&SettingChange) -> bool + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Hub {
    #[must_use]
    pub fn new(identity: DeviceIdentity, pairing: PairingManager) -> Self {
        Self::new_with_options(identity, pairing, false)
    }

    #[must_use]
    pub fn new_with_options(
        identity: DeviceIdentity,
        pairing: PairingManager,
        consent_gate: bool,
    ) -> Self {
        Self {
            state: Mutex::new(State::default()),
            rate_gate: Mutex::new(()),
            pairing: Mutex::new(pairing),
            identity,
            control: Arc::new(Control::default()),
            next_id: AtomicU64::new(1),
            consent_gate_enabled: consent_gate,
            consent_listener: Mutex::new(None),
            update_handler: Mutex::new(None),
            secure_attention: Mutex::new(crate::sas::raise),
            settings_handler: Mutex::new(None),
            transfers: TransferState::default(),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Counts a new link of `device_id`; `true` when it opens a new connection session.
    fn session_opened(&self, device_id: &str, now: std::time::Instant) -> bool {
        let mut map = lock(&self.sessions);
        let entry = map.entry(device_id.to_string()).or_default();
        let fresh = entry.live == 0
            && entry
                .last_gone
                .map_or(true, |t| now.saturating_duration_since(t) >= SESSION_GRACE);
        entry.live += 1;
        entry.last_gone = None;
        fresh
    }

    /// A link of `device_id` ended; the session ends once none is left and the grace passes.
    pub fn peer_link_closed(&self, device_id: &str) {
        self.session_closed(device_id, std::time::Instant::now());
    }

    fn session_closed(&self, device_id: &str, now: std::time::Instant) {
        let mut map = lock(&self.sessions);
        if let Some(entry) = map.get_mut(device_id) {
            entry.live = entry.live.saturating_sub(1);
            if entry.live == 0 {
                entry.last_gone = Some(now);
            }
        }
    }

    /// Whether the consent gate is enabled for this hub.
    #[must_use]
    pub fn consent_gate_enabled(&self) -> bool {
        self.consent_gate_enabled
    }

    /// Subscribes a listener to consent lifecycle events.
    pub fn set_consent_listener(&self, listener: Option<ConsentListener>) {
        *lock(&self.consent_listener) = listener;
    }

    /// Registers what happens when the tray asks for an update check.
    /// Registers what persists an accepted setting (the host owns the files and the SCM).
    pub fn set_settings_handler(&self, handler: Option<SettingsHandler>) {
        *lock(&self.settings_handler) = handler;
    }

    /// Applies Settings > Security "remote access while the screen is locked".
    pub fn set_allow_unattended(&self, allow: bool) {
        self.update_availability(|st| st.deny_unattended = !allow);
    }

    /// Applies Settings > Security "Shared clipboard".
    pub fn set_remote_files(&self, on: bool) {
        lock(&self.state).remote_files_off = !on;
    }

    /// See `State::remote_files_open`.
    pub(crate) fn remote_files_open(&self, device_id: &str) -> bool {
        let view_only = self.control.view_only();
        lock(&self.state).remote_files_open(device_id, view_only)
    }

    /// Turns the shared clipboard of this PC on or off.
    pub fn set_shared_clipboard(&self, on: bool) {
        lock(&self.state).clipboard_off = !on;
    }

    /// A panel's clipboard message: its opt in or out, or text for this PC's clipboard. Text
    /// only ever goes to the user helper, never to the secure-desktop one.
    fn clipboard_from_viewer(&self, id: ViewerId, message: ClipboardMessage) {
        let view_only = self.control.view_only();
        let helper = {
            let mut st = lock(&self.state);
            if let ClipboardMessage::Share(on) = message {
                if let Some(viewer) = st.viewers.get_mut(&id) {
                    viewer.shares_clipboard = on;
                }
                return;
            }
            let open = st
                .viewers
                .get(&id)
                .is_some_and(|v| st.clipboard_open(v, view_only));
            st.helper.as_ref().filter(|_| open).map(|l| l.conn.clone())
        };
        let ClipboardMessage::Text(text) = &message else {
            return;
        };
        if text.len() > CLIPBOARD_TEXT_MAX {
            return;
        }
        if let Some(conn) = helper {
            tracing::debug!(bytes = text.len(), "clipboard: panel to PC");
            let _ = conn.send(&IpcMessage::Wire(Message::Clipboard(message)));
        }
    }

    /// The user copied something on this PC: to every panel that shares right now.
    fn clipboard_from_helper(&self, message: ClipboardMessage) {
        if matches!(message, ClipboardMessage::Share(_)) {
            return;
        }
        if let ClipboardMessage::Text(text) = &message {
            if text.len() > CLIPBOARD_TEXT_MAX {
                return;
            }
            tracing::debug!(bytes = text.len(), "clipboard: PC to panel");
        }
        let view_only = self.control.view_only();
        let st = lock(&self.state);
        let wire = Message::Clipboard(message);
        for viewer in st.viewers.values() {
            if st.clipboard_open(viewer, view_only) && viewer.tx.try_send(wire.clone()).is_err() {
                tracing::debug!("clipboard update dropped for a slow panel");
            }
        }
    }

    pub fn set_update_handler(&self, handler: Option<UpdateHandler>) {
        *lock(&self.update_handler) = handler;
    }

    fn emit_consent_event(&self, event: ConsentEvent) {
        let cb = lock(&self.consent_listener).clone();
        if let Some(cb) = cb {
            cb(event);
        }
    }

    /// File transfer bookkeeping (limit, received folder, offer listener, answers).
    #[must_use]
    pub fn transfers(&self) -> &TransferState {
        &self.transfers
    }

    #[must_use]
    pub fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    /// Tray-menu controls (watch-only switch, port, tailnet report).
    #[must_use]
    pub fn control(&self) -> &Arc<Control> {
        &self.control
    }

    /// The shared pairing state; handshakes lock it only for short steps.
    #[must_use]
    pub fn pairing(&self) -> &Mutex<PairingManager> {
        &self.pairing
    }

    /// Runs `f` with the pairing manager locked (handshakes, code creation).
    pub fn with_pairing<R>(&self, f: impl FnOnce(&mut PairingManager) -> R) -> R {
        f(&mut lock(&self.pairing))
    }

    // ---- viewers ----

    /// Registers an authenticated viewer; frames for it arrive on the returned receiver.
    pub fn register_viewer(&self, device_id: &str) -> (ViewerId, Receiver<Message>) {
        self.register_viewer_full(device_id, device_id, None, None)
    }

    /// Registers an authenticated viewer with peer address info.
    pub fn register_viewer_with_peer(
        &self,
        device_id: &str,
        peer_addr: &str,
    ) -> (ViewerId, Receiver<Message>) {
        self.register_viewer_full(device_id, peer_addr, None, None)
    }

    /// Registers an authenticated viewer with peer address, claimed peer name, and key fingerprint.
    pub fn register_viewer_full(
        &self,
        device_id: &str,
        _peer_addr: &str,
        peer_name: Option<&str>,
        peer_fingerprint: Option<&str>,
    ) -> (ViewerId, Receiver<Message>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = sync_channel(VIEWER_QUEUE);

        // Lock order: `pairing` and `state` are never held together; this block ends before
        // `state` is taken (and `answer_consent` releases `state` before it takes `pairing`).
        let (peer_name, fingerprint, is_known, always_mode) = {
            let mut pairing = lock(&self.pairing);
            if let Some(name) = peer_name.filter(|_| pairing.trust().is_device_trusted(device_id)) {
                if let Err(e) = pairing.trust_mut().set_device_name(device_id, name) {
                    tracing::warn!(error = %e, "cannot remember the panel name");
                }
            }
            let trust = pairing.trust();
            let known = trust.is_device_trusted(device_id);
            let always_mode = if trust.is_device_always_allowed(device_id) {
                Some(
                    trust
                        .device_always_mode(device_id)
                        // A missing mode never widens the grant.
                        .unwrap_or_else(|| "view".to_string()),
                )
            } else {
                None
            };
            let fp = peer_fingerprint
                .map(str::to_string)
                .or_else(|| trust.fingerprint_for_device(device_id))
                .unwrap_or_else(|| {
                    let clean = device_id.strip_prefix("desk-").unwrap_or(device_id);
                    clean.to_string()
                });
            let name = peer_name.map(str::to_string).unwrap_or_else(|| {
                if known {
                    format!("Peer-{}", device_id.chars().take(8).collect::<String>())
                } else {
                    format!("Guest-{}", device_id.chars().take(8).collect::<String>())
                }
            });
            (name, fp, known, always_mode)
        };

        let mut st = lock(&self.state);
        let (consent, req_id, event_to_emit) = if !self.consent_gate_enabled {
            let active = ActiveSessionInfo {
                peer_name: peer_name.clone(),
                fingerprint: fingerprint.clone(),
                mode: "control".to_string(),
            };
            st.active_session = Some(active.clone());
            (
                ViewerConsent::Granted(SessionMode::Control),
                None,
                Some(ConsentEvent::Session(active)),
            )
        } else if let Some(ref mode_str) = always_mode {
            // Only an explicit "control" grants control; anything else is view.
            let (mode, mode_name) = if mode_str == "control" {
                (SessionMode::Control, "control")
            } else {
                (SessionMode::View, "view")
            };
            let active = ActiveSessionInfo {
                peer_name: peer_name.clone(),
                fingerprint: fingerprint.clone(),
                mode: mode_name.to_string(),
            };
            st.active_session = Some(active.clone());
            (
                ViewerConsent::Granted(mode),
                None,
                Some(ConsentEvent::Session(active)),
            )
        } else {
            st.next_req_id += 1;
            let req_id_str = format!("req-{}", st.next_req_id);
            let req = ConsentRequest {
                request_id: req_id_str.clone(),
                peer_name: peer_name.clone(),
                fingerprint: fingerprint.clone(),
                known: is_known,
            };
            st.pending_request = Some(req.clone());
            (
                ViewerConsent::Pending,
                Some(req_id_str),
                Some(ConsentEvent::Request(req)),
            )
        };

        st.viewers.insert(
            id,
            Viewer {
                device_id: device_id.to_string(),
                tx,
                joined: false,
                wants_join: false,
                consent,
                peer_name,
                fingerprint,
                request_id: req_id,
                link: Arc::default(),
                shares_clipboard: false,
            },
        );
        drop(st);

        if let Some(ev) = event_to_emit {
            self.emit_consent_event(ev);
        }

        (id, rx)
    }

    /// Spawns a background timeout check for a consent request (30 seconds).
    pub fn spawn_consent_timeout(self: &Arc<Self>, request_id: String, viewer_id: ViewerId) {
        let hub = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("desk-consent-timeout".to_string())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(30));
                hub.handle_timeout(&request_id, viewer_id);
            });
    }

    /// If `request_id` is still pending, rejects the session due to timeout.
    pub fn handle_timeout(&self, request_id: &str, viewer_id: ViewerId) -> bool {
        let mut drop_it = false;
        {
            let mut st = lock(&self.state);
            if let Some(req) = &st.pending_request {
                if req.request_id == request_id {
                    st.pending_request = None;
                    drop_it = true;
                    if let Some(v) = st.viewers.get_mut(&viewer_id) {
                        v.consent = ViewerConsent::Rejected;
                        refuse(&v.tx);
                    }
                }
            }
        }
        if drop_it {
            self.remove_viewer(viewer_id);
            self.emit_consent_event(ConsentEvent::Ended {
                reason: "timeout".to_string(),
            });
            true
        } else {
            false
        }
    }

    /// The viewer asked to watch: capture starts if it is the first one and consent is granted.
    pub fn viewer_join(&self, id: ViewerId) {
        let (helper, list, should_start) = {
            let mut st = lock(&self.state);
            let status = st.status();
            let config = st.last_config.clone();
            let Some(viewer) = st.viewers.get_mut(&id) else {
                return;
            };
            viewer.wants_join = true;
            if !matches!(viewer.consent, ViewerConsent::Granted(_)) {
                // Pending consent or rejected: DO NOT forward join or stream frames.
                return;
            }
            if viewer.joined {
                return;
            }
            viewer.joined = true;
            lock(&viewer.link).restart();
            if let Some(cfg) = config {
                let _ = viewer.tx.try_send(cfg);
            }
            let _ = viewer.tx.try_send(status);
            if self.control.view_only()
                || matches!(viewer.consent, ViewerConsent::Granted(SessionMode::View))
            {
                let _ = viewer.tx.try_send(Message::Notice {
                    kind: NoticeKind::ViewOnlyOn,
                });
            }
            (st.links(), st.joined_ids(), true)
        };
        if should_start {
            tracing::info!(viewer = id, "viewer joined");
            for conn in helper {
                let _ = conn.send(&IpcMessage::Wire(Message::ViewerJoin));
                let _ = conn.send(&IpcMessage::Viewers {
                    device_ids: list.clone(),
                });
            }
            self.update_rate();
            self.push_agent_info();
        }
    }

    /// The viewer stopped watching (explicit leave or disconnect). Idempotent.
    pub fn viewer_leave(&self, id: ViewerId) {
        let (helper, list) = {
            let mut st = lock(&self.state);
            match st.viewers.get_mut(&id) {
                Some(viewer) if viewer.joined => viewer.joined = false,
                _ => return,
            }
            let ids = st.joined_ids();
            if ids.is_empty() {
                st.selected_screen = None;
            }
            (st.links(), ids)
        };
        tracing::info!(viewer = id, "viewer left");
        for conn in helper {
            let _ = conn.send(&IpcMessage::Wire(Message::ViewerLeave));
            let _ = conn.send(&IpcMessage::Viewers {
                device_ids: list.clone(),
            });
        }
        self.update_rate();
        self.push_agent_info();
    }

    /// Drops the viewer entirely (connection closed).
    pub fn remove_viewer(&self, id: ViewerId) {
        self.viewer_leave(id);
        let mut event_to_emit = None;
        {
            let mut st = lock(&self.state);
            if let Some(v) = st.viewers.remove(&id) {
                if let Some(req) = &st.pending_request {
                    if v.request_id.as_deref() == Some(&req.request_id) {
                        st.pending_request = None;
                        event_to_emit = Some(ConsentEvent::Ended {
                            reason: "peer".to_string(),
                        });
                    }
                }
                if let Some(sess) = &st.active_session {
                    if sess.peer_name == v.peer_name || sess.fingerprint == v.fingerprint {
                        st.active_session = None;
                        event_to_emit = Some(ConsentEvent::Ended {
                            reason: "peer".to_string(),
                        });
                    }
                }
            }
        }
        if let Some(ev) = event_to_emit {
            self.emit_consent_event(ev);
        }
    }

    /// Answers a pending incoming connection consent request.
    pub fn answer_consent(
        &self,
        request_id: &str,
        decision: &str,
        always_allow: bool,
    ) -> Result<(), String> {
        // Lock order: `state` is released before `pairing` is taken (see `register_viewer_full`).
        let (event_to_emit, viewer_to_join, drop_viewer_id, remember_device) = {
            let mut st = lock(&self.state);
            let Some(req) = st
                .pending_request
                .as_ref()
                .filter(|r| r.request_id == request_id)
            else {
                return Ok(());
            };
            let req = req.clone();
            st.pending_request = None;

            let viewer_id = st.viewers.iter().find_map(|(&id, v)| {
                if v.request_id.as_deref() == Some(request_id) {
                    Some(id)
                } else {
                    None
                }
            });

            match decision {
                "view" | "control" => {
                    let mode = if decision == "view" {
                        SessionMode::View
                    } else {
                        SessionMode::Control
                    };
                    let mut to_join = None;
                    let dev_id = if let Some(vid) = viewer_id {
                        if let Some(v) = st.viewers.get_mut(&vid) {
                            v.consent = ViewerConsent::Granted(mode);
                            if v.wants_join {
                                to_join = Some(vid);
                            }
                            Some(v.device_id.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    let remember = dev_id.filter(|_| always_allow);

                    let sess = ActiveSessionInfo {
                        peer_name: req.peer_name,
                        fingerprint: req.fingerprint,
                        mode: decision.to_string(),
                    };
                    st.active_session = Some(sess.clone());
                    (Some(ConsentEvent::Session(sess)), to_join, None, remember)
                }
                "reject" => {
                    let mut drop_vid = None;
                    if let Some(vid) = viewer_id {
                        if let Some(v) = st.viewers.get_mut(&vid) {
                            v.consent = ViewerConsent::Rejected;
                            refuse(&v.tx);
                        }
                        drop_vid = Some(vid);
                    }
                    (
                        Some(ConsentEvent::Ended {
                            reason: "rejected".to_string(),
                        }),
                        None,
                        drop_vid,
                        None,
                    )
                }
                _ => return Err(format!("invalid decision: {decision}")),
            }
        };

        if let Some(did) = remember_device {
            let _ = self.with_pairing(|p| {
                p.trust_mut()
                    .set_device_always_allowed_with_mode(&did, true, Some(decision))
            });
        }

        if let Some(vid) = drop_viewer_id {
            self.remove_viewer(vid);
        }
        if let Some(vid) = viewer_to_join {
            self.viewer_join(vid);
        }
        if let Some(ev) = event_to_emit {
            self.emit_consent_event(ev);
        }
        Ok(())
    }

    /// Disconnects the incoming connection session and notifies the user.
    pub fn disconnect_incoming(&self) {
        self.disconnect_all();
    }

    /// Changes the mode of the active incoming session ("view" or "control").
    pub fn set_incoming_mode(&self, mode: &str) {
        let is_view = mode != "control";
        self.set_view_only(is_view);
        let mut event_to_emit = None;
        {
            let mut st = lock(&self.state);
            let target_mode = if is_view {
                SessionMode::View
            } else {
                SessionMode::Control
            };
            for v in st.viewers.values_mut() {
                if matches!(v.consent, ViewerConsent::Granted(_)) {
                    v.consent = ViewerConsent::Granted(target_mode);
                }
            }
            if let Some(sess) = st.active_session.as_mut() {
                sess.mode = if is_view { "view" } else { "control" }.to_string();
                event_to_emit = Some(ConsentEvent::Session(sess.clone()));
            }
        }
        if let Some(ev) = event_to_emit {
            self.emit_consent_event(ev);
        }
    }

    /// Returns the currently pending consent request, if any.
    #[must_use]
    pub fn pending_request(&self) -> Option<ConsentRequest> {
        lock(&self.state).pending_request.clone()
    }

    /// Returns the active incoming session, if any.
    #[must_use]
    pub fn active_session(&self) -> Option<ActiveSessionInfo> {
        lock(&self.state).active_session.clone()
    }

    /// Forwards viewer input / keyframe requests to the helper. Ignored unless the viewer
    /// has joined and consent allows input, so a merely paired panel or view-only viewer cannot drive the PC.
    pub fn forward_from_viewer(&self, id: ViewerId, msg: Message) {
        if let Message::Clipboard(message) = msg {
            self.clipboard_from_viewer(id, message);
            return;
        }
        if matches!(
            msg,
            Message::SelectMonitor { .. } | Message::SystemAction(_)
        ) {
            self.special_from_viewer(id, msg);
            return;
        }
        let (helper, allow_input) = {
            let mut st = lock(&self.state);
            match st.viewers.get(&id) {
                Some(v) if v.joined => {
                    let input_allowed = match v.consent {
                        ViewerConsent::Granted(SessionMode::Control) => !self.control.view_only(),
                        _ => false,
                    };
                    (st.media(), input_allowed)
                }
                _ => (None, false),
            }
        };
        if matches!(msg, Message::InputEvent(_)) && !allow_input {
            return;
        }
        if let Some(conn) = helper {
            let _ = conn.send(&IpcMessage::Wire(msg));
        }
    }

    /// Screen selection and system actions. An action needs control, like any input. A screen
    /// may also be picked by a viewer who only watches, unless others watch too: switching
    /// under someone who drives the PC would move their clicks to another screen.
    fn special_from_viewer(&self, id: ViewerId, msg: Message) {
        let (control, alone) = {
            let st = lock(&self.state);
            let Some(viewer) = st.viewers.get(&id).filter(|v| v.joined) else {
                return;
            };
            let control = matches!(viewer.consent, ViewerConsent::Granted(SessionMode::Control))
                && !self.control.view_only();
            (control, st.joined_ids().len() == 1)
        };
        match msg {
            Message::SelectMonitor { id: screen } if control || alone => {
                let links = {
                    let mut st = lock(&self.state);
                    st.selected_screen = Some(screen.clone());
                    st.links()
                };
                let wire = IpcMessage::Wire(Message::SelectMonitor { id: screen });
                for conn in links {
                    let _ = conn.send(&wire);
                }
            }
            Message::SystemAction(SystemAction::SecureAttention) if control => {
                let raise = *lock(&self.secure_attention);
                let refused = if self.control.service_mode() {
                    raise()
                } else {
                    Some(NoticeKind::SecureAttentionUnavailable)
                };
                tracing::info!(target: "audit", viewer = id, raised = refused.is_none(), "Ctrl+Alt+Del requested");
                if let Some(kind) = refused {
                    self.send_to_viewer(id, Message::Notice { kind });
                }
            }
            // The user's own helper locks; a locked PC has nothing left to do.
            Message::SystemAction(SystemAction::Lock) if control => {
                self.send_to_helper(&IpcMessage::Wire(msg));
            }
            _ => {}
        }
    }

    /// Repeats the chosen screen to a helper that just (re)joined the viewers.
    fn replay_screen(&self, conn: &IpcConnection) {
        let selected = lock(&self.state).selected_screen.clone();
        if let Some(id) = selected {
            let _ = conn.send(&IpcMessage::Wire(Message::SelectMonitor { id }));
        }
    }

    /// Tells every viewer the PC user ended the session and drops them all, clearing the
    /// pending consent request and the active session (`ConsentEvent::Ended`, reason "host").
    /// Trust is kept, so a viewer can reconnect without a new pairing code. Returns how many
    /// were dropped.
    pub fn disconnect_all(&self) -> usize {
        let ids: Vec<ViewerId> = {
            let st = lock(&self.state);
            let notice = Message::Notice {
                kind: NoticeKind::DisconnectedByHost,
            };
            for viewer in st.viewers.values() {
                let _ = viewer.tx.try_send(notice.clone());
            }
            st.viewers.keys().copied().collect()
        };
        for id in &ids {
            // Leaving first keeps the helper's capture count right; removing the entry drops
            // the sender, which ends the viewer's bridge loop once it sent the notice.
            self.viewer_leave(*id);
            lock(&self.state).viewers.remove(id);
        }
        {
            let mut st = lock(&self.state);
            st.pending_request = None;
            st.active_session = None;
        }
        self.emit_consent_event(ConsentEvent::Ended {
            reason: "host".to_string(),
        });
        tracing::info!(
            dropped = ids.len(),
            "all viewers disconnected by the PC user"
        );
        ids.len()
    }

    /// Records a paired panel's connection or file offer: an audit line in the log and a
    /// balloon on the PC's tray (DAPP-104 H-01/H-02). The paired panel is let in without a
    /// question, so this is how the PC's user learns about it. Never logs secrets or paths.
    pub fn record_peer_activity(&self, kind: PeerActivityKind, peer_name: &str, detail: &str) {
        tracing::info!(target: "audit", ?kind, peer = %peer_name, detail = %detail, "paired panel activity");
        self.send_to_helper(&IpcMessage::PeerActivity {
            kind,
            peer_name: peer_name.to_string(),
            detail: detail.to_string(),
        });
    }

    /// A paired panel connected: always an audit line, but the tray balloon once per
    /// connection session (DAPP-119), not for every extra link or reconnect inside it.
    pub fn record_peer_connected(&self, device_id: &str, peer_name: &str) {
        if self.session_opened(device_id, std::time::Instant::now()) {
            self.record_peer_activity(PeerActivityKind::Connected, peer_name, "");
        } else {
            tracing::info!(target: "audit", peer = %peer_name, "paired panel link inside the same session (no balloon)");
        }
    }

    /// Forgets the pairing of `device_id` and drops its connections. `true` when it was paired.
    pub fn unpair_device(&self, device_id: &str) -> bool {
        let removed = self
            .with_pairing(|p| p.trust_mut().remove_device(device_id))
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "cannot remove the pairing");
                false
            });
        let ids: Vec<ViewerId> = {
            let st = lock(&self.state);
            let notice = Message::Notice {
                kind: NoticeKind::DisconnectedByHost,
            };
            st.viewers
                .iter()
                .filter(|(_, v)| v.device_id == device_id)
                .map(|(&id, v)| {
                    let _ = v.tx.try_send(notice.clone());
                    id
                })
                .collect()
        };
        for id in ids {
            self.remove_viewer(id);
        }
        tracing::info!(target: "audit", removed, "pairing removed");
        self.push_agent_info();
        removed
    }

    /// Blocks (or allows) remote input and tells the connected viewers.
    pub fn set_view_only(&self, enabled: bool) {
        if !self.control.set_view_only(enabled) {
            return;
        }
        let kind = if enabled {
            NoticeKind::ViewOnlyOn
        } else {
            NoticeKind::ViewOnlyOff
        };
        for viewer in lock(&self.state).viewers.values() {
            let _ = viewer.tx.try_send(Message::Notice { kind });
        }
        tracing::info!(enabled, "watch-only mode changed");
        self.push_agent_info();
    }

    /// Sends the tray menu snapshot to the attached helper (if any).
    pub fn push_agent_info(&self) {
        let (helper, viewers, unavailable) = {
            let st = lock(&self.state);
            (
                st.helper.as_ref().map(|l| l.conn.clone()),
                st.joined_ids().len(),
                !st.available(),
            )
        };
        if let Some(conn) = helper {
            let paired = self.with_pairing(|p| {
                p.trust()
                    .peers()
                    .iter()
                    .map(|peer| PairedPeerInfo {
                        device_id: peer.device_id.clone(),
                        name: peer.name.clone().unwrap_or_default(),
                    })
                    .collect()
            });
            let mut info = self
                .control
                .snapshot(&self.identity, viewers, unavailable, paired);
            info.settings.allow_unattended = !lock(&self.state).deny_unattended;
            info.settings.max_upload_mb = self.transfers.max_upload_mb();
            info.settings.service_start = crate::scm::start_type();
            info.settings.shared_clipboard = !lock(&self.state).clipboard_off;
            info.settings.remote_files = !lock(&self.state).remote_files_off;
            let _ = conn.send(&IpcMessage::AgentInfo(info));
        }
    }

    /// Number of viewers that are currently watching.
    #[must_use]
    pub fn joined_count(&self) -> usize {
        lock(&self.state).joined_ids().len()
    }

    /// Queues a message for one viewer (dropped when its queue is full).
    pub(crate) fn send_to_viewer(&self, id: ViewerId, msg: Message) {
        if let Some(v) = lock(&self.state).viewers.get(&id) {
            let _ = v.tx.try_send(msg);
        }
    }

    /// The link estimator of viewer `id`, shared with the thread that writes to it.
    #[must_use]
    pub(crate) fn viewer_link(&self, id: ViewerId) -> Option<Arc<Mutex<LinkEstimator>>> {
        lock(&self.state)
            .viewers
            .get(&id)
            .map(|v| Arc::clone(&v.link))
    }

    /// The most loaded link to a watching panel; a transfer gives way to it.
    pub(crate) fn link_load(&self, now: std::time::Instant) -> Option<Load> {
        lock(&self.state)
            .viewers
            .values()
            .filter(|v| v.joined)
            .filter_map(|v| lock(&v.link).load(now))
            .max_by_key(|load| load.queue)
    }

    /// Tells the media helper how fast to encode when the slowest watching link changed.
    pub(crate) fn update_rate(&self) {
        let _gate = lock(&self.rate_gate);
        let now = std::time::Instant::now();
        let (rate, helper) = {
            let mut st = lock(&self.state);
            let rate = st
                .viewers
                .values()
                .filter(|v| v.joined)
                .fold(Rate::default(), |all, v| {
                    all.strictest(lock(&v.link).rate(now))
                });
            let Some(link) = st.media_link() else {
                return;
            };
            // A hold is repeated: the helper lets it expire on its own.
            if rate == link.rate && !rate.hold {
                return;
            }
            if rate.bitrate_bps != link.rate.bitrate_bps || rate.fps != link.rate.fps {
                tracing::debug!(bitrate_bps = rate.bitrate_bps, fps = rate.fps, "video rate");
            }
            link.rate = rate;
            (rate, link.conn.clone())
        };
        let _ = helper.send(&IpcMessage::VideoRate {
            bitrate_bps: rate.bitrate_bps,
            fps: rate.fps,
            hold: rate.hold,
        });
    }

    // ---- helper link ----

    /// A helper connected: replay the viewer state it missed (helper restarts keep viewers).
    pub fn attach_helper(&self, conn: IpcConnection) -> u64 {
        let token = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (joined, list, changed, status) = {
            let mut st = lock(&self.state);
            let before = st.available();
            st.helper = Some(HelperLink::new(token, conn.clone()));
            st.helper_locked = false;
            st.no_display = false;
            let list = st.joined_ids();
            let changed = st.available() != before;
            let status = st.status();
            (list.len(), list, changed, status)
        };
        for _ in 0..joined {
            let _ = conn.send(&IpcMessage::Wire(Message::ViewerJoin));
        }
        let _ = conn.send(&IpcMessage::Viewers {
            device_ids: list.clone(),
        });
        self.replay_screen(&conn);
        tracing::info!(viewers = joined, "session helper attached");
        if changed {
            tracing::info!(available = true, "desktop availability changed");
            lock(&self.state).broadcast(&status);
        }
        self.update_rate();
        self.push_agent_info();
        token
    }

    /// The helper connection ended.
    pub fn detach_helper(&self, token: u64) {
        let mut st = lock(&self.state);
        if matches!(&st.helper, Some(l) if l.token == token) {
            let before = st.available();
            st.helper = None;
            tracing::info!("session helper detached");
            if st.available() != before {
                let status = st.status();
                tracing::info!(available = false, "desktop availability changed");
                st.broadcast(&status);
                drop(st);
                self.push_agent_info();
            }
        }
    }

    #[must_use]
    pub fn helper_connected(&self) -> bool {
        lock(&self.state).helper.is_some()
    }

    /// Sends `msg` to the helper; `false` when none is connected or the pipe is broken.
    pub(crate) fn send_to_helper(&self, msg: &IpcMessage) -> bool {
        let helper = lock(&self.state).helper.as_ref().map(|l| l.conn.clone());
        helper.is_some_and(|conn| conn.send(msg).is_ok())
    }

    /// A message from the user's session helper: while the secure-desktop helper serves the
    /// viewers, the user helper's picture and cursor (a stale or blank desktop) are dropped.
    pub fn on_user_helper_message(&self, msg: IpcMessage) {
        let picture = matches!(
            &msg,
            IpcMessage::Wire(
                Message::VideoConfig { .. }
                    | Message::Monitors { .. }
                    | Message::VideoFrame { .. }
                    | Message::CursorShape { .. }
                    | Message::CursorPos { .. }
            )
        );
        if picture && lock(&self.state).secure_active() {
            return;
        }
        // Settings come from the signed-in user's verified helper only (never the secure-desktop
        // helper, never a viewer connection: those paths end in `on_helper_message`/the engine).
        if let IpcMessage::ChangeSetting(change) = msg {
            self.change_setting(&change);
            return;
        }
        // Like settings, clipboard text is accepted from the signed-in user's helper only.
        if let IpcMessage::Wire(Message::Clipboard(message)) = msg {
            self.clipboard_from_helper(message);
            return;
        }
        self.on_helper_message(msg);
    }

    /// Validates, applies and saves one Settings change, then tells the tray the new values.
    fn change_setting(&self, change: &SettingChange) {
        let accepted = match change {
            SettingChange::DeviceName(name) => {
                if let Some(clean) = desk_config::clean_device_name(name) {
                    self.control.set_device_name(&clean);
                    // Saved under the cleaned name, not the raw text.
                    self.persist_setting(&SettingChange::DeviceName(clean));
                    return;
                }
                false
            }
            SettingChange::AutoUpdate(on) => {
                self.control.set_auto_update(*on);
                true
            }
            SettingChange::AllowUnattended(on) => {
                self.set_allow_unattended(*on);
                true
            }
            SettingChange::MaxUploadMb(mb) => {
                let ok = (1..=desk_config::MAX_UPLOAD_MB_CEILING).contains(mb);
                if ok {
                    self.transfers.set_max_upload_mb(*mb);
                }
                ok
            }
            SettingChange::RemoteFiles(on) => {
                self.set_remote_files(*on);
                true
            }
            SettingChange::SharedClipboard(on) => {
                self.set_shared_clipboard(*on);
                true
            }
            SettingChange::ServiceStart(start) => {
                *start != ServiceStart::NotInstalled && self.control.service_mode()
            }
        };
        if accepted {
            self.persist_setting(change);
        } else {
            tracing::warn!("setting refused");
            self.push_agent_info();
        }
    }

    fn persist_setting(&self, change: &SettingChange) {
        let handler = lock(&self.settings_handler).clone();
        if !handler.map_or(true, |save| save(change)) {
            tracing::warn!("setting could not be saved");
        }
        self.push_agent_info();
    }

    /// Handles one message coming from the helper.
    pub fn on_helper_message(&self, msg: IpcMessage) {
        match msg {
            IpcMessage::Wire(wire @ Message::VideoConfig { .. }) => {
                let mut st = lock(&self.state);
                st.last_config = Some(wire.clone());
                st.broadcast(&wire);
            }
            IpcMessage::Wire(wire @ Message::VideoFrame { .. }) => {
                let (dropped, helper) = {
                    let mut st = lock(&self.state);
                    (st.broadcast(&wire), st.media())
                };
                if dropped {
                    // A viewer lost frames: the next picture must be self-contained.
                    if let Some(conn) = helper {
                        let _ = conn.send(&IpcMessage::Wire(Message::RequestKeyframe));
                    }
                }
                self.update_rate();
            }
            IpcMessage::Wire(wire @ Message::Monitors { .. }) => {
                lock(&self.state).broadcast(&wire);
            }
            IpcMessage::Wire(wire @ (Message::CursorShape { .. } | Message::CursorPos { .. })) => {
                // Lossy on purpose: a slow viewer skips cursor updates instead of asking for a
                // keyframe; the panel falls back to an arrow for a shape it never received.
                lock(&self.state).broadcast(&wire);
            }
            IpcMessage::Wire(wire) if wire.transfer_id().is_some() => {
                self.transfers.route_from_helper(wire);
            }
            IpcMessage::DesktopLocked { locked } => {
                self.update_availability(|st| st.helper_locked = locked);
            }
            IpcMessage::NoDisplay => self.update_availability(|st| st.no_display = true),
            IpcMessage::PairingCodeRequest => self.answer_pairing_request(),
            IpcMessage::AgentInfoRequest => self.push_agent_info(),
            IpcMessage::DisconnectAllRequest => {
                self.disconnect_all();
            }
            IpcMessage::SetViewOnly { enabled } => self.set_view_only(enabled),
            IpcMessage::UpdateRequest => {
                let handler = lock(&self.update_handler).clone();
                if let Some(handler) = handler {
                    handler();
                }
            }
            IpcMessage::UnpairRequest { device_id } => {
                self.unpair_device(&device_id);
            }
            IpcMessage::HelperHello { session_id, pid } => {
                tracing::info!(session_id, pid, "helper hello");
            }
            other => tracing::debug!(kind = other.kind(), "ignored helper message"),
        }
    }

    /// The secure-desktop helper connected. It serves the viewers whenever the user's desktop
    /// cannot be captured (UAC prompt, lock screen) and stays idle otherwise.
    pub fn attach_secure(&self, conn: IpcConnection) -> u64 {
        let token = self.next_id.fetch_add(1, Ordering::SeqCst);
        let active = {
            let mut st = lock(&self.state);
            st.secure = Some(HelperLink::new(token, conn));
            st.secure_active()
        };
        tracing::info!(active, "secure-desktop helper attached");
        if active {
            self.switch_media(true);
        }
        token
    }

    /// The secure-desktop helper connection ended.
    pub fn detach_secure(&self, token: u64) {
        let was_active = {
            let mut st = lock(&self.state);
            if !matches!(&st.secure, Some(l) if l.token == token) {
                return;
            }
            let was = st.secure_active();
            st.secure = None;
            was
        };
        tracing::info!("secure-desktop helper detached");
        if was_active {
            self.switch_media(false);
        }
    }

    /// `true` while viewers watch and the user's desktop cannot be captured: the supervisor
    /// then keeps a secure-desktop helper running for the session.
    #[must_use]
    pub fn secure_desktop_needed(&self) -> bool {
        let st = lock(&self.state);
        st.secure_wanted() && !st.joined_ids().is_empty()
    }

    /// Hands the viewers over between the secure-desktop helper and the user helper. The
    /// receiving side gets a clean join, so it starts with a fresh config and keyframe.
    fn switch_media(&self, to_secure: bool) {
        let (helper, secure, list) = {
            let st = lock(&self.state);
            (
                st.helper.as_ref().map(|l| l.conn.clone()),
                st.secure.as_ref().map(|l| l.conn.clone()),
                st.joined_ids(),
            )
        };
        tracing::info!(to_secure, viewers = list.len(), "picture source switched");
        let cycle = |conn: &IpcConnection, leave: bool| {
            for _ in 0..list.len() {
                let _ = conn.send(&IpcMessage::Wire(Message::ViewerLeave));
            }
            if !leave {
                for _ in 0..list.len() {
                    let _ = conn.send(&IpcMessage::Wire(Message::ViewerJoin));
                }
            }
        };
        if to_secure {
            if let Some(conn) = &secure {
                cycle(conn, false);
                self.replay_screen(conn);
            }
        } else {
            if let Some(conn) = &secure {
                cycle(conn, true);
            }
            if let Some(conn) = &helper {
                cycle(conn, false);
                self.replay_screen(conn);
            }
        }
        // The helper that takes over may apply another limit than the current one.
        self.update_rate();
    }

    /// Lock state reported by the OS session notifications (`WTS_SESSION_LOCK`/`UNLOCK`).
    pub fn set_session_locked(&self, locked: bool) {
        self.update_availability(|st| st.session_locked = locked);
    }

    fn update_availability(&self, change: impl FnOnce(&mut State)) {
        let mut st = lock(&self.state);
        let before = st.available();
        let was_secure = st.secure_active();
        change(&mut st);
        let secure_now = st.secure_active();
        if secure_now != was_secure {
            drop(st);
            self.switch_media(secure_now);
            st = lock(&self.state);
        }
        if st.available() != before {
            let status = st.status();
            tracing::info!(available = st.available(), "desktop availability changed");
            st.broadcast(&status);
            drop(st);
            self.push_agent_info();
        }
    }

    fn answer_pairing_request(&self) {
        let reply = match self.with_pairing(PairingManager::create_pairing_code) {
            Ok(code) => IpcMessage::PairingCode {
                code,
                ttl_secs: u32::try_from(PAIRING_CODE_TTL.as_secs()).unwrap_or(300),
            },
            Err(e) => {
                tracing::error!(error = %e, "cannot create pairing code");
                IpcMessage::PairingCode {
                    code: String::new(),
                    ttl_secs: 0,
                }
            }
        };
        let helper = lock(&self.state).helper.as_ref().map(|l| l.conn.clone());
        if let Some(conn) = helper {
            let _ = conn.send(&reply);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use desk_crypto::PairingManager;
    use desk_error::DeskResult;

    fn hub() -> DeskResult<Hub> {
        Ok(Hub::new(DeviceIdentity::generate()?, PairingManager::new()))
    }

    #[test]
    fn peer_balloon_is_announced_once_per_connection_session() -> DeskResult<()> {
        let h = hub()?;
        let t0 = std::time::Instant::now();
        // First link opens the session; extra links and a flap inside it stay silent.
        assert!(h.session_opened("panel-a", t0));
        assert!(!h.session_opened("panel-a", t0));
        h.session_closed("panel-a", t0);
        h.session_closed("panel-a", t0);
        let soon = t0 + Duration::from_secs(5);
        assert!(!h.session_opened("panel-a", soon));
        // Another panel has its own session.
        assert!(h.session_opened("panel-b", soon));
        // Closed and gone past the grace: the next connection is a new session.
        h.session_closed("panel-a", soon);
        assert!(!h.session_opened("panel-a", soon + SESSION_GRACE - Duration::from_secs(1)));
        h.session_closed("panel-a", soon);
        assert!(h.session_opened("panel-a", soon + SESSION_GRACE * 2));
        Ok(())
    }

    fn frame(key: bool) -> IpcMessage {
        IpcMessage::Wire(Message::VideoFrame {
            ts_us: 1,
            keyframe: key,
            data: vec![1, 2, 3],
        })
    }

    /// A connected pipe pair `(service end, helper end)`.
    pub(crate) fn pipe_pair() -> DeskResult<(IpcConnection, IpcConnection)> {
        use desk_ipc::{pipe_access_sddl, IpcClient, IpcServer};
        use std::time::Duration;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            r"\\.\pipe\DeskRemote-hub-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let server = IpcServer::bind(&name, &pipe_access_sddl(&desk_ipc::current_user_sid()?))?;
        let client = std::thread::spawn({
            let name = name.clone();
            move || IpcClient::connect(&name, Duration::from_secs(5))
        });
        let service_end = server
            .accept(Duration::from_secs(5))?
            .ok_or_else(|| desk_error::DeskError::Ipc("no client".to_string()))?;
        let helper_end = client
            .join()
            .map_err(|_| desk_error::DeskError::Ipc("client thread".to_string()))??;
        Ok((service_end, helper_end))
    }

    /// Hub with a joined viewer and a connected helper pipe; returns the helper's end.
    fn hub_with_helper() -> DeskResult<(Hub, ViewerId, Receiver<Message>, IpcConnection)> {
        let (service_end, helper_end) = pipe_pair()?;
        let hub = hub()?;
        hub.attach_helper(service_end);
        let (id, rx) = hub.register_viewer("A");
        hub.viewer_join(id);
        Ok((hub, id, rx, helper_end))
    }

    #[test]
    fn without_a_helper_hub_reports_online_false_and_recovers_when_attached() -> DeskResult<()> {
        use desk_ipc::{pipe_access_sddl, IpcClient, IpcServer};
        use std::time::Duration;
        let hub = hub()?;
        let (id, rx) = hub.register_viewer("V1");
        hub.viewer_join(id);
        // Initially without a helper: available = false
        assert!(matches!(
            rx.try_recv(),
            Ok(Message::Status { online: false, .. })
        ));

        // When helper attaches: broadcast status online: true
        static NEXT_B2: AtomicU64 = AtomicU64::new(5000);
        let name = format!(
            r"\\.\pipe\DeskRemote-hub-test-{}-{}",
            std::process::id(),
            NEXT_B2.fetch_add(1, Ordering::SeqCst)
        );
        let server = IpcServer::bind(&name, &pipe_access_sddl(&desk_ipc::current_user_sid()?))?;
        let client = std::thread::spawn({
            let name = name.clone();
            move || IpcClient::connect(&name, Duration::from_secs(5))
        });
        let service_end = server
            .accept(Duration::from_secs(5))?
            .ok_or_else(|| desk_error::DeskError::Ipc("no client".to_string()))?;
        let _helper_end = client
            .join()
            .map_err(|_| desk_error::DeskError::Ipc("client thread".to_string()))??;
        let token = hub.attach_helper(service_end);

        assert!(matches!(
            rx.try_recv(),
            Ok(Message::Status { online: true, .. })
        ));

        // When helper detaches: broadcast status online: false
        hub.detach_helper(token);
        assert!(matches!(
            rx.try_recv(),
            Ok(Message::Status { online: false, .. })
        ));
        Ok(())
    }

    #[test]
    fn frames_reach_only_joined_viewers() -> DeskResult<()> {
        let (hub, _a, rx_a, _helper) = hub_with_helper()?;
        let (_b, rx_b) = hub.register_viewer("B");
        // join queues the availability status first
        assert!(matches!(
            rx_a.try_recv(),
            Ok(Message::Status { online: true, .. })
        ));
        hub.on_helper_message(frame(true));
        assert!(matches!(rx_a.try_recv(), Ok(Message::VideoFrame { .. })));
        assert!(rx_b.try_recv().is_err());
        assert_eq!(hub.joined_count(), 1);
        Ok(())
    }

    #[test]
    fn late_viewer_gets_the_cached_config_first() -> DeskResult<()> {
        let (hub, _id, _rx, _helper) = hub_with_helper()?;
        hub.on_helper_message(IpcMessage::Wire(Message::VideoConfig {
            codec: "h264".to_string(),
            width: 1920,
            height: 1080,
            fps: 30,
        }));
        let (id, rx) = hub.register_viewer("late");
        hub.viewer_join(id);
        assert!(matches!(
            rx.try_recv(),
            Ok(Message::VideoConfig { width: 1920, .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Message::Status { online: true, .. })
        ));
        Ok(())
    }

    fn kinds(conn: &IpcConnection) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(Some(m)) = conn.recv_timeout(std::time::Duration::from_millis(100)) {
            out.push(match m {
                IpcMessage::Wire(Message::ViewerJoin) => "join".to_string(),
                IpcMessage::Wire(Message::ViewerLeave) => "leave".to_string(),
                IpcMessage::Wire(Message::InputEvent(_)) => "input".to_string(),
                IpcMessage::Wire(Message::RequestKeyframe) => "keyframe".to_string(),
                _ => continue,
            });
        }
        out
    }

    #[test]
    fn lock_or_uac_keeps_the_viewer_online_and_hands_over_to_the_secure_helper() -> DeskResult<()> {
        let (hub, id, rx, user_helper) = hub_with_helper()?;
        let (secure_service_end, secure_helper) = pipe_pair()?;
        let _ = kinds(&user_helper);
        let _ = rx.try_recv();
        let key = Message::InputEvent(desk_protocol::InputPayload::Key {
            scancode: 30,
            down: true,
        });
        // The secure helper idles until the desktop is locked.
        let token = hub.attach_secure(secure_service_end);
        assert!(kinds(&secure_helper).is_empty());
        assert!(!hub.secure_desktop_needed());

        // UAC / lock: no "offline" status; the secure helper gets the viewer and the input.
        hub.on_helper_message(IpcMessage::DesktopLocked { locked: true });
        hub.set_session_locked(true);
        assert!(hub.secure_desktop_needed());
        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok())
                .any(|m| matches!(m, Message::Status { online: false, .. })),
            "the link must not report the PC as unavailable"
        );
        assert_eq!(kinds(&secure_helper), ["leave", "join"]);
        hub.forward_from_viewer(id, key.clone());
        assert_eq!(kinds(&secure_helper), ["input"]);
        assert!(
            kinds(&user_helper).is_empty(),
            "input must not go to the user helper"
        );
        // The user helper's stale picture is not shown meanwhile.
        hub.on_user_helper_message(IpcMessage::Wire(Message::VideoFrame {
            ts_us: 1,
            keyframe: true,
            data: vec![1],
        }));
        assert!(rx.try_recv().is_err());

        // Back to the normal desktop: secure helper released, user helper restarts cleanly.
        hub.set_session_locked(false);
        hub.on_helper_message(IpcMessage::DesktopLocked { locked: false });
        assert!(!hub.secure_desktop_needed());
        assert_eq!(kinds(&secure_helper), ["leave"]);
        assert_eq!(kinds(&user_helper), ["leave", "join"]);
        hub.forward_from_viewer(id, key);
        assert_eq!(kinds(&user_helper), ["input"]);
        hub.detach_secure(token);
        Ok(())
    }

    #[test]
    fn input_from_an_unjoined_viewer_goes_nowhere_and_leave_is_idempotent() -> DeskResult<()> {
        let hub = hub()?;
        let (id, _rx) = hub.register_viewer("A");
        hub.forward_from_viewer(id, Message::RequestKeyframe);
        hub.viewer_leave(id);
        hub.viewer_join(id);
        hub.viewer_join(id);
        assert_eq!(hub.joined_count(), 1);
        hub.remove_viewer(id);
        assert_eq!(hub.joined_count(), 0);
        Ok(())
    }

    fn input() -> Message {
        Message::InputEvent(desk_protocol::InputPayload::Key {
            scancode: 30,
            down: true,
        })
    }

    fn drain(conn: &IpcConnection) -> Vec<IpcMessage> {
        let mut out = Vec::new();
        while let Ok(Some(m)) = conn.recv_timeout(std::time::Duration::from_millis(150)) {
            out.push(m);
        }
        out
    }

    fn copied(text: &str) -> Message {
        Message::Clipboard(ClipboardMessage::Text(text.to_string()))
    }

    /// Whether text copied on either side currently reaches the other one.
    fn clipboard_moves(
        hub: &Hub,
        id: ViewerId,
        rx: &Receiver<Message>,
        helper: &IpcConnection,
    ) -> (bool, bool) {
        let _ = drain(helper);
        while rx.try_recv().is_ok() {}
        hub.forward_from_viewer(id, copied("panel text"));
        hub.on_user_helper_message(IpcMessage::Wire(copied("pc text")));
        let to_pc = drain(helper).contains(&IpcMessage::Wire(copied("panel text")));
        let to_panel = std::iter::from_fn(|| rx.try_recv().ok()).any(|m| m == copied("pc text"));
        (to_pc, to_panel)
    }

    fn select(screen: &str) -> Message {
        Message::SelectMonitor {
            id: screen.to_string(),
        }
    }

    /// The special messages a helper received, drained.
    fn specials(conn: &IpcConnection) -> Vec<Message> {
        drain(conn)
            .into_iter()
            .filter_map(|m| match m {
                IpcMessage::Wire(
                    wire @ (Message::SelectMonitor { .. } | Message::SystemAction(_)),
                ) => Some(wire),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn screen_and_system_keys_follow_the_control_rules() -> DeskResult<()> {
        let (hub, id, rx, helper) = hub_with_helper()?;
        let lock_pc = Message::SystemAction(SystemAction::Lock);
        let sas = Message::SystemAction(SystemAction::SecureAttention);
        let notices = |rx: &Receiver<Message>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|m| match m {
                    Message::Notice { kind } => Some(kind),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        hub.forward_from_viewer(id, select("DISPLAY2"));
        hub.forward_from_viewer(id, lock_pc.clone());
        assert_eq!(specials(&helper), [select("DISPLAY2"), lock_pc.clone()]);

        // Without the service nothing can raise Ctrl+Alt+Del: the viewer is told so.
        hub.forward_from_viewer(id, sas.clone());
        assert_eq!(notices(&rx), [NoticeKind::SecureAttentionUnavailable]);
        assert!(specials(&helper).is_empty());

        // In service mode the service raises it; the helper never sees it.
        hub.control().set_service_mode(true);
        *lock(&hub.secure_attention) = || Some(NoticeKind::SecureAttentionBlocked);
        hub.forward_from_viewer(id, sas.clone());
        assert_eq!(notices(&rx), [NoticeKind::SecureAttentionBlocked]);
        *lock(&hub.secure_attention) = || None;
        hub.forward_from_viewer(id, sas.clone());
        assert!(notices(&rx).is_empty());

        // Watch only: no action at all; a lone viewer may still pick the screen it watches.
        hub.set_view_only(true);
        let _ = notices(&rx);
        hub.forward_from_viewer(id, lock_pc.clone());
        hub.forward_from_viewer(id, sas);
        assert!(notices(&rx).is_empty());
        assert!(specials(&helper).is_empty());
        hub.forward_from_viewer(id, select("DISPLAY1"));
        assert_eq!(specials(&helper), [select("DISPLAY1")]);
        // With a second viewer the watch-only one may no longer switch it.
        let (other, _other_rx) = hub.register_viewer("B");
        hub.viewer_join(other);
        hub.forward_from_viewer(id, select("DISPLAY2"));
        assert!(specials(&helper).is_empty());
        Ok(())
    }

    #[test]
    fn the_chosen_screen_is_repeated_to_a_new_helper_until_nobody_watches() -> DeskResult<()> {
        let (hub, id, _rx, _first) = hub_with_helper()?;
        hub.forward_from_viewer(id, select("DISPLAY2"));
        let (service_end, second) = pipe_pair()?;
        hub.attach_helper(service_end);
        assert_eq!(specials(&second), [select("DISPLAY2")]);

        hub.viewer_leave(id);
        hub.viewer_join(id);
        let (service_end, third) = pipe_pair()?;
        hub.attach_helper(service_end);
        assert!(specials(&third).is_empty());
        Ok(())
    }

    #[test]
    fn clipboard_text_moves_only_while_every_rule_allows_it() -> DeskResult<()> {
        let (hub, id, rx, helper) = hub_with_helper()?;
        let share = |on| Message::Clipboard(ClipboardMessage::Share(on));
        let open = (true, true);
        let closed = (false, false);
        assert_eq!(clipboard_moves(&hub, id, &rx, &helper), closed, "not asked");
        hub.forward_from_viewer(id, share(true));
        assert_eq!(clipboard_moves(&hub, id, &rx, &helper), open);

        hub.set_view_only(true);
        assert_eq!(clipboard_moves(&hub, id, &rx, &helper), closed, "view only");
        hub.set_view_only(false);
        hub.set_shared_clipboard(false);
        assert_eq!(
            clipboard_moves(&hub, id, &rx, &helper),
            closed,
            "setting off"
        );
        hub.set_shared_clipboard(true);
        hub.on_helper_message(IpcMessage::DesktopLocked { locked: true });
        assert_eq!(
            clipboard_moves(&hub, id, &rx, &helper),
            closed,
            "secure desktop"
        );
        hub.on_helper_message(IpcMessage::DesktopLocked { locked: false });
        hub.set_session_locked(true);
        assert_eq!(clipboard_moves(&hub, id, &rx, &helper), closed, "locked");
        hub.set_session_locked(false);
        hub.viewer_leave(id);
        assert_eq!(
            clipboard_moves(&hub, id, &rx, &helper),
            closed,
            "background tab"
        );
        hub.viewer_join(id);
        assert_eq!(clipboard_moves(&hub, id, &rx, &helper), open);
        hub.forward_from_viewer(id, share(false));
        assert_eq!(clipboard_moves(&hub, id, &rx, &helper), closed, "opted out");
        Ok(())
    }

    #[test]
    fn clipboard_text_never_reaches_the_secure_desktop_helper() -> DeskResult<()> {
        let (hub, id, rx, user_helper) = hub_with_helper()?;
        let (secure_service_end, secure_helper) = pipe_pair()?;
        hub.attach_secure(secure_service_end);
        hub.forward_from_viewer(id, Message::Clipboard(ClipboardMessage::Share(true)));
        let clipboard = |m: &IpcMessage| matches!(m, IpcMessage::Wire(Message::Clipboard(_)));
        // On the user's desktop the text goes to the user helper alone.
        assert_eq!(clipboard_moves(&hub, id, &rx, &user_helper), (true, true));
        assert!(!drain(&secure_helper).iter().any(clipboard));
        // While the secure helper serves the viewer, it goes to neither.
        hub.set_session_locked(true);
        assert_eq!(clipboard_moves(&hub, id, &rx, &user_helper), (false, false));
        assert!(!drain(&secure_helper).iter().any(clipboard));
        Ok(())
    }

    #[test]
    fn clipboard_text_over_the_limit_is_not_relayed() -> DeskResult<()> {
        let (hub, id, rx, helper) = hub_with_helper()?;
        hub.forward_from_viewer(id, Message::Clipboard(ClipboardMessage::Share(true)));
        let _ = drain(&helper);
        while rx.try_recv().is_ok() {}
        let big = "x".repeat(CLIPBOARD_TEXT_MAX + 1);
        hub.forward_from_viewer(id, copied(&big));
        hub.on_user_helper_message(IpcMessage::Wire(copied(&big)));
        assert!(drain(&helper).is_empty());
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn view_only_drops_input_but_keeps_keyframe_requests_and_resets_per_hub() -> DeskResult<()> {
        let (hub, id, rx, helper) = hub_with_helper()?;
        let _ = drain(&helper);
        hub.forward_from_viewer(id, input());
        assert!(drain(&helper)
            .iter()
            .any(|m| matches!(m, IpcMessage::Wire(Message::InputEvent(_)))));

        hub.on_helper_message(IpcMessage::SetViewOnly { enabled: true });
        let seen = drain(&helper);
        assert!(seen
            .iter()
            .any(|m| matches!(m, IpcMessage::AgentInfo(i) if i.view_only)));
        hub.forward_from_viewer(id, input());
        hub.forward_from_viewer(id, Message::RequestKeyframe);
        let seen = drain(&helper);
        assert!(!seen
            .iter()
            .any(|m| matches!(m, IpcMessage::Wire(Message::InputEvent(_)))));
        assert!(seen
            .iter()
            .any(|m| matches!(m, IpcMessage::Wire(Message::RequestKeyframe))));
        let notices: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|m| match m {
                Message::Notice { kind } => Some(kind),
                _ => None,
            })
            .collect();
        assert_eq!(notices, vec![NoticeKind::ViewOnlyOn]);

        hub.on_helper_message(IpcMessage::SetViewOnly { enabled: false });
        let _ = drain(&helper);
        hub.forward_from_viewer(id, input());
        assert!(drain(&helper)
            .iter()
            .any(|m| matches!(m, IpcMessage::Wire(Message::InputEvent(_)))));

        // A restarted service starts with the switch off.
        assert!(!self::hub()?.control().view_only());
        Ok(())
    }

    #[test]
    fn a_late_viewer_is_told_that_view_only_is_on() -> DeskResult<()> {
        let hub = hub()?;
        hub.set_view_only(true);
        let (id, rx) = hub.register_viewer("late");
        hub.viewer_join(id);
        let kinds: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(kinds.contains(&Message::Notice {
            kind: NoticeKind::ViewOnlyOn
        }));
        Ok(())
    }

    #[test]
    fn disconnect_all_notifies_closes_every_viewer_and_tells_the_helper() -> DeskResult<()> {
        let (hub, _id, rx_a, helper) = hub_with_helper()?;
        let (b, rx_b) = hub.register_viewer("B"); // paired but not watching
        let _ = b;
        let _ = drain(&helper);

        assert_eq!(hub.disconnect_all(), 2);
        assert_eq!(hub.joined_count(), 0);
        for rx in [&rx_a, &rx_b] {
            let mut got = Vec::new();
            let closed = loop {
                match rx.try_recv() {
                    Ok(m) => got.push(m),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break true,
                    Err(std::sync::mpsc::TryRecvError::Empty) => break false,
                }
            };
            assert!(got.contains(&Message::Notice {
                kind: NoticeKind::DisconnectedByHost
            }));
            assert!(closed, "the sender must be dropped so the bridge ends");
        }
        let seen = drain(&helper);
        assert!(seen
            .iter()
            .any(|m| matches!(m, IpcMessage::Wire(Message::ViewerLeave))));
        // The bridge's own cleanup afterwards is a harmless no-op.
        hub.remove_viewer(b);
        Ok(())
    }

    #[test]
    fn pairing_request_without_a_helper_still_creates_a_code() -> DeskResult<()> {
        let hub = hub()?;
        hub.on_helper_message(IpcMessage::PairingCodeRequest);
        assert!(hub.with_pairing(|pm| pm.active_code().is_some()));
        Ok(())
    }

    #[test]
    fn consent_gate_blocks_frames_and_input_until_approved() -> DeskResult<()> {
        use desk_crypto::TrustStore;
        let mut trust = TrustStore::in_memory();
        let peer_identity = DeviceIdentity::generate()?;
        trust.add(peer_identity.public_key())?;

        let hub = Hub::new_with_options(
            DeviceIdentity::generate()?,
            PairingManager::with_trust(trust),
            true, // consent gate enabled
        );

        let events = Arc::new(Mutex::new(Vec::new()));
        let ev_clone = Arc::clone(&events);
        hub.set_consent_listener(Some(Arc::new(move |ev| {
            lock(&ev_clone).push(ev);
        })));

        let dev_id = peer_identity.device_id();
        let (id, rx) = hub.register_viewer(&dev_id);

        // 1. Pending consent request emitted
        let req = hub.pending_request().expect("must have pending request");
        assert_eq!(req.request_id, "req-1");
        assert!(req.known, "peer was added to trust store, must be known");

        // 2. Viewer requests to join before consent: NO frames or join dispatched
        hub.viewer_join(id);
        assert_eq!(hub.joined_count(), 0, "must not join while pending");

        // Helper sends video frame: MUST NOT reach viewer
        hub.on_helper_message(frame(true));
        assert!(
            rx.try_recv().is_err(),
            "no frame can leak to unapproved viewer"
        );

        // Viewer sends input: MUST NOT be forwarded
        hub.forward_from_viewer(id, input());

        // 3. User approves with "view" mode
        hub.answer_consent("req-1", "view", false)
            .expect("approval ok");
        assert_eq!(hub.joined_count(), 1, "viewer should be joined now");
        assert!(hub.pending_request().is_none());
        assert_eq!(
            hub.active_session().map(|s| s.mode),
            Some("view".to_string())
        );

        // Frames now reach the viewer
        hub.on_helper_message(frame(true));
        let got_frame = std::iter::from_fn(|| rx.try_recv().ok())
            .any(|m| matches!(m, Message::VideoFrame { .. }));
        assert!(got_frame, "frame must reach approved viewer");

        // But in view mode, input is dropped
        hub.forward_from_viewer(id, input());

        // 4. Switch mode to "control"
        hub.set_incoming_mode("control");
        assert_eq!(
            hub.active_session().map(|s| s.mode),
            Some("control".to_string())
        );

        // Disconnect
        hub.disconnect_incoming();
        assert_eq!(hub.joined_count(), 0);
        assert!(hub.active_session().is_none());

        Ok(())
    }

    #[test]
    fn consent_gate_reject_sends_status_and_disconnects() -> DeskResult<()> {
        let hub = Hub::new_with_options(
            DeviceIdentity::generate()?,
            PairingManager::new(),
            true, // consent gate enabled
        );
        let (_id, rx) = hub.register_viewer("stranger");
        assert!(hub.pending_request().is_some());

        hub.answer_consent("req-1", "reject", false)
            .expect("reject ok");
        assert!(hub.pending_request().is_none());
        assert!(hub.active_session().is_none());

        // Stranger receives offline status and sender drops
        let msg = rx.try_recv().expect("should receive status");
        assert_eq!(
            msg,
            Message::Status {
                online: false,
                latency_ms: 0
            }
        );
        assert_eq!(hub.joined_count(), 0);
        Ok(())
    }

    #[test]
    fn consent_gate_timeout_rejects_session() -> DeskResult<()> {
        let hub = Hub::new_with_options(
            DeviceIdentity::generate()?,
            PairingManager::new(),
            true, // consent gate enabled
        );
        let (id, rx) = hub.register_viewer("stranger");
        assert!(hub.pending_request().is_some());

        let expired = hub.handle_timeout("req-1", id);
        assert!(expired, "timeout should trigger rejection");
        assert!(hub.pending_request().is_none());

        let msg = rx.try_recv().expect("should receive status");
        assert_eq!(
            msg,
            Message::Status {
                online: false,
                latency_ms: 0
            }
        );
        Ok(())
    }

    /// DAPP-104 M3: "disconnect all" leaves no stale pending request or active session behind.
    #[test]
    fn disconnect_all_clears_pending_request_and_active_session() -> DeskResult<()> {
        use desk_crypto::TrustStore;
        let mut trust = TrustStore::in_memory();
        let peer = DeviceIdentity::generate()?;
        trust.add(peer.public_key())?;
        let hub = Hub::new_with_options(
            DeviceIdentity::generate()?,
            PairingManager::with_trust(trust),
            true,
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        hub.set_consent_listener(Some(Arc::new(move |ev| lock(&sink).push(ev))));
        let (_id, _rx) = hub.register_viewer(&peer.device_id());
        assert!(
            hub.pending_request().is_some(),
            "precondition: a request waits"
        );

        assert_eq!(hub.disconnect_all(), 1);

        assert!(
            hub.pending_request().is_none(),
            "pending request must be cleared"
        );
        assert!(
            hub.active_session().is_none(),
            "active session must be cleared"
        );
        assert!(
            lock(&events)
                .iter()
                .any(|e| matches!(e, ConsentEvent::Ended { reason } if reason == "host")),
            "the panel must be told the session ended"
        );
        Ok(())
    }

    /// DAPP-104 M4: answering "always allow" persists the choice (written after the state
    /// lock is released) and the next connection of that device skips the prompt.
    #[test]
    fn always_allow_answer_is_remembered_without_holding_the_state_lock() -> DeskResult<()> {
        use desk_crypto::TrustStore;
        let mut trust = TrustStore::in_memory();
        let peer = DeviceIdentity::generate()?;
        trust.add(peer.public_key())?;
        let hub = Hub::new_with_options(
            DeviceIdentity::generate()?,
            PairingManager::with_trust(trust),
            true,
        );
        let (id, _rx) = hub.register_viewer(&peer.device_id());
        let req = hub.pending_request().expect("request");
        hub.answer_consent(&req.request_id, "control", true)
            .map_err(desk_error::DeskError::Service)?;
        assert!(hub.pending_request().is_none());
        // Both locks are free again: a viewer lookup and a pairing read do not block.
        hub.remove_viewer(id);
        let remembered =
            hub.with_pairing(|p| p.trust().is_device_always_allowed(&peer.device_id()));
        assert!(remembered, "the always-allow choice must be persisted");
        let (_id2, _rx2) = hub.register_viewer(&peer.device_id());
        assert!(
            hub.pending_request().is_none(),
            "no second prompt for the same device"
        );
        Ok(())
    }

    /// DAPP-104: removing a pairing forgets only that device and drops its viewers.
    #[test]
    fn unpair_device_forgets_the_peer_and_drops_its_viewers() -> DeskResult<()> {
        use desk_crypto::TrustStore;
        let mut trust = TrustStore::in_memory();
        let (a, b) = (DeviceIdentity::generate()?, DeviceIdentity::generate()?);
        trust.add(a.public_key())?;
        trust.add(b.public_key())?;
        let hub = Hub::new(
            DeviceIdentity::generate()?,
            PairingManager::with_trust(trust),
        );
        let (_ida, rx_a) = hub.register_viewer(&a.device_id());
        let (_idb, _rx_b) = hub.register_viewer(&b.device_id());

        assert!(hub.unpair_device(&a.device_id()));
        assert!(
            !hub.unpair_device(&a.device_id()),
            "second removal finds nothing"
        );

        let trusted = |d: &str| hub.with_pairing(|p| p.trust().is_device_trusted(d));
        assert!(!trusted(&a.device_id()));
        assert!(trusted(&b.device_id()), "the other peer stays paired");
        assert!(
            matches!(
                rx_a.recv_timeout(std::time::Duration::from_secs(1)),
                Ok(Message::Notice { .. })
            ),
            "the removed peer's viewer is told it was disconnected"
        );
        Ok(())
    }

    #[test]
    fn consent_gate_always_allow_bypasses_prompt() -> DeskResult<()> {
        use desk_crypto::TrustStore;
        let mut trust = TrustStore::in_memory();
        let peer_identity = DeviceIdentity::generate()?;
        trust.add(peer_identity.public_key())?;
        trust.set_device_always_allowed(&peer_identity.device_id(), true)?;

        let hub = Hub::new_with_options(
            DeviceIdentity::generate()?,
            PairingManager::with_trust(trust),
            true, // consent gate enabled
        );

        let (_id, _rx) = hub.register_viewer(&peer_identity.device_id());
        assert!(
            hub.pending_request().is_none(),
            "always_allow peers must not enter pending"
        );
        assert_eq!(
            hub.active_session().map(|s| s.mode),
            Some("control".to_string())
        );
        Ok(())
    }

    #[test]
    fn consent_gate_always_allow_preserves_view_mode() -> DeskResult<()> {
        use desk_crypto::TrustStore;
        let mut trust = TrustStore::in_memory();
        let peer_identity = DeviceIdentity::generate()?;
        trust.add(peer_identity.public_key())?;
        trust.set_device_always_allowed_with_mode(
            &peer_identity.device_id(),
            true,
            Some("view"),
        )?;

        let hub = Hub::new_with_options(
            DeviceIdentity::generate()?,
            PairingManager::with_trust(trust),
            true, // consent gate enabled
        );

        let (id, _rx) = hub.register_viewer(&peer_identity.device_id());
        assert!(
            hub.pending_request().is_none(),
            "always_allow peers must not enter pending"
        );
        assert_eq!(
            hub.active_session().map(|s| s.mode),
            Some("view".to_string())
        );

        hub.viewer_join(id);

        // Verify that input is dropped in view mode
        use desk_ipc::{pipe_access_sddl, IpcClient, IpcServer};
        static NEXT_TEST: AtomicU64 = AtomicU64::new(500);
        let pipe_name = format!(
            r"\\.\pipe\DeskRemote-hub-test-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::SeqCst)
        );
        let server = IpcServer::bind(
            &pipe_name,
            &pipe_access_sddl(&desk_ipc::current_user_sid()?),
        )?;
        let client = std::thread::spawn({
            let name = pipe_name.clone();
            move || IpcClient::connect(&name, Duration::from_secs(5))
        });
        let service_end = server
            .accept(Duration::from_secs(5))?
            .ok_or_else(|| desk_error::DeskError::Ipc("no client".to_string()))?;
        let helper_end = client
            .join()
            .map_err(|_| desk_error::DeskError::Ipc("client thread".to_string()))??;

        hub.attach_helper(service_end);

        // Drain any handshake messages like ViewersChanged
        while let Ok(Some(_)) = helper_end.recv_timeout(Duration::from_millis(50)) {}

        hub.forward_from_viewer(
            id,
            Message::InputEvent(desk_protocol::InputPayload::Key {
                scancode: 42,
                down: true,
            }),
        );

        let received = helper_end.recv_timeout(Duration::from_millis(50))?;
        assert!(
            received.is_none()
                || !matches!(
                    received,
                    Some(desk_ipc::IpcMessage::Wire(Message::InputEvent(_)))
                ),
            "input must be dropped when always_allow granted view mode"
        );
        Ok(())
    }

    #[test]
    fn agent_service_mode_has_consent_gate_disabled() -> DeskResult<()> {
        let hub = Hub::new(DeviceIdentity::generate()?, PairingManager::new());
        assert!(!hub.consent_gate_enabled());

        let (id, _rx) = hub.register_viewer("farm_viewer");
        assert!(
            hub.pending_request().is_none(),
            "farm PC agent gate is always off"
        );
        hub.viewer_join(id);
        assert_eq!(hub.joined_count(), 1);
        Ok(())
    }

    #[test]
    fn settings_change_only_through_the_user_helper_path() -> DeskResult<()> {
        let h = hub()?;
        let before = h.control().device_name();
        // The secure-desktop helper path ignores a Settings message.
        h.on_helper_message(IpcMessage::ChangeSetting(SettingChange::DeviceName(
            "Secure".to_string(),
        )));
        h.on_helper_message(IpcMessage::ChangeSetting(SettingChange::AutoUpdate(false)));
        assert_eq!(h.control().device_name(), before);
        assert!(h.control().auto_update());
        // The verified user helper's message is applied.
        h.on_user_helper_message(IpcMessage::ChangeSetting(SettingChange::DeviceName(
            "  Office PC ".to_string(),
        )));
        h.on_user_helper_message(IpcMessage::ChangeSetting(SettingChange::AutoUpdate(false)));
        assert_eq!(h.control().device_name(), "Office PC");
        assert!(!h.control().auto_update());
        Ok(())
    }

    #[test]
    fn a_refused_setting_changes_nothing() -> DeskResult<()> {
        let h = hub()?;
        let name = h.control().device_name();
        h.on_user_helper_message(IpcMessage::ChangeSetting(SettingChange::DeviceName(
            "   ".to_string(),
        )));
        h.on_user_helper_message(IpcMessage::ChangeSetting(SettingChange::MaxUploadMb(0)));
        // No service in this test: the start type cannot be changed.
        h.on_user_helper_message(IpcMessage::ChangeSetting(SettingChange::ServiceStart(
            ServiceStart::Manual,
        )));
        assert_eq!(h.control().device_name(), name);
        assert_eq!(
            h.transfers().max_upload_mb(),
            desk_config::clamp_upload_mb(100)
        );
        Ok(())
    }

    #[test]
    fn unattended_off_makes_a_locked_pc_unavailable() -> DeskResult<()> {
        let h = hub()?;
        h.set_session_locked(true);
        assert!(!lock(&h.state).unattended_denied());
        assert!(
            lock(&h.state).secure_wanted(),
            "locked screens are served by default"
        );
        h.on_user_helper_message(IpcMessage::ChangeSetting(SettingChange::AllowUnattended(
            false,
        )));
        assert!(lock(&h.state).unattended_denied());
        assert!(
            !lock(&h.state).secure_wanted(),
            "no secure-desktop helper when it is not allowed"
        );
        h.set_session_locked(false);
        assert!(
            !lock(&h.state).unattended_denied(),
            "an unlocked screen is always reachable"
        );
        Ok(())
    }

    /// Makes viewer `id` look slow: one probe stalls long enough to cap the bit rate, then
    /// arrives, so the cap stays without a hold.
    fn slow_down(hub: &Hub, id: ViewerId) {
        let link = hub.viewer_link(id).unwrap();
        let mut link = lock(&link);
        let now = std::time::Instant::now();
        let sent = now - Duration::from_secs(2);
        let first = link.on_sent(sent, 1_000);
        link.on_echo(sent + Duration::from_millis(10), first);
        let second = link.on_sent(sent, 1_000);
        assert!(link.rate(now).bitrate_bps > 0, "precondition: capped");
        link.on_echo(now, second);
    }

    /// The `VideoRate` messages waiting on the helper end, as `(bit rate, frame rate)`.
    fn rates(conn: &IpcConnection) -> Vec<(u32, u32)> {
        drain(conn)
            .into_iter()
            .filter_map(|m| match m {
                IpcMessage::VideoRate {
                    bitrate_bps, fps, ..
                } => Some((bitrate_bps, fps)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_limit_goes_away_with_the_slow_viewer() -> DeskResult<()> {
        let (hub, slow, _rx, helper) = hub_with_helper()?;
        let (fast, _rx_fast) = hub.register_viewer("B");
        hub.viewer_join(fast);
        slow_down(&hub, slow);
        hub.update_rate();
        assert!(matches!(rates(&helper)[..], [(bps, _)] if bps > 0));

        hub.viewer_leave(slow);
        assert_eq!(rates(&helper), [(0, 0)]);
        Ok(())
    }

    #[test]
    fn a_viewer_joining_or_leaving_next_to_the_slow_one_keeps_the_limit() -> DeskResult<()> {
        let (hub, slow, _rx, helper) = hub_with_helper()?;
        slow_down(&hub, slow);
        hub.update_rate();
        assert!(matches!(rates(&helper)[..], [(bps, _)] if bps > 0));

        let (fast, _rx_fast) = hub.register_viewer("B");
        hub.viewer_join(fast);
        hub.viewer_leave(fast);
        hub.update_rate();
        assert!(rates(&helper).is_empty(), "the helper still applies it");
        Ok(())
    }

    #[test]
    fn a_reconnected_helper_is_told_the_limit_again() -> DeskResult<()> {
        let (hub, slow, _rx, helper) = hub_with_helper()?;
        slow_down(&hub, slow);
        hub.update_rate();
        let limit = rates(&helper);

        let (service_end, restarted) = pipe_pair()?;
        hub.attach_helper(service_end);
        assert_eq!(rates(&restarted), limit);
        Ok(())
    }

    #[test]
    fn the_limit_follows_the_picture_to_the_secure_helper_and_back() -> DeskResult<()> {
        let (hub, slow, _rx, user_helper) = hub_with_helper()?;
        let (secure_service_end, secure_helper) = pipe_pair()?;
        hub.attach_secure(secure_service_end);
        slow_down(&hub, slow);
        hub.update_rate();
        let limit = rates(&user_helper);

        hub.set_session_locked(true);
        assert_eq!(rates(&secure_helper), limit);

        // The slow viewer leaves and comes back on a fast link while the screen is locked.
        hub.remove_viewer(slow);
        let (fast, _rx_fast) = hub.register_viewer("B");
        hub.viewer_join(fast);
        let _ = drain(&secure_helper);
        hub.set_session_locked(false);
        assert_eq!(rates(&user_helper), [(0, 0)]);
        Ok(())
    }
}
