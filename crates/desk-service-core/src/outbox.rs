//! # Send order towards one viewer
//!
//! ## Responsibility
//! Holds what is waiting to be written to a viewer: everything that is not video (cursor,
//! notices, echoes, status, video configuration) leaves first, and video that is out of date
//! is thrown away instead of being delivered late.
//!
//! ## Scope Boundaries
//! - Ordering only; no sockets or threads.
//!
//! ## Dependencies
//! `desk-protocol`.

use desk_protocol::Message;
use std::collections::VecDeque;

/// Most video frames that may wait before they are all considered too old (2 s at 30 fps).
const MAX_WAITING_VIDEO: usize = 60;

#[derive(Default)]
pub struct Outbox {
    control: VecDeque<Message>,
    video: VecDeque<Message>,
    /// Frames were dropped: P frames are useless until the next keyframe.
    await_keyframe: bool,
}

impl Outbox {
    /// Queues one message. Returns `true` when a keyframe has to be requested.
    pub fn push(&mut self, msg: Message) -> bool {
        match msg {
            Message::VideoFrame { keyframe, .. } => {
                if keyframe {
                    self.video.clear();
                    self.await_keyframe = false;
                } else if self.await_keyframe {
                    return false;
                } else if self.video.len() >= MAX_WAITING_VIDEO {
                    self.video.clear();
                    self.await_keyframe = true;
                    return true;
                }
                self.video.push_back(msg);
            }
            Message::VideoConfig { .. } => {
                // Frames of the previous configuration cannot be decoded after it.
                self.video.clear();
                self.control.push_back(msg);
            }
            other => self.control.push_back(other),
        }
        false
    }

    pub fn pop(&mut self) -> Option<Message> {
        self.control.pop_front().or_else(|| self.video.pop_front())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ts_us: u64, keyframe: bool) -> Message {
        Message::VideoFrame {
            ts_us,
            keyframe,
            data: vec![0],
        }
    }

    fn drain(outbox: &mut Outbox) -> Vec<Message> {
        std::iter::from_fn(|| outbox.pop()).collect()
    }

    #[test]
    fn everything_else_overtakes_waiting_video() {
        let mut outbox = Outbox::default();
        outbox.push(frame(1, true));
        outbox.push(Message::Pong { ts: 7 });
        assert_eq!(
            drain(&mut outbox),
            [Message::Pong { ts: 7 }, frame(1, true)]
        );
    }

    #[test]
    fn a_newer_keyframe_replaces_older_video() {
        let mut outbox = Outbox::default();
        outbox.push(frame(1, false));
        outbox.push(frame(2, false));
        outbox.push(frame(3, true));
        outbox.push(frame(4, false));
        assert_eq!(drain(&mut outbox), [frame(3, true), frame(4, false)]);
    }

    #[test]
    fn a_long_backlog_is_dropped_until_the_next_keyframe() {
        let mut outbox = Outbox::default();
        let asked: usize = (0..100)
            .map(|i| usize::from(outbox.push(frame(i, false))))
            .sum();
        assert_eq!(asked, 1);
        assert_eq!(outbox.pop(), None);
        outbox.push(frame(100, true));
        assert_eq!(drain(&mut outbox), [frame(100, true)]);
    }
}
