//! Old and new builds must keep talking: what an older decoder does with today's bytes.

#![allow(clippy::unwrap_used)]

use desk_protocol::{
    Capabilities, Capability, ClipboardMessage, FrameCodec, Message, PROTOCOL_VERSION,
};
use serde::Deserialize;

/// The first variant of the enum as a release without optional features decodes it.
#[derive(Debug, Deserialize)]
enum OldMessage {
    Hello {
        device_id: String,
        version: String,
        #[allow(dead_code)]
        peer_name: Option<String>,
    },
}

fn hello() -> Message {
    Message::Hello {
        device_id: "desk_a".to_string(),
        version: PROTOCOL_VERSION.to_string(),
        peer_name: Some("PC".to_string()),
    }
}

/// A `Hello` frame exactly as an older release writes it (no trailing bytes).
fn old_hello_frame() -> Vec<u8> {
    FrameCodec::encode_value(&hello()).unwrap()
}

#[test]
fn an_older_decoder_reads_a_new_hello() {
    let frame = FrameCodec::encode(&hello()).unwrap();
    let (old, used) = FrameCodec::decode_value::<OldMessage>(&frame)
        .unwrap()
        .unwrap();
    assert_eq!(used, frame.len());
    let OldMessage::Hello {
        device_id, version, ..
    } = old;
    assert_eq!((device_id.as_str(), version.as_str()), ("desk_a", "0.1.0"));
}

#[test]
fn a_new_side_learns_what_the_peer_understands() {
    let new = FrameCodec::encode(&hello()).unwrap();
    let caps = FrameCodec::hello_capabilities(&new, new.len());
    assert_eq!(caps, Capabilities::ours());
    assert!(caps.has(Capability::Clipboard));

    let old = old_hello_frame();
    assert_eq!(
        FrameCodec::hello_capabilities(&old, old.len()),
        Capabilities::default()
    );
}

#[test]
fn an_older_peer_is_never_sent_a_new_message() {
    let clipboard = Message::Clipboard(ClipboardMessage::Text("x".to_string()));
    assert!(!Capabilities::default().allows(&clipboard));
    assert!(Capabilities::ours().allows(&clipboard));
    assert!(Capabilities::default().allows(&Message::ViewerJoin));
}

/// Why the gate exists: a variant the decoder does not know is an error, not a skip.
#[test]
fn an_unknown_variant_fails_to_decode() {
    let frame = FrameCodec::encode(&Message::ViewerJoin).unwrap();
    let error = FrameCodec::decode_value::<OldMessage>(&frame).unwrap_err();
    assert!(error
        .to_string()
        .contains("Failed to parse message payload"));
}
