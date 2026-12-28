//! # Secure attention (Ctrl+Alt+Del)
//!
//! ## Responsibility
//! Raises Ctrl+Alt+Del the way Windows provides for it: `SendSAS` from a service. Windows
//! silently ignores the call unless the `SoftwareSASGeneration` policy allows services, so the
//! policy is read first and a refusal is reported instead.
//!
//! ## Scope Boundaries
//! - Never writes the policy: the PC's owner (or their domain) decides.
//!
//! ## Dependencies
//! `sas.dll`, registry (read only).

use desk_protocol::NoticeKind;
use windows::core::{s, w, BOOL};
use windows::Win32::Foundation::FreeLibrary;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};

/// `SoftwareSASGeneration` bit that lets services raise the sequence (1 = services,
/// 3 = services and accessibility applications).
const POLICY_SERVICES: u32 = 1;

fn services_allowed(policy: Option<u32>) -> bool {
    policy.is_some_and(|value| value & POLICY_SERVICES != 0)
}

fn policy() -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: static names; `value` is a DWORD and `size` says so.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
            w!("SoftwareSASGeneration"),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut value).cast()),
            Some(&mut size),
        )
    };
    status.is_ok().then_some(value)
}

fn send() -> windows::core::Result<()> {
    // SAFETY: a system DLL loaded from System32 only; `SendSAS` takes one BOOL (`AsUser`,
    // false for a service) and returns nothing.
    unsafe {
        let library = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let found = GetProcAddress(library, s!("SendSAS"));
        let result = match found {
            Some(address) => {
                let send_sas: unsafe extern "system" fn(BOOL) = std::mem::transmute(address);
                send_sas(false.into());
                Ok(())
            }
            None => Err(windows::core::Error::from_thread()),
        };
        let _ = FreeLibrary(library);
        result
    }
}

/// Raises Ctrl+Alt+Del. Must run in the service; `Some` is what to tell the viewer instead.
pub(crate) fn raise() -> Option<NoticeKind> {
    if !services_allowed(policy()) {
        tracing::warn!("Ctrl+Alt+Del refused: SoftwareSASGeneration does not allow services");
        return Some(NoticeKind::SecureAttentionBlocked);
    }
    match send() {
        Ok(()) => None,
        Err(e) => {
            tracing::warn!(error = %e, "cannot call SendSAS");
            Some(NoticeKind::SecureAttentionUnavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_policies_that_name_services_allow_it() {
        assert!(!services_allowed(None));
        assert!(!services_allowed(Some(0)));
        assert!(services_allowed(Some(1)));
        assert!(!services_allowed(Some(2)));
        assert!(services_allowed(Some(3)));
    }
}
