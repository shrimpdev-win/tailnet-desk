//! Asks the operating system to confirm that the signed-in user is at this PC.
//!
//! Callers only see [`Prompt`] and its two methods, so another platform needs
//! nothing but its own `platform::ask` (LocalAuthentication, polkit,
//! BiometricPrompt...). A platform without one refuses.
//!
//! This stops a passer-by at an unlocked PC. It is not a boundary against an
//! administrator, who can remove the app or its stored settings anyway.
use crate::state::R;
use std::sync::Mutex;
use tailnet_desk_protocol::DesktopKind;
use tailnet_desk_service::query_active_input_desktop;
use tauri::WebviewWindow;

const CANCELLED: &str = "[td:owner.cancelled] Identity check cancelled";
const FAILED: &str = "[td:owner.failed] Identity could not be confirmed";
const LOCKED: &str = "[td:owner.locked] Windows account is locked out";
const UNAVAILABLE: &str = "[td:owner.unavailable] Cannot open the identity check";
const MAX_MESSAGE_CHARS: usize = 400;
static OPEN: Mutex<()> = Mutex::new(());

/// A check that is ready to be shown over the main window.
pub(crate) struct Prompt {
    owner: usize,
    message: String,
}

impl Prompt {
    /// `message` is shown in the system dialog, already in the user's language.
    pub(crate) fn new(window: &WebviewWindow, message: &str) -> R<Self> {
        if window.label() != "main"
            || query_active_input_desktop().ok() != Some(DesktopKind::Default)
        {
            return Err(UNAVAILABLE.into());
        }
        let owner = window.hwnd().map_err(|_| UNAVAILABLE)?.0 as usize;
        if owner == 0 || !crate::focus::hwnd_is_foreground(owner) {
            return Err(UNAVAILABLE.into());
        }
        Ok(Self {
            owner,
            message: clean(message),
        })
    }

    /// Blocks until the user answers. Anything but a confirmed identity is an error.
    pub(crate) fn confirm(self) -> R<()> {
        let _open = OPEN.try_lock().map_err(|_| UNAVAILABLE)?;
        // The dialog gets a fresh thread, so its COM apartment never clashes with
        // a pooled one.
        std::thread::Builder::new()
            .name("td-owner-check".into())
            .spawn(move || platform::ask(self.owner, &self.message))
            .map_err(|_| UNAVAILABLE)?
            .join()
            .unwrap_or_else(|_| Err(UNAVAILABLE.into()))
    }
}

fn clean(message: &str) -> String {
    message
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_MESSAGE_CHARS)
        .collect()
}

#[cfg(not(windows))]
mod platform {
    pub(super) fn ask(_owner: usize, _message: &str) -> crate::state::R<()> {
        Err(super::UNAVAILABLE.into())
    }
}

#[cfg(windows)]
mod platform {
    use super::{CANCELLED, FAILED, LOCKED, UNAVAILABLE};
    use crate::state::R;
    use std::{
        ffi::c_void,
        mem::size_of,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };
    use windows::{
        core::{w, HSTRING, PCWSTR, PSTR, PWSTR},
        Win32::{
            Foundation::{
                ERROR_CANCELLED, ERROR_LOGON_FAILURE, ERROR_SUCCESS, HANDLE, HWND, LUID, NTSTATUS,
            },
            Graphics::Gdi::HBITMAP,
            Security::{
                AllocateLocallyUniqueId,
                Authentication::Identity::{
                    LsaConnectUntrusted, LsaDeregisterLogonProcess, LsaFreeReturnBuffer,
                    LsaLogonUser, LsaNtStatusToWinError, LSA_STRING, SECURITY_LOGON_TYPE,
                },
                Credentials::{
                    CredUIPromptForWindowsCredentialsW, CredUnPackAuthenticationBufferW,
                    CREDUIWIN_ENUMERATE_CURRENT_USER, CREDUI_INFOW, CRED_PACK_FLAGS,
                },
                EqualSid, GetTokenInformation, LookupAccountNameW, TokenUser, PSID, QUOTA_LIMITS,
                SID_NAME_USE, TOKEN_QUERY, TOKEN_SOURCE, TOKEN_USER,
            },
            System::{
                Com::{
                    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
                    COINIT_DISABLE_OLE1DDE,
                },
                Threading::{GetCurrentProcess, OpenProcessToken},
            },
        },
    };
    use zeroize::{Zeroize, Zeroizing};

    /// Below the default Windows account lockout threshold.
    const MAX_ATTEMPTS: usize = 3;
    const STATUS_ACCOUNT_RESTRICTION: NTSTATUS = NTSTATUS(0xC000_006E_u32 as i32);
    const STATUS_ACCOUNT_LOCKED_OUT: NTSTATUS = NTSTATUS(0xC000_0234_u32 as i32);

    #[derive(Debug, PartialEq, Eq)]
    enum Verdict {
        Confirmed,
        /// The Win32 error that the next prompt explains to the user.
        Rejected(u32),
        /// Not even the right password works until Windows lifts the lockout.
        Locked,
    }

    /// Windows may refuse to log on an account that has no password even though
    /// the empty answer is right. Its owner has nothing else to prove, and
    /// refusing would lock them out of the recovery for good.
    fn judge(status: NTSTATUS, same_user: bool, own_blank_password: bool, error: u32) -> Verdict {
        if (status.is_ok() && same_user)
            || (status == STATUS_ACCOUNT_RESTRICTION && own_blank_password)
        {
            Verdict::Confirmed
        } else if status == STATUS_ACCOUNT_LOCKED_OUT {
            Verdict::Locked
        } else if status.is_ok() || error == ERROR_SUCCESS.0 {
            Verdict::Rejected(ERROR_LOGON_FAILURE.0)
        } else {
            Verdict::Rejected(error)
        }
    }

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: Created only after successful initialization on this thread.
            unsafe { CoUninitialize() }
        }
    }

    /// The packed credentials returned by the prompt, wiped before they are freed.
    struct Answer {
        package: u32,
        data: *mut c_void,
        len: u32,
    }
    impl Drop for Answer {
        fn drop(&mut self) {
            if self.data.is_null() {
                return;
            }
            // SAFETY: CredUI allocated `len` bytes with the COM allocator and
            // handed over ownership.
            unsafe {
                std::slice::from_raw_parts_mut(self.data.cast::<u8>(), self.len as usize).zeroize();
                CoTaskMemFree(Some(self.data));
            }
        }
    }

    struct Lsa(HANDLE);
    impl Drop for Lsa {
        fn drop(&mut self) {
            // SAFETY: The handle came from LsaConnectUntrusted and is closed once.
            unsafe {
                let _ = LsaDeregisterLogonProcess(self.0);
            }
        }
    }

    /// A TOKEN_USER and the SID it points to, in one aligned buffer.
    struct User(Box<[u64; 16]>);
    impl User {
        fn of(token: HANDLE) -> R<Self> {
            let mut buffer = Box::new([0u64; 16]);
            let mut needed = 0;
            // SAFETY: The buffer is aligned for TOKEN_USER and its size is passed.
            unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    Some(buffer.as_mut_ptr().cast()),
                    size_of::<[u64; 16]>() as u32,
                    &mut needed,
                )
            }
            .map_err(|_| UNAVAILABLE)?;
            Ok(Self(buffer))
        }

        fn current() -> R<Self> {
            let mut raw = HANDLE::default();
            // SAFETY: Opens our own token, which OwnedHandle then closes.
            let token = unsafe {
                OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw)
                    .map_err(|_| UNAVAILABLE)?;
                OwnedHandle::from_raw_handle(raw.0)
            };
            Self::of(HANDLE(token.as_raw_handle()))
        }

        fn is(&self, other: PSID) -> bool {
            // SAFETY: `of` filled the buffer, and callers pass a valid SID.
            unsafe { EqualSid((*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid, other).is_ok() }
        }

        fn is_same(&self, other: &User) -> bool {
            // SAFETY: `of` filled the other buffer as well.
            self.is(unsafe { (*other.0.as_ptr().cast::<TOKEN_USER>()).User.Sid })
        }

        fn is_named(&self, account: PCWSTR) -> bool {
            let mut sid = [0u64; 16];
            let mut sid_len = size_of::<[u64; 16]>() as u32;
            let mut domain = [0u16; 256];
            let mut domain_len = domain.len() as u32;
            let mut kind = SID_NAME_USE::default();
            let sid = PSID(sid.as_mut_ptr().cast());
            // SAFETY: `account` is NUL-terminated, and both buffers pass their size.
            unsafe {
                LookupAccountNameW(
                    None,
                    account,
                    sid,
                    &mut sid_len,
                    PWSTR(domain.as_mut_ptr()),
                    &mut domain_len,
                    &mut kind,
                )
            }
            .is_ok()
                && self.is(sid)
        }
    }

    pub(super) fn ask(owner: usize, message: &str) -> R<()> {
        // SAFETY: Balanced by Apartment on this dedicated thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
            .ok()
            .map_err(|_| UNAVAILABLE)?;
        let _apartment = Apartment;
        let user = User::current()?;
        let message = HSTRING::from(message);
        let mut last_error = ERROR_SUCCESS.0;
        for _ in 0..MAX_ATTEMPTS {
            let answer = prompt(owner, &message, last_error)?;
            match verify(&answer, &user)? {
                Verdict::Confirmed => return Ok(()),
                Verdict::Rejected(error) => last_error = error,
                Verdict::Locked => return Err(LOCKED.into()),
            }
        }
        Err(FAILED.into())
    }

    /// The Windows Security dialog: password, or Windows Hello where it is set up.
    fn prompt(owner: usize, message: &HSTRING, last_error: u32) -> R<Answer> {
        let info = CREDUI_INFOW {
            cbSize: size_of::<CREDUI_INFOW>() as u32,
            hwndParent: HWND(owner as *mut _),
            pszMessageText: PCWSTR(message.as_ptr()),
            pszCaptionText: w!("TailnetDesk"),
            hbmBanner: HBITMAP::default(),
        };
        let mut answer = Answer {
            package: 0,
            data: std::ptr::null_mut(),
            len: 0,
        };
        // SAFETY: Every input outlives the modal call; `answer` owns its output.
        let code = unsafe {
            CredUIPromptForWindowsCredentialsW(
                Some(&info),
                last_error,
                &mut answer.package,
                None,
                0,
                &mut answer.data,
                &mut answer.len,
                None,
                CREDUIWIN_ENUMERATE_CURRENT_USER,
            )
        };
        if code == ERROR_CANCELLED.0 {
            Err(CANCELLED.into())
        } else if code != ERROR_SUCCESS.0 || answer.data.is_null() {
            Err(UNAVAILABLE.into())
        } else {
            Ok(answer)
        }
    }

    /// Logs on with the answer once and drops the resulting token right away.
    fn verify(answer: &Answer, user: &User) -> R<Verdict> {
        let mut raw = HANDLE::default();
        // SAFETY: On success the handle is owned by Lsa.
        let lsa = unsafe {
            LsaConnectUntrusted(&mut raw)
                .ok()
                .map_err(|_| UNAVAILABLE)?;
            Lsa(raw)
        };
        let mut origin = *b"TailnetDesk";
        let origin = LSA_STRING {
            Length: origin.len() as u16,
            MaximumLength: origin.len() as u16,
            Buffer: PSTR(origin.as_mut_ptr()),
        };
        let mut source = TOKEN_SOURCE {
            SourceName: b"TailnetD".map(|b| b as _),
            ..Default::default()
        };
        let mut profile = std::ptr::null_mut();
        let mut profile_len = 0;
        let mut logon = LUID::default();
        let mut token = HANDLE::default();
        let mut quotas = QUOTA_LIMITS::default();
        let mut substatus = 0;
        // SAFETY: All pointers refer to live locals, and `answer` is exactly what
        // CredUI produced for this authentication package.
        let status = unsafe {
            AllocateLocallyUniqueId(&mut source.SourceIdentifier).map_err(|_| UNAVAILABLE)?;
            let status = LsaLogonUser(
                lsa.0,
                &origin,
                SECURITY_LOGON_TYPE::Interactive,
                answer.package,
                answer.data,
                answer.len,
                None,
                &source,
                &mut profile,
                &mut profile_len,
                &mut logon,
                &mut token,
                &mut quotas,
                &mut substatus,
            );
            if !profile.is_null() {
                let _ = LsaFreeReturnBuffer(profile);
            }
            status
        };
        let same_user = if status.is_ok() {
            // SAFETY: A successful logon hands over ownership of the token.
            let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
            User::of(HANDLE(token.as_raw_handle()))?.is_same(user)
        } else {
            false
        };
        let own_blank_password =
            status == STATUS_ACCOUNT_RESTRICTION && is_blank_answer(answer, user);
        // SAFETY: Plain value conversion.
        let error = unsafe { LsaNtStatusToWinError(status) };
        Ok(judge(status, same_user, own_blank_password, error))
    }

    fn is_blank_answer(answer: &Answer, user: &User) -> bool {
        let mut name = [0u16; 514];
        let mut name_len = name.len() as u32;
        let mut password = Zeroizing::new([0u16; 257]);
        let mut password_len = password.len() as u32;
        // SAFETY: Both buffers pass their size, and CredUI produced the input.
        // A password that does not fit is an error, so it never counts as blank.
        let unpacked = unsafe {
            CredUnPackAuthenticationBufferW(
                CRED_PACK_FLAGS(0),
                answer.data,
                answer.len,
                PWSTR(name.as_mut_ptr()),
                &mut name_len,
                PWSTR::null(),
                None,
                PWSTR(password.as_mut_ptr()),
                &mut password_len,
            )
        };
        unpacked.is_ok() && password[0] == 0 && user.is_named(PCWSTR(name.as_ptr()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::Security::Credentials::CredPackAuthenticationBufferW;

        const DENIED: NTSTATUS = NTSTATUS(0xC000_006D_u32 as i32);
        const BAD: u32 = ERROR_LOGON_FAILURE.0;

        #[test]
        fn only_the_signed_in_user_is_confirmed() {
            let ok = NTSTATUS(0);
            assert_eq!(judge(ok, true, false, 0), Verdict::Confirmed);
            assert_eq!(judge(ok, false, false, 0), Verdict::Rejected(BAD));
            assert_eq!(judge(DENIED, true, true, BAD), Verdict::Rejected(BAD));
        }

        #[test]
        fn a_restricted_logon_counts_only_for_the_users_own_blank_password() {
            let restricted = STATUS_ACCOUNT_RESTRICTION;
            assert_eq!(judge(restricted, false, true, 1327), Verdict::Confirmed);
            assert_eq!(
                judge(restricted, false, false, 1327),
                Verdict::Rejected(1327)
            );
        }

        #[test]
        fn a_locked_account_is_not_asked_again() {
            for (same_user, own_blank_password) in [(false, false), (true, true)] {
                assert_eq!(
                    judge(
                        STATUS_ACCOUNT_LOCKED_OUT,
                        same_user,
                        own_blank_password,
                        1909
                    ),
                    Verdict::Locked
                );
            }
        }

        /// Shows the real dialog and changes nothing. Passes once you confirm:
        /// `cargo test -p tailnet-desk --lib --locked real_identity_check -- --ignored`
        #[test]
        #[ignore = "opens a Windows Security dialog that needs a person"]
        fn real_identity_check() {
            assert_eq!(ask(0, "TailnetDesk"), Ok(()));
        }

        fn packed(name: &str, password: &str) -> Vec<u8> {
            let name = HSTRING::from(name);
            let password = HSTRING::from(password);
            let mut len = 0;
            // SAFETY: The first call only asks for the size the second one uses.
            unsafe {
                let _ = CredPackAuthenticationBufferW(
                    CRED_PACK_FLAGS(0),
                    PCWSTR(name.as_ptr()),
                    PCWSTR(password.as_ptr()),
                    None,
                    &mut len,
                );
                let mut data = vec![0u8; len as usize];
                CredPackAuthenticationBufferW(
                    CRED_PACK_FLAGS(0),
                    PCWSTR(name.as_ptr()),
                    PCWSTR(password.as_ptr()),
                    Some(data.as_mut_ptr()),
                    &mut len,
                )
                .unwrap();
                data
            }
        }

        fn is_blank(name: &str, password: &str) -> bool {
            let mut data = packed(name, password);
            let answer = std::mem::ManuallyDrop::new(Answer {
                package: 0,
                data: data.as_mut_ptr().cast(),
                len: data.len() as u32,
            });
            is_blank_answer(&answer, &User::current().unwrap())
        }

        #[test]
        fn a_blank_answer_must_name_the_signed_in_user() {
            let name = format!(
                "{}\\{}",
                std::env::var("USERDOMAIN").unwrap(),
                std::env::var("USERNAME").unwrap()
            );
            assert!(is_blank(&name, ""));
            assert!(!is_blank(&name, "x"));
            assert!(!is_blank("BUILTIN\\Administrators", ""));
            assert!(!is_blank("td-no-such-account", ""));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_is_one_bounded_line() {
        assert_eq!(clean("a\0b\r\nc"), "abc");
        assert_eq!(clean(&"가".repeat(1000)).chars().count(), MAX_MESSAGE_CHARS);
    }
}
