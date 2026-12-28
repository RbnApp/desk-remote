//! Receiving side: validates an offer and writes the file safely.

use crate::{
    claim_unique_path, free_space, is_safe_file_name, is_safe_relative_path, move_to_unique_dir,
    MAX_TREE_ENTRIES, PARTIAL_SUFFIX,
};
use desk_protocol::{FileRejectReason, Message};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// One megabyte, the unit of the upload limit.
pub const MB: u64 = 1024 * 1024;

/// Extra free space required on top of the file size, so a transfer never fills the disk.
const DISK_MARGIN: u64 = 16 * MB;

/// Start of the names of unfinished resumable transfers, and how long they are kept.
const RESUME_PREFIX: &str = ".resume-";
const RESUME_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// What a received message changed.
#[derive(Debug, PartialEq)]
pub enum Handled {
    /// Nothing to report (not for this transfer, or the peer cancelled it).
    Nothing,
    /// `written` bytes are on disk so far.
    Progress { written: u64 },
    /// The transfer failed; the partial file is gone. Send `reply` to the peer.
    Failed { reply: Message },
    /// The file or folder passed the checks and now lives at `path`; the transfer is over.
    /// Send `reply` to the peer.
    Saved { reply: Message, path: PathBuf },
    /// Inside a folder transfer: send `reply` to the peer; the transfer goes on.
    Reply { reply: Message },
}

/// A running [`Message::FileBatch`].
struct Batch {
    id: String,
    /// The folder's name and the hidden directory its files collect in.
    folder: Option<(String, PathBuf)>,
    /// Bytes the batch may still bring.
    left: u64,
}

struct Active {
    id: String,
    name: String,
    partial: PathBuf,
    file: File,
    size: u64,
    written: u64,
    hasher: Sha256,
    expected: [u8; 32],
    /// The partial file stays on disk when the connection is lost.
    resumable: bool,
}

/// Receives at most one file at a time into one folder. Nothing touches the disk before
/// [`Receiver::accept`]; an unfinished transfer is deleted on abort or drop.
pub struct Receiver {
    dir: PathBuf,
    max_bytes: u64,
    active: Option<Active>,
    batch: Option<Batch>,
}

impl Receiver {
    /// `max_upload_mb` is the (already clamped) upload limit in MB.
    #[must_use]
    pub fn new(dir: PathBuf, max_upload_mb: u32) -> Self {
        Self {
            dir,
            max_bytes: u64::from(max_upload_mb) * MB,
            active: None,
            batch: None,
        }
    }

    /// True while a transfer is in progress.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.active.is_some() || self.batch.is_some()
    }

    /// The id of the running transfer.
    #[must_use]
    pub fn current_id(&self) -> Option<&str> {
        let batch = self.batch.as_ref().map(|b| b.id.as_str());
        batch.or(self.active.as_ref().map(|a| a.id.as_str()))
    }

    /// Decides whether an offer may be shown to the user at all. Writes nothing.
    pub fn check_offer(&self, name: &str, size: u64) -> Result<(), FileRejectReason> {
        if !is_safe_file_name(name) {
            return Err(FileRejectReason::Denied);
        }
        self.check_room(size)
    }

    /// Like [`Receiver::check_offer`], for a [`Message::FileBatch`]; `bytes` is the total.
    pub fn check_batch(
        &self,
        name: &str,
        folder: bool,
        bytes: u64,
        dirs: &[String],
    ) -> Result<(), FileRejectReason> {
        let names_ok = is_safe_file_name(name)
            && (folder || dirs.is_empty())
            && dirs.len() <= MAX_TREE_ENTRIES
            && dirs.iter().all(|d| is_safe_relative_path(d));
        if !names_ok {
            return Err(FileRejectReason::Denied);
        }
        self.check_room(bytes)
    }

    fn check_room(&self, size: u64) -> Result<(), FileRejectReason> {
        if size > self.max_bytes {
            return Err(FileRejectReason::TooLarge);
        }
        if self.is_busy() {
            return Err(FileRejectReason::Busy);
        }
        let mut existing = self.dir.as_path();
        while !existing.exists() {
            match existing.parent() {
                Some(parent) => existing = parent,
                None => break,
            }
        }
        match free_space(existing) {
            Some(free) if free < size.saturating_add(DISK_MARGIN) => {
                Err(FileRejectReason::DiskFull)
            }
            _ => Ok(()),
        }
    }

    /// Accepts the `FileBatch` or `FileOffer` that opens a transfer where nobody is asked
    /// first, and returns the answer for the peer. `None` for every other message, including
    /// the `FileOffer`s inside a running batch (see [`Receiver::handle`]).
    pub fn open(&mut self, msg: &Message) -> Option<Message> {
        let id = msg.transfer_id()?;
        let accepted = match msg {
            Message::FileBatch {
                name,
                folder,
                bytes,
                dirs,
                ..
            } => self.accept_batch(id, name, *folder, *bytes, dirs),
            Message::FileOffer {
                name, size, sha256, ..
            } if !self.is_current(id) => self.accept(id, name, *size, *sha256),
            _ => return None,
        };
        let transfer_id = id.to_string();
        Some(match accepted {
            Ok(()) => Message::FileAccept { transfer_id },
            Err(reason) => Message::FileReject {
                transfer_id,
                reason,
            },
        })
    }

    /// The user accepted: re-checks the offer and creates the `.partial` file.
    pub fn accept(
        &mut self,
        transfer_id: &str,
        name: &str,
        size: u64,
        sha256: [u8; 32],
    ) -> Result<(), FileRejectReason> {
        self.check_offer(name, size)?;
        std::fs::create_dir_all(&self.dir).map_err(|_| FileRejectReason::DiskFull)?;
        let partial = self.dir.join(format!(
            ".{}-{}{PARTIAL_SUFFIX}",
            std::process::id(),
            sanitize_id(transfer_id)
        ));
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&partial)
            .map_err(|_| FileRejectReason::DiskFull)?;
        self.active = Some(Active {
            id: transfer_id.to_string(),
            name: name.to_string(),
            partial,
            file,
            size,
            written: 0,
            hasher: Sha256::new(),
            expected: sha256,
            resumable: false,
        });
        Ok(())
    }

    /// The user accepted a batch: re-checks it and creates the folder's collecting directory.
    pub fn accept_batch(
        &mut self,
        transfer_id: &str,
        name: &str,
        folder: bool,
        bytes: u64,
        dirs: &[String],
    ) -> Result<(), FileRejectReason> {
        self.check_batch(name, folder, bytes, dirs)?;
        let disk = |_| FileRejectReason::DiskFull;
        std::fs::create_dir_all(&self.dir).map_err(disk)?;
        remove_stale(&self.dir);
        let folder = if folder {
            let id = sanitize_id(transfer_id);
            let staging = self.dir.join(format!("{RESUME_PREFIX}{id}"));
            for rel in std::iter::once("").chain(dirs.iter().map(String::as_str)) {
                std::fs::create_dir_all(staging.join(rel)).map_err(disk)?;
            }
            Some((name.to_string(), staging))
        } else {
            None
        };
        self.batch = Some(Batch {
            id: transfer_id.to_string(),
            folder,
            left: bytes,
        });
        Ok(())
    }

    /// One file of the running batch: opens (or reopens) its partial file, which is named after
    /// the content, and tells the sender how much of it is already there.
    fn on_offer(&mut self, name: &str, size: u64, sha256: [u8; 32]) -> Handled {
        let Some(batch) = self.batch.as_mut() else {
            return Handled::Nothing;
        };
        let id = batch.id.clone();
        let name_ok = if batch.folder.is_some() {
            is_safe_relative_path(name)
        } else {
            is_safe_file_name(name)
        };
        if self.active.is_some() || !name_ok {
            return self.fail("bad_name");
        }
        let Some(left) = batch.left.checked_sub(size) else {
            return self.fail("too_much_data");
        };
        batch.left = left;
        let hex: String = sha256.iter().map(|b| format!("{b:02x}")).collect();
        let partial = self
            .dir
            .join(format!("{RESUME_PREFIX}{hex}-{size}{PARTIAL_SUFFIX}"));
        // A file finished in an earlier attempt goes back to being a complete partial one.
        if let Some((_, staging)) = &batch.folder {
            let done = staging.join(name);
            if done.metadata().is_ok_and(|m| m.len() == size) {
                let _ = std::fs::rename(done, &partial);
            }
        }
        let Ok((file, written, hasher)) = reopen(&partial, size) else {
            return self.fail("disk_full");
        };
        self.active = Some(Active {
            id: id.clone(),
            name: name.to_string(),
            partial,
            file,
            size,
            written,
            hasher,
            expected: sha256,
            resumable: true,
        });
        Handled::Reply {
            reply: Message::FileResume {
                transfer_id: id,
                offset: written,
            },
        }
    }

    /// The closing `FileDone` of a folder: gives the collected directory its real name.
    fn finish_folder(&mut self) -> Handled {
        let Some(Batch {
            id,
            folder: Some((name, staging)),
            ..
        }) = self.batch.take()
        else {
            return Handled::Nothing;
        };
        match move_to_unique_dir(&staging, &self.dir, &name) {
            Ok(path) => Handled::Saved {
                reply: success(&id),
                path,
            },
            Err(_) => Handled::Failed {
                reply: failure(&id, "disk_full"),
            },
        }
    }

    /// Feeds `FileChunk`, `FileDone` and `FileCancel` messages, and the `FileOffer`s of a
    /// running batch; everything else is ignored.
    pub fn handle(&mut self, msg: &Message) -> Handled {
        match msg {
            Message::FileChunk {
                transfer_id,
                offset,
                data,
            } if self.is_current(transfer_id) => self.on_chunk(*offset, data),
            Message::FileOffer {
                transfer_id,
                name,
                size,
                sha256,
            } if self.is_current(transfer_id) => self.on_offer(name, *size, *sha256),
            Message::FileDone { transfer_id } if self.is_current(transfer_id) => {
                if self.active.is_some() {
                    self.on_done()
                } else {
                    self.finish_folder()
                }
            }
            Message::FileCancel { transfer_id } if self.is_current(transfer_id) => {
                self.abort();
                Handled::Nothing
            }
            _ => Handled::Nothing,
        }
    }

    /// Cancels the running transfer and deletes everything unfinished of it.
    pub fn abort(&mut self) {
        if let Some(active) = self.active.take() {
            drop(active.file);
            remove_quietly(&active.partial);
        }
        if let Some((_, staging)) = self.batch.take().and_then(|b| b.folder) {
            // Our own directory; `remove_dir_all` does not follow links.
            if let Err(err) = std::fs::remove_dir_all(&staging) {
                tracing::warn!(%err, "could not remove an unfinished folder");
            }
        }
    }

    /// The connection was lost: what a resumable transfer already wrote stays for the next
    /// attempt, anything else is deleted.
    pub fn suspend(&mut self) {
        if self.batch.is_none() && self.active.as_ref().is_some_and(|a| !a.resumable) {
            self.abort();
        }
        self.active = None;
        self.batch = None;
    }

    fn is_current(&self, id: &str) -> bool {
        self.current_id() == Some(id)
    }

    fn fail(&mut self, code: &str) -> Handled {
        let id = self.current_id().unwrap_or_default().to_string();
        self.abort();
        Handled::Failed {
            reply: failure(&id, code),
        }
    }

    fn on_chunk(&mut self, offset: u64, data: &[u8]) -> Handled {
        let Some(active) = self.active.as_mut() else {
            return Handled::Nothing;
        };
        let len = data.len() as u64;
        if offset != active.written {
            return self.fail("bad_offset");
        }
        // More bytes than offered: cut the transfer and delete what was written.
        if active.written.saturating_add(len) > active.size {
            return self.fail("too_much_data");
        }
        if active.file.write_all(data).is_err() {
            return self.fail("disk_full");
        }
        active.hasher.update(data);
        active.written += len;
        Handled::Progress {
            written: active.written,
        }
    }

    fn on_done(&mut self) -> Handled {
        let Some(active) = self.active.take() else {
            return Handled::Nothing;
        };
        let Active {
            id,
            name,
            partial,
            mut file,
            size,
            written,
            hasher,
            expected,
            resumable: _,
        } = active;
        let flushed = file.flush().and_then(|()| file.sync_all()).is_ok();
        drop(file);
        let code = if written != size {
            Some("incomplete")
        } else if hasher.finalize().as_slice() != expected.as_slice() {
            Some("hash_mismatch")
        } else if !flushed {
            Some("disk_full")
        } else {
            None
        };
        if let Some(code) = code {
            remove_quietly(&partial);
            self.abort();
            return Handled::Failed {
                reply: failure(&id, code),
            };
        }
        if let Some((_, staging)) = self.batch.as_ref().and_then(|b| b.folder.as_ref()) {
            if std::fs::rename(&partial, staging.join(&name)).is_err() {
                remove_quietly(&partial);
                self.abort();
                return Handled::Failed {
                    reply: failure(&id, "disk_full"),
                };
            }
            return Handled::Reply {
                reply: success(&id),
            };
        }
        self.batch = None;
        // The name is claimed atomically, so a concurrent transfer cannot take it and the
        // rename below only ever replaces our own empty placeholder (DAPP-105 L1).
        let Ok(target) = claim_unique_path(&self.dir, &name) else {
            remove_quietly(&partial);
            return Handled::Failed {
                reply: failure(&id, "disk_full"),
            };
        };
        if std::fs::rename(&partial, &target).is_err() {
            remove_quietly(&target);
            remove_quietly(&partial);
            return Handled::Failed {
                reply: failure(&id, "disk_full"),
            };
        }
        Handled::Saved {
            reply: success(&id),
            path: target,
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.suspend();
    }
}

/// Opens the partial file for appending, keeping what is there, and hashes it. No other
/// process may open it meanwhile.
fn reopen(partial: &Path, size: u64) -> std::io::Result<(File, u64, Sha256)> {
    let mut file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(partial)?;
    if file.metadata()?.len() > size {
        file.set_len(0)?;
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok((file, written, hasher));
        }
        hasher.update(&buf[..n]);
        written += n as u64;
    }
}

/// Deletes unfinished transfers nobody came back for.
fn remove_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let ours = entry
            .file_name()
            .to_string_lossy()
            .starts_with(RESUME_PREFIX);
        let old = ours
            && entry.metadata().is_ok_and(|m| {
                !m.file_type().is_symlink()
                    && m.modified().is_ok_and(|t| {
                        SystemTime::now()
                            .duration_since(t)
                            .is_ok_and(|age| age > RESUME_KEPT)
                    })
            });
        if old {
            let path = entry.path();
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                remove_quietly(&path);
            }
        }
    }
}

fn success(id: &str) -> Message {
    Message::FileResult {
        transfer_id: id.to_string(),
        ok: true,
        error: None,
    }
}

fn failure(id: &str, code: &str) -> Message {
    Message::FileResult {
        transfer_id: id.to_string(),
        ok: false,
        error: Some(code.to_string()),
    }
}

/// Transfer ids come from the peer; only keep characters that are safe in a file name.
fn sanitize_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(48)
        .collect()
}

fn remove_quietly(path: &Path) {
    if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(error = %e, "cannot delete partial transfer file");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn digest(data: &[u8]) -> [u8; 32] {
        Sha256::digest(data).into()
    }

    fn chunk(id: &str, offset: u64, data: &[u8]) -> Message {
        Message::FileChunk {
            transfer_id: id.to_string(),
            offset,
            data: data.to_vec(),
        }
    }

    fn done(id: &str) -> Message {
        Message::FileDone {
            transfer_id: id.to_string(),
        }
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn error_of(handled: Handled) -> String {
        match handled {
            Handled::Failed {
                reply:
                    Message::FileResult {
                        ok: false,
                        error: Some(e),
                        ..
                    },
            } => e,
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_full_transfer_is_verified_and_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let mut rx = Receiver::new(dir.path().join("in"), 1);
        let data = b"hello world";
        assert_eq!(rx.check_offer("a.txt", data.len() as u64), Ok(()));
        // Nothing exists before the user accepted.
        assert!(!dir.path().join("in").exists());
        assert_eq!(
            rx.accept("t", "a.txt", data.len() as u64, digest(data)),
            Ok(())
        );
        assert!(rx.is_busy());
        assert_eq!(
            rx.handle(&chunk("t", 0, &data[..5])),
            Handled::Progress { written: 5 }
        );
        assert_eq!(
            rx.handle(&chunk("t", 5, &data[5..])),
            Handled::Progress { written: 11 }
        );
        let Handled::Saved { reply, path } = rx.handle(&done("t")) else {
            panic!("expected Saved");
        };
        assert!(matches!(reply, Message::FileResult { ok: true, .. }));
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(listing(&dir.path().join("in")), vec!["a.txt"]);
        assert!(!rx.is_busy());
    }

    #[test]
    fn a_name_clash_gets_a_numbered_copy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"old").unwrap();
        let mut rx = Receiver::new(dir.path().to_path_buf(), 1);
        assert_eq!(rx.accept("t", "a.txt", 1, digest(b"x")), Ok(()));
        rx.handle(&chunk("t", 0, b"x"));
        assert!(matches!(rx.handle(&done("t")), Handled::Saved { .. }));
        assert_eq!(listing(dir.path()), vec!["a (1).txt", "a.txt"]);
        assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap(), b"old");
    }

    #[test]
    fn bad_offers_are_refused_without_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("in");
        let mut rx = Receiver::new(target.clone(), 100);
        assert_eq!(
            rx.accept("t", "big.bin", 100 * MB + 1, [0; 32]),
            Err(FileRejectReason::TooLarge)
        );
        assert_eq!(rx.check_offer("big.bin", 100 * MB), Ok(()));
        for bad in [r"..\..\x.txt", "a:b", "CON", "../x"] {
            assert_eq!(
                rx.accept("t", bad, 1, [0; 32]),
                Err(FileRejectReason::Denied),
                "{bad}"
            );
        }
        assert!(!target.exists());
        assert!(!rx.is_busy());
    }

    #[test]
    fn a_second_offer_while_busy_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut rx = Receiver::new(dir.path().to_path_buf(), 1);
        assert_eq!(rx.accept("t1", "a", 1, [0; 32]), Ok(()));
        assert_eq!(rx.check_offer("b", 1), Err(FileRejectReason::Busy));
    }

    #[test]
    fn extra_bytes_cut_the_transfer_and_delete_the_partial() {
        let dir = tempfile::tempdir().unwrap();
        let mut rx = Receiver::new(dir.path().to_path_buf(), 1);
        assert_eq!(rx.accept("t", "a.bin", 4, digest(b"abcd")), Ok(()));
        assert_eq!(
            rx.handle(&chunk("t", 0, b"abc")),
            Handled::Progress { written: 3 }
        );
        assert_eq!(error_of(rx.handle(&chunk("t", 3, b"def"))), "too_much_data");
        assert!(listing(dir.path()).is_empty(), "{:?}", listing(dir.path()));
    }

    #[test]
    fn a_wrong_digest_deletes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut rx = Receiver::new(dir.path().to_path_buf(), 1);
        assert_eq!(rx.accept("t", "a.bin", 3, digest(b"zzz")), Ok(()));
        rx.handle(&chunk("t", 0, b"abc"));
        assert_eq!(error_of(rx.handle(&done("t"))), "hash_mismatch");
        assert!(listing(dir.path()).is_empty());
    }

    #[test]
    fn cancel_drop_and_gaps_leave_no_partial() {
        let dir = tempfile::tempdir().unwrap();
        let mut rx = Receiver::new(dir.path().to_path_buf(), 1);
        assert_eq!(rx.accept("t", "a.bin", 10, [0; 32]), Ok(()));
        rx.handle(&chunk("t", 0, b"abc"));
        assert_eq!(listing(dir.path()).len(), 1, "partial exists mid transfer");
        rx.handle(&Message::FileCancel {
            transfer_id: "t".to_string(),
        });
        assert!(listing(dir.path()).is_empty());
        // A chunk that skips ahead is refused.
        assert_eq!(rx.accept("u", "a.bin", 10, [0; 32]), Ok(()));
        assert_eq!(error_of(rx.handle(&chunk("u", 5, b"x"))), "bad_offset");
        assert!(listing(dir.path()).is_empty());
        // Dropping a running receiver (connection lost) cleans up too.
        assert_eq!(rx.accept("v", "a.bin", 10, [0; 32]), Ok(()));
        drop(rx);
        assert!(listing(dir.path()).is_empty());
    }

    #[test]
    fn messages_of_another_transfer_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut rx = Receiver::new(dir.path().to_path_buf(), 1);
        assert_eq!(rx.accept("t", "a.bin", 3, digest(b"abc")), Ok(()));
        assert_eq!(rx.handle(&chunk("other", 0, b"abc")), Handled::Nothing);
        assert_eq!(rx.handle(&done("other")), Handled::Nothing);
        assert!(rx.is_busy());
    }
}
