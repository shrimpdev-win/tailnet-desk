//! One running app per Windows account, also if it is signed in more than once.
//!
//! Two copies would overwrite each other's settings files and compete for the
//! hosting port. A second start asks the first copy to show its window and ends.
//! It cannot do that for a copy in another desktop session, so it only says so.
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::Duration,
};
use windows::{
    core::{Result, HSTRING, PWSTR},
    Win32::{
        Foundation::{LocalFree, HANDLE, HLOCAL, WAIT_ABANDONED, WAIT_OBJECT_0},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
            },
            GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{
            CreateEventW, CreateMutexW, GetCurrentProcess, OpenProcessToken, SetEvent,
            WaitForSingleObject, INFINITE,
        },
        UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY},
    },
};

/// Closing the first copy and starting again at once must still open the app.
const EXIT_WAIT: Duration = Duration::from_secs(3);

pub(crate) enum Start {
    /// This copy runs the app. Keep the claim until the process ends.
    First(Claim),
    /// Another copy already runs and was asked to show itself.
    Running,
    /// Another copy runs where this account is signed in as well.
    Elsewhere,
}

/// The mutexes belong to the thread that claimed them; Windows gives them up when that
/// thread ends, including after a crash.
pub(crate) struct Claim {
    _mutex: OwnedHandle,
    /// For all sessions. `None` if Windows refused it.
    _account: Option<OwnedHandle>,
    show: OwnedHandle,
}

/// Requests from other starts to show the window of this copy.
pub(crate) struct ShowRequests(OwnedHandle);

impl Claim {
    /// `None` when Windows cannot duplicate the handle.
    pub(crate) fn show_requests(&self) -> Option<ShowRequests> {
        self.show.try_clone().ok().map(ShowRequests)
    }
}

impl ShowRequests {
    /// Call `show` for each request, including one made before this call.
    pub(crate) fn listen(self, show: impl Fn() + Send + 'static) {
        std::thread::spawn(move || {
            while wait(&self.0, INFINITE) {
                show();
            }
        });
    }
}

/// `None` when Windows refuses the objects: starting is better than not starting.
pub(crate) fn start(minimized: bool) -> Option<Start> {
    let sid = match user_sid() {
        Ok(sid) => sid,
        Err(err) => {
            tracing::warn!(%err, "single instance check unavailable");
            return None;
        }
    };
    match claim(
        &format!("TailnetDesk.App.{sid}"),
        &sid,
        minimized,
        EXIT_WAIT,
    ) {
        Ok(start) => Some(start),
        Err(err) => {
            tracing::warn!(%err, "single instance check unavailable");
            None
        }
    }
}

fn claim(name: &str, sid: &str, minimized: bool, exit_wait: Duration) -> Result<Start> {
    // Only this account may use the objects. The medium label lets an ordinary
    // start reach a copy that runs as administrator.
    let access = Access::new(&format!(
        "O:{sid}D:P(A;;GA;;;{sid})(A;;GA;;;SY)S:(ML;;NW;;;ME)"
    ))?;
    let mutex = create_mutex(&access, &format!(r"Local\{name}"))?;
    // SAFETY: `access` outlives the call, and the returned handle has one owner.
    let show = unsafe {
        let show = CreateEventW(
            Some(&access.attributes()),
            false,
            false,
            &HSTRING::from(format!(r"Local\{name}.Show")),
        )?;
        OwnedHandle::from_raw_handle(show.0)
    };
    if !wait(&mutex, 0) {
        // Starting with Windows must not bring up a window that is already open.
        if !minimized {
            // SAFETY: Hands this start's right to take the foreground to the first
            // copy; `show` is a live event handle.
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                SetEvent(HANDLE(show.as_raw_handle()))?;
            }
        }
        if !wait(&mutex, exit_wait.as_millis() as u32) {
            return Ok(Start::Running);
        }
    }
    let account = create_mutex(&access, &format!(r"Global\{name}"))
        .inspect_err(|err| tracing::warn!(%err, "other sessions cannot be checked"))
        .ok();
    if let Some(account) = &account {
        // Another account can take the name first. That must not keep the app from starting.
        if !wait(account, exit_wait.as_millis() as u32) && owned_by(account, sid) {
            return Ok(Start::Elsewhere);
        }
    }
    Ok(Start::First(Claim {
        _mutex: mutex,
        _account: account,
        show,
    }))
}

fn create_mutex(access: &Access, name: &str) -> Result<OwnedHandle> {
    // SAFETY: `access` outlives the call, and the returned handle has one owner.
    unsafe {
        let mutex = CreateMutexW(Some(&access.attributes()), false, &HSTRING::from(name))?;
        Ok(OwnedHandle::from_raw_handle(mutex.0))
    }
}

/// Whether the account `sid` made this object.
fn owned_by(object: &OwnedHandle, sid: &str) -> bool {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut owner = PSID::default();
    // SAFETY: `owner` borrows `descriptor`, which is freed once and after the last use.
    unsafe {
        let read = GetSecurityInfo(
            HANDLE(object.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        );
        let same = read.is_ok() && sid_text(owner).is_ok_and(|text| text == sid);
        let _ = LocalFree(HLOCAL(descriptor.0));
        same
    }
}

fn wait(handle: &OwnedHandle, ms: u32) -> bool {
    // SAFETY: The borrowed handle stays open for the whole wait.
    let result = unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), ms) };
    result == WAIT_OBJECT_0 || result == WAIT_ABANDONED
}

struct Access(PSECURITY_DESCRIPTOR);

impl Access {
    fn new(sddl: &str) -> Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: On success the descriptor is owned by `Self` and freed once.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
        }
        Ok(Self(descriptor))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0 .0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for Access {
    fn drop(&mut self) {
        // SAFETY: Allocated by the SDDL conversion and not used afterwards.
        unsafe {
            let _ = LocalFree(HLOCAL(self.0 .0));
        }
    }
}

fn user_sid() -> Result<String> {
    // SAFETY: The token is owned here, the buffer is aligned for TOKEN_USER and as
    // large as Windows asked for, and the SID text is copied before it is freed.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let token = OwnedHandle::from_raw_handle(token.0);
        let token = HANDLE(token.as_raw_handle());
        let mut size = 0;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            (buffer.len() * 8) as u32,
            &mut size,
        )?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        sid_text(user.User.Sid)
    }
}

/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_text(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: The caller vouches for `sid`. The text is copied before it is freed once.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
        let sid = text.to_string();
        let _ = LocalFree(HLOCAL(text.0.cast()));
        Ok(sid?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use windows::Win32::System::Threading::ReleaseMutex;

    fn name() -> String {
        format!("TailnetDesk.Test.{:032x}", rand::random::<u128>())
    }

    /// Start on a thread of its own, as another process would, and say whether it
    /// became the first copy.
    fn another(name: &str, minimized: bool, wait: Duration) -> bool {
        let name = name.to_owned();
        std::thread::spawn(move || {
            matches!(
                claim(&name, &user_sid().unwrap(), minimized, wait).unwrap(),
                Start::First(_)
            )
        })
        .join()
        .unwrap()
    }

    #[test]
    fn a_second_start_shows_the_first_copy_and_ends() {
        let name = name();
        let sid = user_sid().unwrap();
        let Start::First(first) = claim(&name, &sid, false, Duration::ZERO).unwrap() else {
            panic!("nothing else runs");
        };
        let (shown, asked) = mpsc::channel();
        first.show_requests().unwrap().listen(move || {
            let _ = shown.send(());
        });

        // Starting with Windows stays quiet; a start by the user does not.
        assert!(!another(&name, true, Duration::ZERO));
        assert!(asked.recv_timeout(Duration::from_millis(300)).is_err());
        for _ in 0..2 {
            assert!(!another(&name, false, Duration::ZERO));
            asked.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }

    #[test]
    fn a_copy_in_another_session_of_the_account_keeps_this_one_from_starting() {
        let name = name();
        let sid = user_sid().unwrap();
        let start = || {
            let (name, sid) = (name.clone(), sid.clone());
            // A thread of its own, so that it gives up whatever it claimed.
            std::thread::spawn(move || {
                match claim(&name, &sid, false, Duration::from_millis(50)).unwrap() {
                    Start::First(_) => "first",
                    Start::Running => "running",
                    Start::Elsewhere => "elsewhere",
                }
            })
            .join()
            .unwrap()
        };
        // Of a copy in another session only the name for all sessions can be seen here.
        let access = Access::new(&format!("O:{sid}D:P(A;;GA;;;{sid})")).unwrap();
        let other = create_mutex(&access, &format!(r"Global\{name}")).unwrap();
        assert!(wait(&other, 0));
        assert_eq!(start(), "elsewhere");
        // Whoever else made it does not count.
        assert!(owned_by(&other, &sid));
        assert!(!owned_by(&other, "S-1-5-18"));

        // SAFETY: This thread owns the mutex.
        unsafe { ReleaseMutex(HANDLE(other.as_raw_handle())).unwrap() };
        assert_eq!(start(), "first");
    }

    #[test]
    fn a_start_while_the_first_copy_is_closing_takes_over() {
        let name = name();
        let (ready, claimed) = mpsc::channel();
        let (close, closing) = mpsc::channel::<()>();
        let first = {
            let name = name.clone();
            std::thread::spawn(move || {
                let start = claim(&name, &user_sid().unwrap(), false, Duration::ZERO).unwrap();
                ready.send(matches!(start, Start::First(_))).unwrap();
                let _ = closing.recv();
                std::thread::sleep(Duration::from_millis(200));
            })
        };
        assert!(claimed.recv().unwrap());
        close.send(()).unwrap();
        assert!(another(&name, false, Duration::from_secs(10)));
        first.join().unwrap();
    }
}
