//! # Slow-link stand-in for tests
//!
//! ## Responsibility
//! A loopback TCP proxy that lets data from the target through at a chosen bit rate, so link
//! behaviour is measured without touching the PC's network settings.
//!
//! ## Scope Boundaries
//! - Behind the `throttle` feature; never part of a shipped binary.
//!
//! ## Dependencies
//! Std networking only.

use desk_error::{DeskError, DeskResult};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Sender, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bytes moved per pacing step (small, so the rate is smooth).
const CHUNK: usize = 1500;
/// Steps the shared queue holds (about 100 ms at 8 Mbit/s).
const QUEUE: usize = 64;
/// Steps one direction of one connection may have under way.
const WINDOW: usize = 48;

pub struct SlowLink {
    port: u16,
    bits_per_sec: Arc<AtomicU64>,
}

impl SlowLink {
    /// Proxies one connection to `127.0.0.1:target`. `0` bit/s means unlimited.
    pub fn start(target: u16, bits_per_sec: u64) -> DeskResult<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(DeskError::Io)?;
        let port = listener.local_addr().map_err(DeskError::Io)?.port();
        let rate = Arc::new(AtomicU64::new(bits_per_sec));
        let limit = Arc::clone(&rate);
        std::thread::spawn(move || {
            let Ok((near, _)) = listener.accept() else {
                return;
            };
            let Ok(far) = TcpStream::connect((Ipv4Addr::LOCALHOST, target)) else {
                return;
            };
            let _ = near.set_nodelay(true);
            let _ = far.set_nodelay(true);
            if let (Ok(near_read), Ok(far_write)) = (near.try_clone(), far.try_clone()) {
                std::thread::spawn(move || pump(near_read, far_write, None));
            }
            pump(far, near, Some(&limit));
        });
        Ok(Self {
            port,
            bits_per_sec: rate,
        })
    }

    /// Proxies any number of connections through one bottleneck of `bits_per_sec` in each
    /// direction: all of them wait in the same first-in-first-out queue, as behind a router.
    pub fn start_shared(target: u16, bits_per_sec: u64) -> DeskResult<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(DeskError::Io)?;
        let port = listener.local_addr().map_err(DeskError::Io)?.port();
        let rate = Arc::new(AtomicU64::new(bits_per_sec));
        let down = queue(Arc::clone(&rate));
        let up = queue(Arc::clone(&rate));
        std::thread::spawn(move || {
            while let Ok((near, _)) = listener.accept() {
                let Ok(far) = TcpStream::connect((Ipv4Addr::LOCALHOST, target)) else {
                    break;
                };
                let _ = near.set_nodelay(true);
                let _ = far.set_nodelay(true);
                let (Ok(near_read), Ok(far_write)) = (near.try_clone(), far.try_clone()) else {
                    break;
                };
                feed(near_read, far_write, up.clone());
                feed(far, near, down.clone());
            }
        });
        Ok(Self {
            port,
            bits_per_sec: rate,
        })
    }

    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn set_rate(&self, bits_per_sec: u64) {
        self.bits_per_sec.store(bits_per_sec, Ordering::SeqCst);
    }
}

/// Bytes on their way to one end; `None` closes it.
type Packet = Option<Vec<u8>>;

/// The bottleneck: one thread lets what is queued pass at the chosen rate. It never waits for
/// a receiver, so a slow reader holds back only its own connection.
fn queue(limit: Arc<AtomicU64>) -> SyncSender<(Sender<Packet>, Packet)> {
    let (tx, rx) = sync_channel::<(Sender<Packet>, Packet)>(QUEUE);
    std::thread::spawn(move || {
        let mut free_at = Instant::now();
        for (to, data) in rx {
            if let Some(data) = &data {
                pace(&mut free_at, data.len(), limit.load(Ordering::SeqCst));
            }
            let _ = to.send(data);
        }
    });
    tx
}

/// Carries one direction of one connection through `queue`, holding at most `WINDOW` steps in
/// flight the way a TCP window does.
fn feed(mut from: TcpStream, mut to: TcpStream, queue: SyncSender<(Sender<Packet>, Packet)>) {
    let (arrive, arrived) = channel::<Packet>();
    let (credit, credits) = sync_channel::<()>(WINDOW);
    std::thread::spawn(move || {
        for data in arrived {
            let Some(data) = data else { break };
            if to.write_all(&data).is_err() {
                break;
            }
            let _ = credits.recv();
        }
        let _ = to.shutdown(Shutdown::Both);
    });
    std::thread::spawn(move || {
        let mut buf = [0u8; CHUNK];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            if credit.send(()).is_err()
                || queue
                    .send((arrive.clone(), Some(buf[..n].to_vec())))
                    .is_err()
            {
                return;
            }
        }
        let _ = queue.send((arrive, None));
    });
}

/// Waits until a line of `rate` bit/s (`0`: unlimited) has room for `bytes`.
fn pace(free_at: &mut Instant, bytes: usize, rate: u64) {
    if rate == 0 {
        return;
    }
    let oldest = Instant::now() - Duration::from_millis(20);
    *free_at = (*free_at).max(oldest) + Duration::from_secs_f64(bytes as f64 * 8.0 / rate as f64);
    let ahead = free_at.saturating_duration_since(Instant::now());
    if ahead >= Duration::from_millis(2) {
        std::thread::sleep(ahead);
    }
}

fn pump(mut from: TcpStream, mut to: TcpStream, limit: Option<&AtomicU64>) {
    let mut buf = [0u8; CHUNK];
    // When the line is free again; pacing against it keeps sleep jitter from adding up.
    let mut free_at = Instant::now();
    while let Ok(n @ 1..) = from.read(&mut buf) {
        let rate = limit.map_or(0, |l| l.load(Ordering::SeqCst));
        pace(&mut free_at, n, rate);
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Both);
    let _ = from.shutdown(Shutdown::Both);
}
