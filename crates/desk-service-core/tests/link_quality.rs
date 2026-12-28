//! Measures picture delay, frame rate and bit rate through a slow link: a real host, the
//! authenticated transport, a proxy that limits the bit rate and a stand-in for the session
//! helper that produces "moving screen" frames at the rate it is told to.
//!
//! Run: `cargo test -p desk-service-core --release --test link_quality -- --ignored --nocapture`

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout
)]

use desk_crypto::{DeviceIdentity, PairingManager, TrustStore};
use desk_ipc::{pipe_access_sddl, IpcClient, IpcConnection, IpcMessage, IpcServer};
use desk_paths::DeskPaths;
use desk_protocol::{ClipboardMessage, InputPayload, Message};
use desk_service_core::{HostOptions, Hub, ServiceHost};
use desk_transport::{connect, PeerTarget, SlowLink};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FPS: u32 = 30;
/// Default bit rate of a 1080p30 picture.
const SOURCE_BPS: u32 = 9_000_000;
const KEY_EVERY: u32 = 900;

/// The fake capture pipeline: obeys `VideoRate` the way `MediaPipeline` does.
fn helper(
    hub: &Hub,
    conn: &IpcConnection,
    clock: Instant,
    done: &AtomicBool,
    got: &Mutex<Received>,
) {
    let (mut watching, mut key, mut since_key) = (false, false, 0u32);
    let (mut bps, mut fps, mut held) = (SOURCE_BPS, FPS, None::<Instant>);
    let mut next = Instant::now();
    let mut copied = Instant::now();
    while !done.load(Ordering::SeqCst) {
        match conn.recv_timeout(Duration::from_millis(3)) {
            Ok(Some(IpcMessage::Wire(Message::ViewerJoin))) => {
                (watching, key) = (true, true);
                hub.on_helper_message(IpcMessage::Wire(Message::VideoConfig {
                    codec: "h264".into(),
                    width: 1920,
                    height: 1080,
                    fps: FPS,
                }));
            }
            Ok(Some(IpcMessage::Wire(Message::RequestKeyframe))) => key = true,
            Ok(Some(IpcMessage::VideoRate {
                bitrate_bps,
                fps: cap,
                hold,
            })) => {
                bps = if bitrate_bps == 0 {
                    SOURCE_BPS
                } else {
                    bitrate_bps.min(SOURCE_BPS)
                };
                fps = if cap == 0 { FPS } else { cap };
                held = hold.then(|| Instant::now() + Duration::from_secs(1));
            }
            // The viewer stamps both with its send time, so the delay is read here.
            Ok(Some(IpcMessage::Wire(Message::InputEvent(InputPayload::Mouse { x, .. })))) => {
                let delay_ms = f64::from(
                    (clock.elapsed().as_millis() % 60_000) as u32 + 60_000 - u32::from(x),
                ) % 60_000.0;
                got.lock().unwrap().mouse.push(Sample {
                    at: clock.elapsed(),
                    delay_ms,
                    bytes: 0,
                });
            }
            Ok(Some(IpcMessage::Wire(Message::Clipboard(ClipboardMessage::Text(text))))) => {
                let sent: f64 = text.parse().unwrap();
                got.lock().unwrap().clipboard_in.push(Sample {
                    at: clock.elapsed(),
                    delay_ms: clock.elapsed().as_secs_f64() * 1000.0 - sent,
                    bytes: 0,
                });
            }
            _ => {}
        }
        if copied.elapsed() >= Duration::from_secs(1) {
            copied = Instant::now();
            let text = (clock.elapsed().as_secs_f64() * 1000.0).to_string();
            hub.on_user_helper_message(IpcMessage::Wire(Message::Clipboard(
                ClipboardMessage::Text(text),
            )));
        }
        if !watching || Instant::now() < next {
            continue;
        }
        next = Instant::now().max(next + Duration::from_secs(1) / fps);
        if held.is_some_and(|until| Instant::now() < until) {
            continue;
        }
        since_key += 1;
        let keyframe = std::mem::take(&mut key) || since_key >= KEY_EVERY;
        if keyframe {
            since_key = 0;
        }
        let bytes = (bps / fps / 8) as usize * if keyframe { 5 } else { 1 };
        hub.on_helper_message(IpcMessage::Wire(Message::VideoFrame {
            ts_us: clock.elapsed().as_micros() as u64,
            keyframe,
            data: vec![7; bytes],
        }));
    }
}

/// One received frame or ping echo.
#[derive(Clone, Copy)]
struct Sample {
    at: Duration,
    delay_ms: f64,
    bytes: usize,
}

#[derive(Default)]
struct Received {
    frames: Vec<Sample>,
    echoes: Vec<Sample>,
    mouse: Vec<Sample>,
    clipboard_in: Vec<Sample>,
    clipboard_out: Vec<Sample>,
}

struct Rig {
    _host: ServiceHost,
    _work: tempfile::TempDir,
    link: SlowLink,
    clock: Instant,
    got: Arc<Mutex<Received>>,
    done: Arc<AtomicBool>,
}

impl Rig {
    fn start(bits_per_sec: u64) -> Self {
        let work = tempfile::tempdir().unwrap();
        let paths = DeskPaths::custom(work.path().join("system"), work.path().join("user"));
        paths.mark_panel_pc().unwrap();
        let mut opts = HostOptions::for_panel_in_app(paths.clone(), Some(0), true);
        opts.custom_identity = Some(DeviceIdentity::generate().unwrap());
        opts.custom_trust = Some(TrustStore::open(&paths.trusted_hosts_path()).unwrap());
        opts.consent_gate = false;
        let host = ServiceHost::start(opts).unwrap();

        static NEXT: AtomicU32 = AtomicU32::new(0);
        let pipe = format!(
            r"\\.\pipe\DeskRemote-link-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let sddl = pipe_access_sddl(&desk_ipc::current_user_sid().unwrap());
        let server = IpcServer::bind(&pipe, &sddl).unwrap();
        let client = std::thread::spawn(move || IpcClient::connect(&pipe, Duration::from_secs(5)));
        let service_end = server.accept(Duration::from_secs(5)).unwrap().unwrap();
        let helper_end = client.join().unwrap().unwrap();
        let hub = Arc::clone(host.hub());
        hub.attach_helper(service_end);

        let clock = Instant::now();
        let got: Arc<Mutex<Received>> = Arc::default();
        let seen = Arc::clone(&got);
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&done);
        std::thread::spawn(move || helper(&hub, &helper_end, clock, &stop, &seen));

        let link = SlowLink::start(host.port().unwrap(), bits_per_sec).unwrap();
        let code = host
            .hub()
            .with_pairing(PairingManager::create_pairing_code)
            .unwrap();
        let mut trust = TrustStore::open(&work.path().join("viewer-trust.json")).unwrap();
        let mut session = connect(PeerTarget::loopback(link.port())).unwrap();
        session
            .authenticate_as_client(
                &DeviceIdentity::generate().unwrap(),
                &mut trust,
                Some(&code),
            )
            .unwrap();
        session.send(&Message::ViewerJoin).unwrap();
        session.send(&Message::RequestKeyframe).unwrap();
        session
            .send(&Message::Clipboard(ClipboardMessage::Share(true)))
            .unwrap();
        let (mut reader, writer) = session.split().unwrap();
        let writer = Arc::new(Mutex::new(writer));

        // The panel: echoes probes and pings once a second.
        let (sink, echo, stop) = (Arc::clone(&got), Arc::clone(&writer), Arc::clone(&done));
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let Ok(msg) = reader.recv() else {
                    break;
                };
                let at = clock.elapsed();
                let since = |us: u64| (at.as_micros() as u64).saturating_sub(us) as f64 / 1000.0;
                match msg {
                    Message::Ping { ts } => {
                        let _ = echo.lock().unwrap().send(&Message::Pong { ts });
                    }
                    Message::VideoFrame { ts_us, data, .. } => {
                        sink.lock().unwrap().frames.push(Sample {
                            at,
                            delay_ms: since(ts_us),
                            bytes: data.len(),
                        });
                    }
                    Message::Pong { ts } => sink.lock().unwrap().echoes.push(Sample {
                        at,
                        delay_ms: since(ts),
                        bytes: 0,
                    }),
                    Message::Clipboard(ClipboardMessage::Text(text)) => {
                        let sent: f64 = text.parse().unwrap();
                        sink.lock().unwrap().clipboard_out.push(Sample {
                            at,
                            delay_ms: at.as_secs_f64() * 1000.0 - sent,
                            bytes: 0,
                        });
                    }
                    _ => {}
                }
            }
        });
        let (input, stop) = (Arc::clone(&writer), Arc::clone(&done));
        std::thread::spawn(move || {
            for n in 0u32.. {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let ms = clock.elapsed().as_millis() as u32;
                let mouse = Message::InputEvent(InputPayload::Mouse {
                    x: u16::try_from(ms % 60_000).unwrap(),
                    y: 0,
                    buttons: 0,
                    wheel: 0,
                });
                if input.lock().unwrap().send(&mouse).is_err() {
                    break;
                }
                if n % 20 == 0 {
                    let text = (clock.elapsed().as_secs_f64() * 1000.0).to_string();
                    let msg = Message::Clipboard(ClipboardMessage::Text(text));
                    let _ = input.lock().unwrap().send(&msg);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let stop = Arc::clone(&done);
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let ts = clock.elapsed().as_micros() as u64;
                if writer.lock().unwrap().send(&Message::Ping { ts }).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        Self {
            _host: host,
            _work: work,
            link,
            clock,
            got,
            done,
        }
    }

    /// Prints what arrived between `from` and now.
    fn report(&self, label: &str, from: Duration) {
        let secs = (self.clock.elapsed() - from).as_secs_f64();
        let got = self.got.lock().unwrap();
        let window = |all: &[Sample]| -> Vec<Sample> {
            all.iter().filter(|s| s.at >= from).copied().collect()
        };
        let frames = window(&got.frames);
        let (median, p95) = percentiles(&frames);
        let (ping_median, ping_p95) = percentiles(&window(&got.echoes));
        let bytes: usize = frames.iter().map(|s| s.bytes).sum();
        println!(
            "| {label} | {median:.0} | {p95:.0} | {:.1} | {:.2} | {ping_median:.0} | {ping_p95:.0} |",
            frames.len() as f64 / secs,
            bytes as f64 * 8.0 / secs / 1e6
        );
        for (name, all) in [
            ("mouse panel->PC", &got.mouse),
            ("clipboard panel->PC", &got.clipboard_in),
            ("clipboard PC->panel", &got.clipboard_out),
        ] {
            let samples = window(all);
            let (median, p95) = percentiles(&samples);
            println!(
                "  {label}: {name} median {median:.0} ms, p95 {p95:.0} ms, {} arrived",
                samples.len()
            );
        }
    }

    /// Seconds until a full second delivers at least `bits` after `from`.
    fn recovery(&self, from: Duration, bits: f64, limit: Duration) -> Option<f64> {
        while self.clock.elapsed() - from < limit {
            std::thread::sleep(Duration::from_millis(250));
            let got = self.got.lock().unwrap();
            let now = self.clock.elapsed();
            let last_second: usize = got
                .frames
                .iter()
                .rev()
                .take_while(|s| now - s.at <= Duration::from_secs(1))
                .map(|s| s.bytes)
                .sum();
            if now - from > Duration::from_secs(1) && last_second as f64 * 8.0 >= bits {
                return Some((now - from).as_secs_f64());
            }
        }
        None
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}

fn percentiles(samples: &[Sample]) -> (f64, f64) {
    let mut delays: Vec<f64> = samples.iter().map(|s| s.delay_ms).collect();
    delays.sort_by(f64::total_cmp);
    let at = |q: f64| {
        delays
            .get(((delays.len() as f64 - 1.0) * q).round() as usize)
            .copied()
            .unwrap_or(f64::NAN)
    };
    (at(0.5), at(0.95))
}

fn steady(label: &str, bits_per_sec: u64) {
    let rig = Rig::start(bits_per_sec);
    let opened = rig.clock.elapsed();
    std::thread::sleep(Duration::from_secs(5));
    rig.report(&format!("{label}, first 5 s"), opened);
    let from = rig.clock.elapsed();
    std::thread::sleep(Duration::from_secs(30));
    rig.report(label, from);
}

#[test]
#[ignore = "three minute measurement"]
fn slow_link_table() {
    println!(
        "| link | delay median ms | delay p95 ms | fps | Mbit/s | ping median ms | ping p95 ms |"
    );
    println!("|---|---|---|---|---|---|---|");
    steady("unlimited", 0);
    steady("8 Mbit/s", 8_000_000);
    steady("3 Mbit/s", 3_000_000);
    steady("1 Mbit/s", 1_000_000);

    let rig = Rig::start(1_000_000);
    std::thread::sleep(Duration::from_secs(20));
    let opened = rig.clock.elapsed();
    rig.link.set_rate(20_000_000);
    let took = rig.recovery(opened, 8_000_000.0, Duration::from_secs(60));
    println!("recovery 1 -> 20 Mbit/s to 8 Mbit/s delivered: {took:?} s");
}
