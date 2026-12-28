//! Where a session's events go. The connection belongs to Rust, so a tab can move to another
//! window: the channel is swapped and the new viewer is told what it missed.

use crate::backend::{EventSink, SessionEvent};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use tauri::ipc::{Channel, InvokeResponseBody};

/// Bytes before the Annex-B payload in a binary frame message: keyframe flag + `ts_us` (LE).
const FRAME_HEADER_LEN: usize = 9;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Replay order of the state a new viewer needs: stream setup first, the end last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Sticky {
    Config,
    Features,
    Monitors,
    Status,
    ViewOnly,
    Ended,
    CursorShape(u32),
    CursorPos,
    Closed,
}

struct Target {
    channel: Channel<InvokeResponseBody>,
    sticky: BTreeMap<Sticky, String>,
}

/// Cursor shapes kept for replay; beyond this the oldest ids are dropped.
const MAX_SHAPES: usize = 64;

impl Target {
    fn send(&self, body: InvokeResponseBody) {
        if let Err(e) = self.channel.send(body) {
            tracing::debug!(error = %e, "viewer channel closed");
        }
    }

    fn remember(&mut self, key: Sticky, json: &str) {
        let shapes = |k: &&Sticky| matches!(k, Sticky::CursorShape(_));
        if matches!(key, Sticky::CursorShape(_))
            && self.sticky.keys().filter(shapes).count() >= MAX_SHAPES
        {
            if let Some(oldest) = self.sticky.keys().find(shapes).copied() {
                self.sticky.remove(&oldest);
            }
        }
        if key == Sticky::ViewOnly && json.contains("view_only_off") {
            // Sharing control again is the normal state; there is nothing to repeat.
            self.sticky.remove(&key);
            return;
        }
        self.sticky.insert(key, json.to_string());
    }
}

/// One relay per open PC.
#[derive(Default)]
pub struct Relays {
    map: Mutex<HashMap<String, Arc<Mutex<Target>>>>,
}

impl Relays {
    /// The event sink of a new session of `pc_id`, delivering to `channel`.
    pub fn open(&self, pc_id: &str, channel: Channel<InvokeResponseBody>) -> EventSink {
        let target = Arc::new(Mutex::new(Target {
            channel,
            sticky: BTreeMap::new(),
        }));
        lock(&self.map).insert(pc_id.to_string(), Arc::clone(&target));
        Arc::new(move |event: SessionEvent| {
            let (key, body) = encode(event);
            let mut target = lock(&target);
            if let (Some(key), InvokeResponseBody::Json(json)) = (key, &body) {
                target.remember(key, json);
            }
            target.send(body);
        })
    }

    /// Sends the session of `pc_id` to `channel` from now on; `false` if it has no relay.
    pub fn repoint(&self, pc_id: &str, channel: Channel<InvokeResponseBody>) -> bool {
        let Some(target) = lock(&self.map).get(pc_id).cloned() else {
            return false;
        };
        // Held across the replay so no live event overtakes it.
        let mut target = lock(&target);
        target.channel = channel;
        for json in target.sticky.values() {
            target.send(InvokeResponseBody::Json(json.clone()));
        }
        true
    }

    pub fn forget(&self, pc_id: &str) {
        lock(&self.map).remove(pc_id);
    }
}

/// Frames travel as raw bytes (`[keyframe u8][ts_us u64 LE][Annex-B data]`); every other event
/// is a JSON text message with a `type` field. The key says which events a new viewer needs.
fn encode(event: SessionEvent) -> (Option<Sticky>, InvokeResponseBody) {
    let (key, value) = match event {
        SessionEvent::Frame {
            ts_us,
            keyframe,
            data,
        } => {
            let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + data.len());
            buf.push(u8::from(keyframe));
            buf.extend_from_slice(&ts_us.to_le_bytes());
            buf.extend_from_slice(&data);
            return (None, InvokeResponseBody::Raw(buf));
        }
        SessionEvent::Config {
            codec,
            fps,
            width,
            height,
        } => (
            Some(Sticky::Config),
            serde_json::json!({"type":"config","codec":codec,"fps":fps,"width":width,"height":height}),
        ),
        SessionEvent::Rtt { ms } => (None, serde_json::json!({"type":"rtt","ms":ms})),
        SessionEvent::Monitors { screens, active } => (
            Some(Sticky::Monitors),
            serde_json::json!({"type":"monitors","screens":screens,"active":active}),
        ),
        SessionEvent::Features { system_keys } => (
            Some(Sticky::Features),
            serde_json::json!({"type":"features","systemKeys":system_keys}),
        ),
        SessionEvent::Status { online } => (
            Some(Sticky::Status),
            serde_json::json!({"type":"status","online":online}),
        ),
        SessionEvent::Notice { kind } => {
            let value = serde_json::json!({"type":"notice","kind":kind});
            // One-off notices are not repeated to a new window.
            let key = match value["kind"].as_str() {
                Some("view_only_on" | "view_only_off") => Some(Sticky::ViewOnly),
                Some("disconnected_by_host") => Some(Sticky::Ended),
                _ => None,
            };
            (key, value)
        }
        SessionEvent::CursorShape {
            id,
            hot_x,
            hot_y,
            width,
            height,
            rgba,
        } => {
            let value = serde_json::json!({"type":"cursor_shape","id":id,"hotX":hot_x,"hotY":hot_y,
                "width":width,"height":height,"rgba":rgba});
            let shape = value["id"].as_u64().and_then(|n| u32::try_from(n).ok());
            (shape.map(Sticky::CursorShape), value)
        }
        SessionEvent::CursorPos {
            x,
            y,
            shape_id,
            visible,
        } => (
            Some(Sticky::CursorPos),
            serde_json::json!({"type":"cursor_pos","x":x,"y":y,"shape":shape_id,"visible":visible}),
        ),
        SessionEvent::Closed => (Some(Sticky::Closed), serde_json::json!({"type":"closed"})),
    };
    (key, InvokeResponseBody::Json(value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorder() -> (Channel<InvokeResponseBody>, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::<Mutex<Vec<String>>>::default();
        let log = Arc::clone(&seen);
        let channel = Channel::new(move |body| {
            if let InvokeResponseBody::Json(json) = body {
                let value: serde_json::Value = serde_json::from_str(&json)?;
                lock(&log).push(value["type"].as_str().unwrap_or_default().to_string());
            }
            Ok(())
        });
        (channel, seen)
    }

    #[test]
    fn a_new_window_gets_the_stream_setup_and_then_the_live_events() {
        let relays = Relays::default();
        let (first, old) = recorder();
        let sink = relays.open("pc", first);
        sink(SessionEvent::Status { online: true });
        sink(SessionEvent::Rtt { ms: 4 });
        sink(SessionEvent::Config {
            codec: "avc1".to_string(),
            fps: 30,
            width: Some(2),
            height: Some(2),
        });
        let (second, new) = recorder();
        assert!(relays.repoint("pc", second));
        sink(SessionEvent::Closed);
        assert_eq!(*lock(&old), ["status", "rtt", "config"]);
        assert_eq!(*lock(&new), ["config", "status", "closed"]);
    }

    #[test]
    fn a_forgotten_session_cannot_be_taken_over() {
        let relays = Relays::default();
        let _sink = relays.open("pc", recorder().0);
        relays.forget("pc");
        assert!(!relays.repoint("pc", recorder().0));
    }
}
