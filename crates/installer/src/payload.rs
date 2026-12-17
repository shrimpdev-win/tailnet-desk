use crate::{
    elevation,
    platform::{self, install_dir, TempDir},
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    os::windows::io::AsRawHandle,
    process::Command,
    time::SystemTime,
};

include!(concat!(env!("OUT_DIR"), "/payload.rs"));

static PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));

pub const REBOOT: i32 = 3010;
pub const CANCELLED: i32 = 1223;
const WORKER: &str = "--elevated-install";
const OPT_IN: &str = "/TND_OPTIN=1";
const DESKTOP: &str = "/TND_DESKTOP=1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Missing,
    InvalidArgs,
    NotElevated,
    Extract,
    Integrity,
    Start,
    Wait,
}

impl Failure {
    pub fn code(self) -> i32 {
        match self {
            Self::Missing => 2,
            Self::InvalidArgs => 87,
            Self::NotElevated => 740,
            Self::Extract => 110,
            Self::Integrity => 23,
            Self::Start => 193,
            Self::Wait => 1603,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Progress {
    Installing,
    Service,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub opt_in: bool,
    pub desktop_shortcut: bool,
}

impl Options {
    fn parse(args: &[OsString]) -> Result<Self, Failure> {
        let mut options = Self::default();
        for arg in args {
            match arg.to_str() {
                Some(OPT_IN) if !options.opt_in => options.opt_in = true,
                Some(DESKTOP) if !options.desktop_shortcut => options.desktop_shortcut = true,
                _ => return Err(Failure::InvalidArgs),
            }
        }
        Ok(options)
    }

    fn flags(self) -> impl Iterator<Item = &'static str> {
        [
            self.opt_in.then_some(OPT_IN),
            self.desktop_shortcut.then_some(DESKTOP),
        ]
        .into_iter()
        .flatten()
    }

    pub fn worker_args(self) -> String {
        std::iter::once(WORKER)
            .chain(self.flags())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub fn headless(args: &[OsString]) -> Option<Result<i32, Failure>> {
    if args.iter().any(|a| a == WORKER) {
        // An internal invocation never prompts again, even if started directly.
        if args[0] != WORKER {
            return Some(Err(Failure::InvalidArgs));
        }
        return Some(Options::parse(&args[1..]).and_then(|options| {
            if !platform::elevated().map_err(|_| Failure::Start)? {
                return Err(Failure::NotElevated);
            }
            run(options, |_| {})
        }));
    }
    let silent = |arg: &OsString| arg == "/S" || arg == "--silent";
    if !args.iter().any(silent) {
        return None;
    }
    let flags: Vec<_> = args.iter().filter(|a| !silent(a)).cloned().collect();
    Some(Options::parse(&flags).and_then(|options| install(options, |_| {})))
}

pub fn install(options: Options, progress: impl Fn(Progress)) -> Result<i32, Failure> {
    if !HAS_PAYLOAD {
        return Err(Failure::Missing);
    }
    if platform::elevated().map_err(|_| Failure::Start)? {
        return run(options, progress);
    }
    let previous = service_stamp();
    let Some(worker) = elevation::start(options)? else {
        return Ok(CANCELLED);
    };
    progress(Progress::Installing);
    wait(&worker, previous, progress)
}

fn service_stamp() -> Option<SystemTime> {
    fs::metadata(install_dir()?.join(r"Service\tailnet-desk-svc.exe"))
        .ok()?
        .modified()
        .ok()
}

fn wait(
    process: &impl AsRawHandle,
    previous: Option<SystemTime>,
    progress: impl Fn(Progress),
) -> Result<i32, Failure> {
    let mut changed = false;
    loop {
        if let Some(code) = elevation::try_exit(process)? {
            return Ok(code);
        }
        if !changed && service_stamp().is_some_and(|t| Some(t) != previous) {
            progress(Progress::Service);
            changed = true;
        }
    }
}

fn verify(mut input: impl io::Read, hash: &str) -> Result<(), Failure> {
    let mut sha = Sha256::new();
    io::copy(&mut input, &mut sha).map_err(|_| Failure::Extract)?;
    if format!("{:x}", sha.finalize()) != hash {
        return Err(Failure::Integrity);
    }
    Ok(())
}

fn payload_command(dir: &TempDir, runtime: &TempDir, options: Options) -> Command {
    let mut command = Command::new(dir.payload_path());
    command
        .current_dir(dir.path())
        .env("TEMP", runtime.path())
        .env("TMP", runtime.path())
        .arg("/S")
        .args(options.flags());
    command
}

fn run(options: Options, progress: impl Fn(Progress)) -> Result<i32, Failure> {
    if !HAS_PAYLOAD {
        return Err(Failure::Missing);
    }
    let mut dir = TempDir::staging().map_err(|_| Failure::Extract)?;
    {
        let mut file = dir.create_payload().map_err(|_| Failure::Extract)?;
        file.write_all(PAYLOAD)
            .and_then(|_| file.sync_all())
            .map_err(|_| Failure::Extract)?;
    }
    // Keep the verified file open without write/delete sharing across launch.
    let mut image = dir.lock_payload().map_err(|_| Failure::Integrity)?;
    verify(&mut image, PAYLOAD_SHA256)?;
    progress(Progress::Installing);
    let previous = service_stamp();
    let runtime = TempDir::runtime().map_err(|_| Failure::Extract)?;
    let mut command = payload_command(&dir, &runtime, options);
    // Check the full path after callbacks, immediately before CreateProcess.
    let launch_guard = dir.lock_payload().map_err(|_| Failure::Integrity)?;
    let child = command.spawn().map_err(|_| Failure::Start)?;
    drop(launch_guard);
    let result = wait(&child, previous, progress);
    drop(image);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_overrides_both_temp_variables_in_a_separate_directory() {
        let image = TempDir::webview().unwrap();
        let runtime = if platform::elevated().unwrap() {
            TempDir::runtime().unwrap()
        } else {
            assert!(TempDir::runtime().is_err());
            TempDir::webview().unwrap()
        };
        let path = runtime.path().to_owned();
        assert_ne!(image.path(), path);
        let cmd = payload_command(&image, &runtime, Options::default());
        for key in ["TEMP", "TMP"] {
            assert!(cmd
                .get_envs()
                .any(|(k, v)| k == key && v == Some(path.as_os_str())));
        }
        fs::write(path.join("test.tmp"), b"test").unwrap();
        drop(runtime);
        assert!(!path.exists());
    }

    #[test]
    fn exact_bytes_and_embedded_digest() {
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        verify(&b"abc"[..], expected).unwrap();
        assert_eq!(verify(&b"abd"[..], expected), Err(Failure::Integrity));
        assert_eq!(HAS_PAYLOAD, !PAYLOAD.is_empty());
        if HAS_PAYLOAD {
            verify(PAYLOAD, PAYLOAD_SHA256).unwrap();
        } else {
            assert_eq!(run(Options::default(), |_| panic!()), Err(Failure::Missing));
        }
    }

    #[test]
    fn worker_exit_codes_are_preserved() {
        const CODE: &str = "TND_TEST_WORKER_EXIT";
        if let Ok(code) = std::env::var(CODE) {
            std::process::exit(code.parse().unwrap());
        }
        for expected in [0, REBOOT, CANCELLED, 1603, 259] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "payload::tests::worker_exit_codes_are_preserved"])
                .env(CODE, expected.to_string())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let forwarded = wait(&child, service_stamp(), |_| {});
            assert_eq!(child.wait().unwrap().code(), Some(expected));
            assert_eq!(forwarded, Ok(expected));
        }
    }

    #[test]
    fn only_fixed_flags_cross_elevation_boundary() {
        for opt_in in [false, true] {
            for desktop_shortcut in [false, true] {
                let options = Options {
                    opt_in,
                    desktop_shortcut,
                };
                let line = options.worker_args();
                let args: Vec<_> = line.split(' ').map(OsString::from).collect();
                assert_eq!(args[0], WORKER);
                assert_eq!(Options::parse(&args[1..]), Ok(options));
                assert_eq!(line.contains(OPT_IN), opt_in);
                assert_eq!(line.contains(DESKTOP), desktop_shortcut);
            }
        }
        for bad in ["/S", "--silent", WORKER, "/D=C:\\other", "/TND_OPTIN=0", ""] {
            assert_eq!(
                headless(&[WORKER.into(), bad.into()]),
                Some(Err(Failure::InvalidArgs))
            );
        }
        assert_eq!(
            headless(&[WORKER.into(), OPT_IN.into(), OPT_IN.into()]),
            Some(Err(Failure::InvalidArgs))
        );
        assert_eq!(
            headless(&["/S".into(), WORKER.into()]),
            Some(Err(Failure::InvalidArgs))
        );
        assert_eq!(headless(&[]), None);
        if !platform::elevated().unwrap() {
            assert_eq!(headless(&[WORKER.into()]), Some(Err(Failure::NotElevated)));
        }
        if !HAS_PAYLOAD {
            for silent in ["/S", "--silent"] {
                assert_eq!(
                    headless(&[silent.into(), OPT_IN.into()]),
                    Some(Err(Failure::Missing))
                );
            }
        }
    }
}
