//! The panel's transfer jobs against a real PC on loopback: files dropped on the screen arrive
//! whole, and a fetch survives a PC restart where it reconnects before the viewer session does.

#![allow(clippy::unwrap_used)]

use super::*;
use crate::backend::{Candidate, EventSink, PcInfo, ViewerSession};
use desk_crypto::{DeviceIdentity, PairingManager, TrustStore};
use desk_paths::DeskPaths;
use desk_service_core::{HostOptions, ServiceHost, TransferEvent};
use desk_transfer::MB;
use desk_transport::{connect, PeerTarget};
use std::sync::atomic::AtomicU16;
use std::sync::mpsc;

/// Longer than two retry pauses, so the transfer is refused before the viewer is back.
const VIEWER_BACK_AFTER: Duration = Duration::from_secs(5);

/// The connection layer of one paired panel; only file sessions are ever opened here.
struct Panel {
    port: AtomicU16,
    identity: DeviceIdentity,
    trust: Mutex<TrustStore>,
}

impl Panel {
    fn session(&self, code: Option<&str>) -> Session {
        let port = self.port.load(Ordering::SeqCst);
        let mut session = connect(PeerTarget::loopback(port)).unwrap();
        session
            .authenticate_as_client(&self.identity, &mut lock(&self.trust), code)
            .unwrap();
        session
    }

    /// Opens a viewer session, answering the PC's question when it asks one.
    fn watch(&self, host: &ServiceHost, code: Option<&str>) -> Session {
        let mut viewer = self.session(code);
        viewer.send(&Message::ViewerJoin).unwrap();
        let started = Instant::now();
        while host.hub().joined_count() == 0 {
            if let Some(req) = host.hub().pending_request() {
                host.hub()
                    .answer_consent(&req.request_id, "control", true)
                    .unwrap();
            }
            assert!(started.elapsed() < Duration::from_secs(10), "no session");
            std::thread::sleep(Duration::from_millis(20));
        }
        viewer
    }
}

impl Backend for Panel {
    fn list(&self, _: &[PairedPc]) -> Vec<PcInfo> {
        Vec::new()
    }

    fn discover(&self, _: &[PairedPc]) -> Vec<Candidate> {
        Vec::new()
    }

    fn pair(&self, _: &str, _: &str, _: Option<&str>) -> Result<PairedPc, PairError> {
        Err(PairError::Network)
    }

    fn connect(
        &self,
        _: &PairedPc,
        _: bool,
        _: EventSink,
    ) -> Result<Box<dyn ViewerSession>, PairError> {
        Err(PairError::Network)
    }

    fn open_session(&self, _: &PairedPc) -> Result<Session, PairError> {
        Ok(self.session(None))
    }
}

fn host(paths: &DeskPaths, identity: &DeviceIdentity) -> ServiceHost {
    let mut opts = HostOptions::for_panel_in_app(paths.clone(), Some(0), true);
    opts.custom_identity = Some(identity.clone());
    opts.custom_trust = Some(TrustStore::open(&paths.trusted_hosts_path()).unwrap());
    ServiceHost::start(opts).unwrap()
}

/// The bytes of the unfinished file in `dir`.
fn partial_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".partial"))
        .map(|e| e.metadata().unwrap().len())
        .sum()
}

fn paired_panel(host: &ServiceHost, work: &Path) -> Arc<Panel> {
    Arc::new(Panel {
        port: AtomicU16::new(host.port().unwrap()),
        identity: DeviceIdentity::generate().unwrap(),
        trust: Mutex::new(TrustStore::open(&work.join("panel.json")).unwrap()),
    })
}

fn pairing_code(host: &ServiceHost) -> String {
    host.hub()
        .with_pairing(PairingManager::create_pairing_code)
        .unwrap()
}

fn paired_pc() -> PairedPc {
    PairedPc {
        id: "pc".to_string(),
        name: "pc".to_string(),
        address: None,
        alias: None,
        monitor: None,
        ..PairedPc::default()
    }
}

#[test]
fn files_dropped_on_the_screen_arrive_byte_for_byte() {
    let work = tempfile::tempdir().unwrap();
    let paths = DeskPaths::custom(work.path().join("system"), work.path().join("user"));
    paths.mark_panel_pc().unwrap();
    let folder = work.path().join("dropped");
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    let files = [
        ("a.bin", 3 * MB as usize + 7),
        ("sub/b.bin", 60 * MB as usize),
    ];
    for (rel, len) in files {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        std::fs::write(folder.join(rel), data).unwrap();
    }
    let host = host(&paths, &DeviceIdentity::generate().unwrap());
    let hub = Arc::clone(host.hub());
    host.hub().transfers().set_max_upload_mb(100);
    host.hub()
        .transfers()
        .set_listener(Some(Arc::new(move |event| {
            let TransferEvent::Offer { transfer_id, .. } = event;
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || {
                // The listener runs before the host starts waiting; retry until it does.
                while !hub.transfers().answer(&transfer_id, true) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        })));
    let panel = paired_panel(&host, work.path());
    drop(panel.session(Some(&pairing_code(&host))));

    let (events, seen) = mpsc::channel::<(String, Value)>();
    let emit: Emit = Arc::new(move |name: &str, payload: Value| {
        let _ = events.send((name.to_string(), payload));
    });
    let backend: Arc<dyn Backend> = panel;
    // What `transfer_send` does with the paths of a drop.
    Arc::new(TransferManager::default()).send(
        &backend,
        &paired_pc(),
        vec![folder.display().to_string()],
        100,
        &emit,
    );
    let done = loop {
        let (name, payload) = seen.recv_timeout(Duration::from_secs(60)).unwrap();
        if name == "transfer://done" {
            break payload;
        }
    };
    assert_eq!(done["ok"], true, "{done}");
    let landed = paths.received_files_dir().join("dropped");
    for (rel, _) in files {
        let sent = std::fs::read(folder.join(rel)).unwrap();
        assert!(std::fs::read(landed.join(rel)).unwrap() == sent, "{rel}");
    }
    host.stop();
}

#[test]
fn a_fetch_waits_for_the_viewer_session_to_come_back() {
    let work = tempfile::tempdir().unwrap();
    let paths = DeskPaths::custom(work.path().join("system"), work.path().join("user"));
    paths.mark_panel_pc().unwrap();
    let identity = DeviceIdentity::generate().unwrap();
    let data: Vec<u8> = (0..48 * MB as usize).map(|i| (i % 251) as u8).collect();
    let source = work.path().join("long.bin");
    std::fs::write(&source, &data).unwrap();
    let into = work.path().join("fetched");

    let first = host(&paths, &identity);
    let panel = paired_panel(&first, work.path());
    let _viewer = panel.watch(&first, Some(&pairing_code(&first)));

    // The job thread waits once data has arrived, while the PC is restarted under it.
    let (events, seen) = mpsc::channel::<(String, Value)>();
    let (resume, resumed) = mpsc::channel::<()>();
    let gate = Mutex::new(Some(resumed));
    let emit: Emit = Arc::new(move |name: &str, payload: Value| {
        let started = payload["sent"].as_u64().is_some_and(|sent| sent > 0);
        let _ = events.send((name.to_string(), payload));
        if started {
            if let Some(resumed) = lock(&gate).take() {
                let _ = resumed.recv();
            }
        }
    });
    let backend: Arc<dyn Backend> = Arc::clone(&panel) as Arc<dyn Backend>;
    let transfers = Arc::new(TransferManager::default());
    transfers.fetch(
        &backend,
        &paired_pc(),
        source.display().to_string(),
        into.clone(),
        100,
        &emit,
    );
    let next = || seen.recv_timeout(Duration::from_secs(60)).unwrap();
    while next().1["sent"].as_u64().unwrap_or(0) == 0 {}
    first.stop();
    let second = host(&paths, &identity);
    panel.port.store(second.port().unwrap(), Ordering::SeqCst);
    resume.send(()).unwrap();

    let back = Instant::now() + VIEWER_BACK_AFTER;
    while Instant::now() < back {
        if let Ok((name, payload)) = seen.recv_timeout(Duration::from_millis(100)) {
            assert_ne!(name, "transfer://done", "gave up early: {payload}");
        }
    }
    let kept = partial_bytes(&into);
    assert!(kept > 0, "the unfinished file was deleted");
    let _viewer = panel.watch(&second, None);

    let mut continued_at = None;
    let done = loop {
        let (name, payload) = next();
        if name == "transfer://done" {
            break payload;
        }
        if let Some(sent) = payload["sent"].as_u64() {
            continued_at.get_or_insert(sent);
        }
    };
    assert_eq!(done["ok"], true, "{done}");
    assert!(continued_at.unwrap() >= kept, "started over");
    assert_eq!(std::fs::read(into.join("long.bin")).unwrap(), data);
    second.stop();
}
