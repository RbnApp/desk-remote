//! The one owner of the Windows clipboard: reading, writing and deciding what may be shared.
//!
//! Both sides of a session use the same [`Watcher`]: the panel and the agent's user helper.
//! Clipboard content is never logged.
//!
//! ## Echo
//! A text written here because the peer sent it is remembered by the clipboard sequence number,
//! so it is not sent back; a text equal to what the clipboard already holds is not written at all.

#[cfg(windows)]
mod system;
#[cfg(windows)]
pub use system::{write_text, SystemClipboard};

use desk_protocol::{ClipboardMessage, CLIPBOARD_TEXT_MAX};

/// What the clipboard holds, as far as sharing is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    /// Text longer than [`CLIPBOARD_TEXT_MAX`].
    TooLarge,
    /// Marked by its owner (password managers) to stay out of history and monitoring.
    Private,
    /// Empty or not text (files, pictures).
    Other,
}

/// Access to one clipboard; a trait so the sharing rules are tested without the real one.
pub trait ClipboardPort {
    /// Changes every time the content changes.
    fn sequence(&mut self) -> u32;
    /// `None` when the clipboard is held by another program right now.
    fn read(&mut self) -> Option<Content>;
    /// Replaces the content with `text`; `false` when it could not be written.
    fn write(&mut self, text: &str) -> bool;
}

/// Follows one clipboard on behalf of one peer.
#[derive(Debug, Default)]
pub struct Watcher<P> {
    port: P,
    /// Sequence number already dealt with; `None` until the first look.
    seen: Option<u32>,
}

impl<P: ClipboardPort> Watcher<P> {
    /// A watcher whose first [`Self::poll`] offers what is on the clipboard now.
    #[must_use]
    pub fn new(port: P) -> Self {
        Self { port, seen: None }
    }

    /// Forgets the current content: only later changes are offered.
    pub fn skip_current(&mut self) {
        self.seen = Some(self.port.sequence());
    }

    /// The clipboard's sequence number now.
    pub fn sequence(&mut self) -> u32 {
        self.port.sequence()
    }

    /// Continues an earlier watch: content newer than `sequence` is offered.
    pub fn resume_from(&mut self, sequence: u32) {
        self.seen = Some(sequence);
    }

    /// The message to send if the clipboard changed: the new text, or that it is too large.
    /// Private and non-text content is never offered.
    pub fn poll(&mut self) -> Option<ClipboardMessage> {
        let sequence = self.port.sequence();
        if self.seen == Some(sequence) {
            return None;
        }
        // Busy: look again on the next poll.
        let content = self.port.read()?;
        self.seen = Some(sequence);
        match content {
            Content::Text(text) => Some(ClipboardMessage::Text(text)),
            Content::TooLarge => Some(ClipboardMessage::TooLarge),
            Content::Private | Content::Other => None,
        }
    }

    /// Puts the peer's text on the clipboard; `true` when the clipboard changed.
    pub fn apply(&mut self, text: &str) -> bool {
        if text.is_empty() || text.len() > CLIPBOARD_TEXT_MAX {
            return false;
        }
        if matches!(self.port.read(), Some(Content::Text(now)) if now == text) {
            self.seen = Some(self.port.sequence());
            return false;
        }
        let written = self.port.write(text);
        if written {
            self.seen = Some(self.port.sequence());
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An in-memory clipboard.
    #[derive(Default)]
    struct Fake {
        sequence: u32,
        content: Option<Content>,
        busy: bool,
    }

    impl Fake {
        fn copy(&mut self, content: Content) {
            self.sequence += 1;
            self.content = Some(content);
        }
    }

    impl ClipboardPort for Fake {
        fn sequence(&mut self) -> u32 {
            self.sequence
        }
        fn read(&mut self) -> Option<Content> {
            (!self.busy).then(|| self.content.clone().unwrap_or(Content::Other))
        }
        fn write(&mut self, text: &str) -> bool {
            self.copy(Content::Text(text.to_string()));
            true
        }
    }

    const TURKISH: &str = "İstanbul'da ığdır şöför\r\nikinci satır — ✓ 😀";

    fn text(value: &str) -> Option<ClipboardMessage> {
        Some(ClipboardMessage::Text(value.to_string()))
    }

    #[test]
    fn a_new_copy_is_offered_once_unchanged() {
        let mut w = Watcher::new(Fake::default());
        w.skip_current();
        assert_eq!(w.poll(), None);
        w.port.copy(Content::Text(TURKISH.to_string()));
        assert_eq!(w.poll(), text(TURKISH));
        assert_eq!(w.poll(), None);
    }

    #[test]
    fn the_first_look_offers_what_is_there_unless_skipped() {
        let mut fake = Fake::default();
        fake.copy(Content::Text("a".to_string()));
        assert_eq!(Watcher::new(fake).poll(), text("a"));
    }

    #[test]
    fn a_received_text_does_not_echo_back() {
        let mut w = Watcher::new(Fake::default());
        assert!(w.apply(TURKISH));
        assert_eq!(w.poll(), None);
        assert!(!w.apply(TURKISH), "same text again is not written");
        w.port.copy(Content::Text("mine".to_string()));
        assert_eq!(w.poll(), text("mine"));
    }

    #[test]
    fn private_and_non_text_content_is_never_offered() {
        let mut w = Watcher::new(Fake::default());
        for content in [Content::Private, Content::Other] {
            w.port.copy(content);
            assert_eq!(w.poll(), None);
        }
    }

    #[test]
    fn oversize_is_reported_and_never_applied() {
        let mut w = Watcher::new(Fake::default());
        w.port.copy(Content::TooLarge);
        assert_eq!(w.poll(), Some(ClipboardMessage::TooLarge));
        assert!(!w.apply(&"x".repeat(CLIPBOARD_TEXT_MAX + 1)));
        assert!(w.apply(&"x".repeat(CLIPBOARD_TEXT_MAX)));
    }

    #[test]
    fn a_busy_clipboard_is_read_again_later() {
        let mut w = Watcher::new(Fake::default());
        w.port.copy(Content::Text("a".to_string()));
        w.port.busy = true;
        assert_eq!(w.poll(), None);
        w.port.busy = false;
        assert_eq!(w.poll(), text("a"));
    }
}
