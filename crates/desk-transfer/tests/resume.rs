//! The sender and receiver of this crate talking to each other: folders, resume, path safety.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use desk_error::{DeskError, DeskResult};
use desk_protocol::{FileRejectReason, Message};
use desk_transfer::{plan, send_plan, Handled, Link, Receiver, SendError};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// Feeds the receiver directly and breaks the "connection" after `cut_after` chunks.
struct Loop<'a> {
    receiver: &'a mut Receiver,
    replies: VecDeque<Message>,
    saved: Option<PathBuf>,
    cut_after: usize,
    chunk_bytes: u64,
}

impl<'a> Loop<'a> {
    fn new(receiver: &'a mut Receiver) -> Self {
        Self {
            receiver,
            replies: VecDeque::new(),
            saved: None,
            cut_after: usize::MAX,
            chunk_bytes: 0,
        }
    }
}

impl Link for Loop<'_> {
    fn send(&mut self, msg: &Message) -> DeskResult<()> {
        if let Message::FileChunk { data, .. } = msg {
            if self.cut_after == 0 {
                return Err(DeskError::Protocol("cut".to_string()));
            }
            self.cut_after -= 1;
            self.chunk_bytes += data.len() as u64;
        }
        if let Message::FileBatch {
            transfer_id,
            name,
            folder,
            bytes,
            dirs,
        } = msg
        {
            let answer = self
                .receiver
                .accept_batch(transfer_id, name, *folder, *bytes, dirs);
            let transfer_id = transfer_id.clone();
            self.replies.push_back(match answer {
                Ok(()) => Message::FileAccept { transfer_id },
                Err(reason) => Message::FileReject {
                    transfer_id,
                    reason,
                },
            });
            return Ok(());
        }
        match self.receiver.handle(msg) {
            Handled::Reply { reply } | Handled::Failed { reply } => self.replies.push_back(reply),
            Handled::Saved { reply, path } => {
                self.saved = Some(path);
                self.replies.push_back(reply);
            }
            Handled::Nothing | Handled::Progress { .. } => {}
        }
        Ok(())
    }

    fn recv(&mut self, _timeout: Duration) -> DeskResult<Option<Message>> {
        Ok(self.replies.pop_front())
    }
}

const CHUNK: usize = desk_protocol::FILE_CHUNK_MAX;

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 ^ seed).collect()
}

fn write(path: &Path, data: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect()
}

#[test]
fn an_interrupted_folder_continues_where_it_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("proj");
    let first = pattern(CHUNK, 1);
    let second = pattern(3 * CHUNK + 5, 2);
    write(&source.join("a.bin"), &first);
    write(&source.join("sub/b.bin"), &second);
    std::fs::create_dir_all(source.join("empty")).unwrap();
    let inbox = tmp.path().join("inbox");
    let plan = plan(&source, None, None).unwrap();
    let cancel = AtomicBool::new(false);
    let mut receiver = Receiver::new(inbox.clone(), 10);

    let mut link = Loop::new(&mut receiver);
    link.cut_after = 3;
    let cut = send_plan(&mut link, &plan, &cancel, |_| {});
    assert!(matches!(cut, Err(SendError::Network(_))), "{cut:?}");
    receiver.suspend();
    assert!(!inbox.join("proj").exists());

    let mut link = Loop::new(&mut receiver);
    let mut last = 0;
    send_plan(&mut link, &plan, &cancel, |p| last = p.sent).unwrap();
    // The first file and two chunks of the second were already there.
    assert_eq!(link.chunk_bytes, (second.len() - 2 * CHUNK) as u64);
    assert_eq!(link.saved.as_deref(), Some(inbox.join("proj").as_path()));
    assert_eq!(last, plan.bytes);
    assert_eq!(std::fs::read(inbox.join("proj/a.bin")).unwrap(), first);
    assert_eq!(std::fs::read(inbox.join("proj/sub/b.bin")).unwrap(), second);
    assert!(inbox.join("proj/empty").is_dir());
    assert_eq!(leftovers(&inbox), Vec::<String>::new());

    // A second copy does not replace the first one.
    let mut link = Loop::new(&mut receiver);
    send_plan(
        &mut link,
        &desk_transfer::plan(&source, None, None).unwrap(),
        &cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(
        link.saved.as_deref(),
        Some(inbox.join("proj (2)").as_path())
    );
}

#[test]
fn a_changed_file_starts_again_and_cancel_deletes_the_partial() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("a.bin");
    write(&source, &pattern(3 * CHUNK, 3));
    let inbox = tmp.path().join("inbox");
    let cancel = AtomicBool::new(false);
    let mut receiver = Receiver::new(inbox.clone(), 10);

    let mut link = Loop::new(&mut receiver);
    link.cut_after = 2;
    let first = plan(&source, None, None).unwrap();
    assert!(send_plan(&mut link, &first, &cancel, |_| {}).is_err());
    receiver.suspend();

    write(&source, &pattern(3 * CHUNK, 4));
    let mut link = Loop::new(&mut receiver);
    send_plan(&mut link, &first, &cancel, |_| {}).unwrap();
    assert_eq!(link.chunk_bytes, 3 * CHUNK as u64);
    assert_eq!(
        std::fs::read(inbox.join("a.bin")).unwrap(),
        pattern(3 * CHUNK, 4)
    );

    write(&source, &pattern(3 * CHUNK, 5));
    let mut link = Loop::new(&mut receiver);
    link.cut_after = 1;
    let second = plan(&source, None, None).unwrap();
    assert!(send_plan(&mut link, &second, &cancel, |_| {}).is_err());
    receiver.abort();
    assert_eq!(
        leftovers(&inbox).len(),
        1,
        "only the first version's partial is left"
    );
}

#[test]
fn names_that_leave_the_folder_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let inbox = tmp.path().join("inbox");
    let mut receiver = Receiver::new(inbox.clone(), 1);
    let bad = [
        "..",
        "../x",
        "a/../../x",
        "/abs",
        r"C:\x",
        r"a\b",
        "a//b",
        "CON",
        "a/nul.txt",
        "a:s",
        "x.",
    ];
    for name in bad {
        let dirs = vec![name.to_string()];
        assert_eq!(
            receiver.accept_batch("t", "f", true, 0, &dirs),
            Err(FileRejectReason::Denied),
            "dir {name}"
        );
        assert_eq!(
            receiver.accept_batch("t", name, true, 0, &[]),
            Err(FileRejectReason::Denied),
            "folder {name}"
        );
        receiver.abort();
        receiver.accept_batch("t", "f", true, 1, &[]).unwrap();
        let handled = receiver.handle(&Message::FileOffer {
            transfer_id: "t".to_string(),
            name: name.to_string(),
            size: 1,
            sha256: [0; 32],
        });
        assert!(matches!(handled, Handled::Failed { .. }), "file {name}");
    }
    assert!(!tmp.path().join("x").exists());
    // The total announced by the batch is a hard limit, and so is the upload limit.
    receiver.accept_batch("t", "f", true, 1, &[]).unwrap();
    let handled = receiver.handle(&Message::FileOffer {
        transfer_id: "t".to_string(),
        name: "big".to_string(),
        size: 2,
        sha256: [0; 32],
    });
    assert!(matches!(handled, Handled::Failed { .. }));
    assert_eq!(
        receiver.accept_batch("t", "f", false, 2 * 1024 * 1024, &[]),
        Err(FileRejectReason::TooLarge)
    );
}
