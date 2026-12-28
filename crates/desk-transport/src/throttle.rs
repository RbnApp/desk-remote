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
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bytes moved per pacing step (small, so the rate is smooth).
const CHUNK: usize = 1500;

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

    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn set_rate(&self, bits_per_sec: u64) {
        self.bits_per_sec.store(bits_per_sec, Ordering::SeqCst);
    }
}

fn pump(mut from: TcpStream, mut to: TcpStream, limit: Option<&AtomicU64>) {
    let mut buf = [0u8; CHUNK];
    // When the line is free again; pacing against it keeps sleep jitter from adding up.
    let mut free_at = Instant::now();
    while let Ok(n @ 1..) = from.read(&mut buf) {
        let rate = limit.map_or(0, |l| l.load(Ordering::SeqCst));
        if rate > 0 {
            let oldest = Instant::now() - Duration::from_millis(20);
            free_at = free_at.max(oldest) + Duration::from_secs_f64(n as f64 * 8.0 / rate as f64);
            let ahead = free_at.saturating_duration_since(Instant::now());
            if ahead >= Duration::from_millis(2) {
                std::thread::sleep(ahead);
            }
        }
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Both);
    let _ = from.shutdown(Shutdown::Both);
}
