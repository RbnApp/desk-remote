//! The two operations a transfer needs from a connection.

use desk_error::DeskResult;
use desk_protocol::Message;
use desk_transport::Session;
use std::time::Duration;

/// A two-way message channel: a network [`Session`], or the helper's pipe to the service.
pub trait Link {
    /// Sends one message.
    fn send(&mut self, msg: &Message) -> DeskResult<()>;
    /// Waits up to `timeout` for the next message; `None` when nothing arrived.
    fn recv(&mut self, timeout: Duration) -> DeskResult<Option<Message>>;
}

impl Link for Session {
    fn send(&mut self, msg: &Message) -> DeskResult<()> {
        Session::send(self, msg)
    }

    fn recv(&mut self, timeout: Duration) -> DeskResult<Option<Message>> {
        self.recv_timeout(timeout)
    }
}
