//! The real Windows clipboard.

use crate::{ClipboardPort, Content};
use desk_protocol::CLIPBOARD_TEXT_MAX;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};

/// Clipboard format id of UTF-16 text (`CF_UNICODETEXT`).
const CF_UNICODETEXT: u32 = 13;

/// The clipboard of this process's desktop session.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClipboard;

impl ClipboardPort for SystemClipboard {
    fn sequence(&mut self) -> u32 {
        // SAFETY: plain query without arguments.
        unsafe { GetClipboardSequenceNumber() }
    }

    fn read(&mut self) -> Option<Content> {
        let _open = Open::new(None)?;
        if is_private() {
            return Some(Content::Private);
        }
        Some(
            with_data(CF_UNICODETEXT, |data: *const u16, bytes| {
                // SAFETY: `data` is valid for `bytes` bytes while the block is locked.
                let units = unsafe { std::slice::from_raw_parts(data, bytes / 2) };
                let len = units.iter().position(|&u| u == 0).unwrap_or(units.len());
                // Every UTF-16 unit is at least one UTF-8 byte: no need to convert a huge text.
                if len > CLIPBOARD_TEXT_MAX {
                    return Content::TooLarge;
                }
                let text = String::from_utf16_lossy(&units[..len]);
                match text.len() {
                    0 => Content::Other,
                    n if n > CLIPBOARD_TEXT_MAX => Content::TooLarge,
                    _ => Content::Text(text),
                }
            })
            .unwrap_or(Content::Other),
        )
    }

    fn write(&mut self, text: &str) -> bool {
        write_text(text)
    }
}

/// Replaces the clipboard content with `text`.
pub fn write_text(text: &str) -> bool {
    let data: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // The clipboard needs an owner window to accept data. It lives only for this call: a
    // window left behind on a thread without a message loop would hang the next program
    // that copies something.
    let Some(owner) = OwnerWindow::new() else {
        return false;
    };
    let Some(_open) = Open::new(Some(owner.0)) else {
        return false;
    };
    // SAFETY: the clipboard is open on this thread; the global block is sized for exactly
    // `data`, filled while locked and handed over to the system on success.
    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(block) = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(data.as_slice())) else {
            return false;
        };
        let target = GlobalLock(block).cast::<u16>();
        if target.is_null() {
            return false;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
        let _ = GlobalUnlock(block);
        SetClipboardData(CF_UNICODETEXT, Some(HANDLE(block.0))).is_ok()
    }
}

/// Formats password managers put next to a secret. The first one excludes by being there, the
/// others carry a number where `0` excludes.
fn is_private() -> bool {
    if available(format_id(w!(
        "ExcludeClipboardContentFromMonitorProcessing"
    ))) {
        return true;
    }
    [
        w!("CanIncludeInClipboardHistory"),
        w!("CanUploadToCloudClipboard"),
    ]
    .into_iter()
    .map(format_id)
    .filter(|&format| available(format))
    .any(|format| {
        let allowed = with_data(format, |data: *const u32, bytes| {
            // SAFETY: at least four bytes are there, checked first.
            bytes >= 4 && unsafe { data.read_unaligned() } != 0
        });
        // Unreadable counts as private.
        allowed != Some(true)
    })
}

fn format_id(name: PCWSTR) -> u32 {
    // SAFETY: `name` is a static NUL-terminated string.
    unsafe { RegisterClipboardFormatW(name) }
}

fn available(format: u32) -> bool {
    // SAFETY: plain query.
    format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// Runs `read` on the locked data of `format`; the clipboard must be open.
fn with_data<T, R>(format: u32, read: impl FnOnce(*const T, usize) -> R) -> Option<R> {
    // SAFETY: the clipboard is open; the handle stays owned by the system, the block is
    // unlocked before returning.
    unsafe {
        let block = HGLOBAL(GetClipboardData(format).ok()?.0);
        let data = GlobalLock(block).cast::<T>().cast_const();
        if data.is_null() {
            return None;
        }
        let out = read(data, GlobalSize(block));
        let _ = GlobalUnlock(block);
        Some(out)
    }
}

/// The opened clipboard, closed on drop.
struct Open;

impl Open {
    fn new(owner: Option<HWND>) -> Option<Self> {
        // SAFETY: the owner, when given, is a window of this thread.
        unsafe { OpenClipboard(owner) }.ok().map(|()| Self)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: opened by `new` on this thread.
        let _ = unsafe { CloseClipboard() };
    }
}

/// A hidden message-only window that owns what [`write_text`] puts on the clipboard.
struct OwnerWindow(HWND);

impl OwnerWindow {
    fn new() -> Option<Self> {
        // SAFETY: a system window class with no parent data; destroyed on drop.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .ok()
        .map(Self)
    }
}

impl Drop for OwnerWindow {
    fn drop(&mut self) {
        // SAFETY: created by `new` on this thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}
