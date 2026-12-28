use super::*;
use crate::worker_ipc::{accept_worker_pipe, create_worker_pipe, recv_worker_message};
use std::thread;

#[test]
fn picker_replies_are_one_local_file_or_explicit_cancellation() {
    let valid = r"C:\Reports\비용 보고서.xlsx";
    assert_eq!(
        Reply::Selected(valid.into()).selection().unwrap(),
        Some(PathBuf::from(valid))
    );
    // The transfer engine refuses these, and it can say why.
    for remote in [r"\\server\share\doc", r"\\?\UNC\server\share\doc"] {
        assert_eq!(
            Reply::Selected(remote.into()).selection(),
            Ok(Some(remote.into()))
        );
        assert_eq!(local_path(remote.into()), Err(UNAVAILABLE));
    }
    assert_eq!(Reply::Cancelled.selection(), Ok(None));
    assert_eq!(Reply::Failed.selection(), Err(UNAVAILABLE));
    for invalid in [
        "",
        "readme.txt",
        "C:relative.txt",
        r"C:\",
        r"C:\reports\..\secret",
        r"C:\report.txt:stream",
        r"\\.\pipe\server",
        "C:\\a\0b",
    ] {
        assert_eq!(
            Reply::Selected(invalid.into()).selection(),
            Err(UNAVAILABLE)
        );
    }
    assert_eq!(
        dialog::labels(0x0412),
        ("TailnetDesk · 연결한 PC로 파일 보내기", "보내기")
    );
    assert_eq!(dialog::labels(0x0409).1, "Send");
}

#[test]
fn children_require_a_private_pipe_and_the_installed_executable() {
    for invalid in ["", "bogus", r"..\other", &"0".repeat(33)] {
        assert!(pipe_name(invalid).is_err());
    }
    let nonce = "a".repeat(32);
    assert_ne!(
        pipe_name(&nonce).unwrap(),
        crate::worker_ipc::worker_pipe_name(&nonce).unwrap()
    );
    // The test process is never the installed service. No shell is created.
    assert_eq!(run_picker(&nonce), Err(UNAVAILABLE));
}

#[tokio::test]
async fn rejects_a_foreign_session_and_a_caller_outside_the_installed_worker() {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::{
        Security::{TOKEN_DUPLICATE, TOKEN_QUERY},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let mut handle = HANDLE::default();
    // SAFETY: The fixture borrows its own account for group checks and owns its handle.
    let token = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut handle,
        )
        .unwrap();
        OwnedHandle::from_raw_handle(handle.0)
    };
    let session = current_session().unwrap();
    assert_eq!(user_sid(&token, session.wrapping_add(1)), Err(UNAVAILABLE));
    if crate::is_elevated_admin_or_system() {
        assert_eq!(user_sid(&token, session), Err(UNAVAILABLE));
    } else {
        assert!(user_sid(&token, session).is_ok());
    }
    assert_eq!(pick_as_user(Arc::new(token)).await, Err(UNAVAILABLE.into()));
}

#[test]
fn private_pipe_binds_the_child_pid_and_rejects_untrusted_owners() {
    for expected in [std::process::id(), 0] {
        let name = pipe_name(&format!("{:032x}", rand::random::<u128>())).unwrap();
        let server = create_worker_pipe(&name, "D:P(A;;GA;;;OW)").unwrap();
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            let task = scope.spawn(|| {
                let accepted =
                    accept_worker_pipe(&server, None, Some(expected), &stop, START_TIMEOUT);
                if expected == 0 {
                    assert!(accepted.is_err());
                    return;
                }
                accepted.unwrap();
                let reply: Reply =
                    recv_worker_message(&server, &stop, Some(START_TIMEOUT)).unwrap();
                assert_eq!(
                    reply.selection().unwrap(),
                    Some(PathBuf::from(r"C:\test\fixture.txt"))
                );
            });
            let client = connect_worker_pipe(&name, false, START_TIMEOUT).unwrap();
            let session = current_session().unwrap();
            assert!(verify_server(&client, session.wrapping_add(1)).is_err());
            if !crate::is_running_as_system() {
                assert!(!system_owner(&client).unwrap());
                assert!(verify_server(&client, session).is_err());
            }
            if expected != 0 {
                send_worker_message(
                    &client,
                    &stop,
                    &Reply::Selected(r"C:\test\fixture.txt".into()),
                    START_TIMEOUT,
                )
                .unwrap();
            }
            task.join().unwrap();
        });
    }
}
