//! The options of the host. A press changes one of them, in the service and in the files of
//! the app, which only count while the app itself hosts. Turning hosting on names the state
//! that was on show, so that it never starts with anything else.
use super::{
    change, run_inner, run_link, Link, ADMIN_REQUIRED, OUT_OF_STEP, SERVICE_OUTDATED,
    STATE_CHANGED, UNAVAILABLE, UNCHECKED,
};
use crate::host::security;
use crate::prelogin::OPTION_UNCLEAR;
use crate::state::{AppState, HostConfigDto, Inner, R};
use std::path::Path;
use tailnet_desk_protocol::{ServiceHostOptions, ServiceIpcRequest as Request, SettingsOperation};
use tailnet_desk_service::{
    classify_host_options_diff, classify_request, options_both_allow, HostStore,
};
use tauri::AppHandle;

/// A press on one option, with its new value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum HostOption {
    ShareClipboard(bool),
    AutoCreateDisplay(bool),
    RemoteDisplayControl(bool),
    CleanUpDisplays(bool),
    UacControl(bool),
    Curtain(bool),
    Hevc(bool),
    AutoLock(bool),
    GhostPointer(bool),
    DisarmAt(Option<u64>),
}
use HostOption::*;

impl HostOption {
    /// The switches without a command of their own, by the name of their field.
    pub(crate) fn named(name: &str, on: bool) -> Option<Self> {
        Some(match name {
            "shareClipboardToViewer" => ShareClipboard(on),
            "autoCreateVddOnHeadless" => AutoCreateDisplay(on),
            "allowRemoteVddControl" => RemoteDisplayControl(on),
            "cleanupTempVddOnDisconnect" => CleanUpDisplays(on),
            _ => return None,
        })
    }

    pub(crate) fn set(self, options: &mut ServiceHostOptions) {
        match self {
            ShareClipboard(on) => options.share_clipboard_to_viewer = on,
            AutoCreateDisplay(on) => options.auto_create_vdd_on_headless = on,
            RemoteDisplayControl(on) => options.allow_remote_vdd_control = on,
            CleanUpDisplays(on) => options.cleanup_temp_vdd_on_disconnect = on,
            UacControl(on) => options.allow_uac_control = on,
            Curtain(on) => options.allow_host_curtain = on,
            Hevc(on) => options.allow_hevc = on,
            AutoLock(on) => options.auto_lock_on_disconnect = on,
            GhostPointer(on) => options.allow_ghost_pointer = on,
            DisarmAt(at) => options.host_disarm_at_unix = at,
        }
    }

    /// The same option with the value that it has there.
    fn as_in(self, options: &ServiceHostOptions) -> Self {
        match self {
            ShareClipboard(_) => ShareClipboard(options.share_clipboard_to_viewer),
            AutoCreateDisplay(_) => AutoCreateDisplay(options.auto_create_vdd_on_headless),
            RemoteDisplayControl(_) => RemoteDisplayControl(options.allow_remote_vdd_control),
            CleanUpDisplays(_) => CleanUpDisplays(options.cleanup_temp_vdd_on_disconnect),
            UacControl(_) => UacControl(options.allow_uac_control),
            Curtain(_) => Curtain(options.allow_host_curtain),
            Hevc(_) => Hevc(options.allow_hevc),
            AutoLock(_) => AutoLock(options.auto_lock_on_disconnect),
            GhostPointer(_) => GhostPointer(options.allow_ghost_pointer),
            DisarmAt(_) => DisarmAt(options.host_disarm_at_unix),
        }
    }

    /// The same option as the service has it. `None`: an older service does not tell all of
    /// them, only those with a field of their own.
    fn in_service(self, shown: &HostConfigDto) -> Option<Self> {
        let told = shown.service_state().is_some()
            || self.own_request().is_some()
            || matches!(self, UacControl(_));
        told.then(|| self.as_in(&shown.options()))
    }

    /// Whether the app keeps it in `preferences.json`, and not in the store of the host.
    fn in_preferences(self) -> bool {
        !matches!(self, AutoLock(_) | GhostPointer(_) | DisarmAt(_))
    }

    /// Only the service can do these two.
    fn needs_service(self) -> bool {
        matches!(self, UacControl(_) | Hevc(_))
    }

    /// The request that changes nothing but this one, also in an older service.
    fn own_request(self) -> Option<Request> {
        Some(match self {
            Curtain(enabled) => Request::SetAllowHostCurtain { enabled },
            Hevc(enabled) => Request::SetAllowHevc { enabled },
            AutoLock(enabled) => Request::SetAutoLockOnDisconnect { enabled },
            GhostPointer(enabled) => Request::SetAllowGhostPointer { enabled },
            DisarmAt(disarm_at_unix) => Request::SetHostDisarmAt { disarm_at_unix },
            _ => return None,
        })
    }

    /// Five switches share one request. `was` differs in this option only. An older service
    /// takes all of them, so they have to be those that it has.
    fn shared_request(self, live: &HostConfigDto, state: Option<u64>) -> Request {
        let mut options = live.options();
        let mut was = options.clone();
        self.set(&mut options);
        match self {
            ShareClipboard(on) => ShareClipboard(!on),
            AutoCreateDisplay(on) => AutoCreateDisplay(!on),
            RemoteDisplayControl(on) => RemoteDisplayControl(!on),
            CleanUpDisplays(on) => CleanUpDisplays(!on),
            UacControl(on) => UacControl(!on),
            own => own,
        }
        .set(&mut was);
        Request::SetHostOptions {
            options,
            was: live.service_state().map(|_| was),
            state,
        }
    }

    /// What it takes to change it while the app itself hosts.
    fn operation(
        self,
        before: &ServiceHostOptions,
        after: &ServiceHostOptions,
    ) -> SettingsOperation {
        match self.own_request() {
            Some(request) => classify_request(&request),
            None => classify_host_options_diff(before, after).unwrap_or(SettingsOperation::Mutate),
        }
    }
}

/// What the files of the app hold.
pub(crate) fn in_files(inner: &Inner) -> ServiceHostOptions {
    let (prefs, local) = (&inner.prefs, &inner.local_security);
    ServiceHostOptions {
        share_clipboard_to_viewer: prefs.share_clipboard_to_viewer,
        auto_create_vdd_on_headless: prefs.auto_create_vdd_on_headless,
        allow_remote_vdd_control: prefs.allow_remote_vdd_control,
        cleanup_temp_vdd_on_disconnect: prefs.cleanup_temp_vdd_on_disconnect,
        allow_uac_control: prefs.allow_uac_control,
        allow_host_curtain: prefs.allow_host_curtain,
        allow_hevc: prefs.allow_hevc,
        auto_lock_on_disconnect: local.auto_lock_on_disconnect,
        host_disarm_at_unix: local.host_disarm_at_unix,
        allow_ghost_pointer: local.allow_ghost_pointer,
    }
}

/// Where the app keeps them: `preferences.json`, and the store of the in-app host.
pub(crate) struct Files<'a> {
    pub dir: &'a Path,
    pub store: &'a HostStore,
}

impl Files<'_> {
    fn save(&self, state: &AppState, option: HostOption) -> R<()> {
        let mut prefs = state.lock()?.prefs.clone();
        match option {
            ShareClipboard(on) => prefs.share_clipboard_to_viewer = on,
            AutoCreateDisplay(on) => prefs.auto_create_vdd_on_headless = on,
            RemoteDisplayControl(on) => prefs.allow_remote_vdd_control = on,
            CleanUpDisplays(on) => prefs.cleanup_temp_vdd_on_disconnect = on,
            UacControl(on) => prefs.allow_uac_control = on,
            Curtain(on) => prefs.allow_host_curtain = on,
            Hevc(on) => prefs.allow_hevc = on,
            AutoLock(_) | GhostPointer(_) | DisarmAt(_) => {
                return security::save_options(self.store, state, |saved| option.set(saved));
            }
        }
        prefs.toolbar_defaults_v2 = true;
        prefs.validate()?;
        crate::storage::save_prefs(self.dir, &prefs)?;
        state.lock()?.commit_preferences(&prefs);
        Ok(())
    }
}

/// Whether `after` allows nothing that `before` does not.
fn only_takes_away(before: &ServiceHostOptions, after: &ServiceHostOptions) -> bool {
    let mut both = options_both_allow(before, after);
    // It gives nobody access, but it does something by itself.
    both.auto_create_vdd_on_headless &= after.auto_create_vdd_on_headless;
    both == *after
}

/// Keep a restriction in the files even if the service lost the answer, except
/// for shared Admin switches that require a checked click. Never grant access
/// without a confirmed service change or, if none runs, local authorization.
///
/// `ask` gives what the service shows afterwards, or `None` if none runs. It calls its
/// argument once it knows that one runs, before it sends anything. The caller holds
/// `preferences_gate`.
///
/// Returns the option with the value that is in force now. Somebody else may have changed
/// it right after this request.
pub(crate) fn change_everywhere(
    state: &AppState,
    files: &Files<'_>,
    option: HostOption,
    ask: impl FnOnce(&mut dyn FnMut()) -> R<Option<Seen>>,
    authorize: impl FnOnce(SettingsOperation) -> R<()>,
) -> R<HostOption> {
    // They may have been busy when the app started. While the file with this option is,
    // nobody knows whether the change takes anything away. The other one does not matter.
    let host_known = security::refresh_options(files.store, state)?.is_ok();
    let known = if option.in_preferences() {
        crate::preferences::ensure_readable(files.dir).is_ok()
    } else {
        host_known
    };
    let (before, admin_snapshot) = {
        let inner = state.lock()?;
        (in_files(&inner), inner.config().options_need_confirmation)
    };
    let with = |option: HostOption| {
        let mut after = before.clone();
        option.set(&mut after);
        after
    };
    let needs_checked_click = admin_snapshot && option.own_request().is_none();
    let mut reached = false;
    let shown = ask(&mut || reached = true);
    let refused = shown.as_ref().is_err_and(|error| {
        if admin_snapshot {
            // A dedicated request may have taken effect if the readback failed.
            // Never mirror an explicit refusal, including a rejected settings proof.
            return error != UNCHECKED;
        }
        matches!(
            error.as_str(),
            ADMIN_REQUIRED | SERVICE_OUTDATED | STATE_CHANGED
        )
    });
    let done = reached
        && !needs_checked_click
        && !refused
        && known
        && only_takes_away(&before, &with(option))
        && files.save(state, option).is_ok();
    let Some(Seen { now: shown, lost }) = shown? else {
        if option.needs_service() || needs_checked_click {
            return Err(UNAVAILABLE.into());
        }
        authorize(option.operation(&before, &with(option)))?;
        return files.save(state, option).map(|()| option);
    };
    // Somebody else may have changed it again.
    let now = option.in_service(&shown).unwrap_or(option);
    let is_saved = if now == option {
        // Without an answer nobody has agreed to it.
        done || lost.is_some()
    } else {
        // What nobody has asked for here is only taken over if it is stricter than what the
        // file has by now.
        let saved = if done { with(option) } else { before.clone() };
        !known || !only_takes_away(&saved, &with(now))
    };
    let saved = if is_saved {
        Ok(())
    } else {
        files.save(state, now).map_err(|error| {
            tracing::warn!(%error, "the service uses an option that could not be saved here");
            OUT_OF_STEP.to_owned()
        })
    };
    // That the files differ from the service matters more than the lost answer.
    saved?;
    match lost {
        Some(error) => Err(error),
        None => Ok(now),
    }
}

/// Only secure-desktop control can retry an administrator refusal through the
/// Windows helper. Verify the state the user clicked before asking for consent.
/// The caller holds no gate while the user decides.
pub(crate) fn confirm_uac_control(
    state: &AppState,
    option: HostOption,
    clicked: Option<&str>,
    prompt: impl FnOnce(bool, u64) -> R<()>,
    look: impl FnOnce() -> R<Option<HostConfigDto>>,
) -> Option<R<Seen>> {
    let UacControl(on) = option else {
        return None;
    };
    let shown = {
        let inner = state.lock().ok()?;
        if inner.elevated {
            return None;
        }
        inner.config()
    };
    let Some(number) = shown.service_state() else {
        return Some(Err(SERVICE_OUTDATED.into()));
    };
    if !shown.checked_host_options {
        return Some(Err(SERVICE_OUTDATED.into()));
    }
    if !shown.options_need_confirmation
        || clicked != Some(shown.state.as_str())
        || shown.connection_unchecked
        || option.in_service(&shown) == Some(option)
    {
        return Some(Err(STATE_CHANGED.into()));
    }
    let asked = prompt(on, number);
    // Also after a refusal: the page may show something old.
    let now = look();
    Some(match asked {
        Err(error) if error != OPTION_UNCLEAR => Err(error),
        asked => now.and_then(|now| {
            let now = now.ok_or(UNAVAILABLE)?;
            if !now.settings_scope.is_admin()
                || !now.checked_host_options
                || option.in_service(&now) != Some(option)
            {
                return Err(asked.err().unwrap_or_else(|| STATE_CHANGED.into()));
            }
            Ok(Seen { now, lost: None })
        }),
    })
}

/// What the service shows, read again after something else than a request of the app.
pub(crate) fn look_again(app: &AppHandle) -> R<Option<HostConfigDto>> {
    run_inner(app, |link| {
        link.read(true).map_err(|_| UNCHECKED)?;
        Ok(link.shown()?.config)
    })
}

/// Only an explicit refusal may trigger an allowlisted administrator helper.
pub(crate) fn needs_admin(error: &str) -> bool {
    error == ADMIN_REQUIRED
}

/// What the service shows after a request.
pub(crate) struct Seen {
    now: HostConfigDto,
    /// Why the request failed: its answer is lost, and this does not show the change.
    lost: Option<String>,
}

impl Seen {
    fn done(self) -> R<HostConfigDto> {
        match self.lost {
            Some(error) => Err(error),
            None => Ok(self.now),
        }
    }
}

/// A click naming an Admin snapshot must never fall back to the in-app host.
/// For shared switches, defer the early local save until the owner is known.
pub(crate) fn change_in_service(
    app: &AppHandle,
    option: HostOption,
    dir: &Path,
    clicked: Option<&str>,
    known: &mut dyn FnMut(),
) -> R<Option<Seen>> {
    if option.own_request().is_some() {
        return run_link(app, false, known, |link| {
            press(link, option, dir, None, &mut || {})
        });
    }
    let seen = run_inner(app, |link| press(link, option, dir, clicked, known))?;
    require_service_for_click(clicked, seen)
}

fn require_service_for_click(clicked: Option<&str>, seen: Option<Seen>) -> R<Option<Seen>> {
    if clicked.is_some() && seen.is_none() {
        return Err(UNAVAILABLE.into());
    }
    Ok(seen)
}

fn press(
    link: &mut Link<'_>,
    option: HostOption,
    dir: &Path,
    clicked: Option<&str>,
    known: &mut dyn FnMut(),
) -> R<Seen> {
    let request = match option.own_request() {
        Some(request) => request,
        None => {
            link.read(false)?;
            let live = link.shown()?.config;
            let elevated = link.state.lock()?.elevated;
            // Ownership can change between rendering and clicking. Do not
            // synthesize a click token from a newer service read in that case.
            if clicked.is_some() || live.options_need_confirmation {
                if !live.checked_host_options || live.service_state().is_none() {
                    return Err(SERVICE_OUTDATED.into());
                }
                if elevated {
                    return Err(ADMIN_REQUIRED.into());
                }
                if !live.settings_scope.is_admin()
                    || clicked != Some(live.state.as_str())
                    || live.connection_unchecked
                    || option.in_service(&live) == Some(option)
                {
                    return Err(STATE_CHANGED.into());
                }
                let request = option.shared_request(&live, live.service_state());
                if matches!(option, UacControl(_)) {
                    // Preflight only. Never infer consent from a lost reply.
                    let result = change(link.pipe, request);
                    link.read(false)?;
                    return Err(result.err().unwrap_or_else(|| STATE_CHANGED.into()));
                }
                request
            } else {
                known();
                if live.service_state().is_none() {
                    // Older services take every option, including those only in this file.
                    crate::preferences::ensure_readable(dir)?;
                }
                option.shared_request(&live, None)
            }
        }
    };
    let seen = send(link, request, |now| option.in_service(now) == Some(option))?;
    if clicked.is_some() {
        // A checked click cannot be mirrored from a legacy or different host.
        if !seen.now.checked_host_options || seen.now.service_state().is_none() {
            return Err(SERVICE_OUTDATED.into());
        }
        if !seen.now.settings_scope.is_admin() || seen.now.connection_unchecked {
            return Err(STATE_CHANGED.into());
        }
        if let Some(error) = seen.lost {
            return Err(error);
        }
    }
    Ok(seen)
}

/// Turns hosting of the service on, if it still is what the user saw: `shown`. `None` means
/// that no service runs. `readable`: whether the file of the app holds the real settings.
pub(crate) fn turn_on(
    app: &AppHandle,
    shown: Option<&str>,
    readable: bool,
) -> R<Option<HostConfigDto>> {
    match run_inner(app, |link| switch_on(link, shown, readable)) {
        Err(error) if needs_admin(&error) => {
            // Do not elevate an activation carrying a legacy bulk options
            // payload. The service must compare the exact state that was shown.
            let live = look_again(app)?.ok_or(UNAVAILABLE)?;
            if !live.checked_host_options {
                return Err(SERVICE_OUTDATED.into());
            }
            if shown != Some(live.state.as_str()) || live.connection_unchecked {
                return Err(STATE_CHANGED.into());
            }
            let request = Request::SetHostEnabled {
                enabled: true,
                initial_options: None,
                state: Some(live.service_state().ok_or(SERVICE_OUTDATED)?),
            };
            super::elevated_snapshot(app, &request).map(|(snapshot, _)| Some(snapshot.config))
        }
        other => other,
    }
}

fn switch_on(link: &mut Link<'_>, shown: Option<&str>, readable: bool) -> R<HostConfigDto> {
    link.read(false)?;
    let live = link.shown()?.config;
    if shown != Some(live.state.as_str()) {
        return Err(STATE_CHANGED.into());
    }
    let state = live.service_state();
    let request = Request::SetHostEnabled {
        enabled: true,
        // An older service cannot show with what it would start, so it has to be told.
        initial_options: (state.is_none() && readable).then(|| live.options()),
        state,
    };
    send(link, request, |now| now.enabled)?.done()
}

/// Sends it and reads what there is then. Without an answer that has to tell whether it was
/// carried out.
fn send(
    link: &mut Link<'_>,
    request: Request,
    is_done: impl FnOnce(&HostConfigDto) -> bool,
) -> R<Seen> {
    let lost = match change(link.pipe, request) {
        Ok(_) => None,
        Err(error) if error == UNAVAILABLE => Some(error),
        Err(error) => {
            let _ = link.read(false);
            return Err(error);
        }
    };
    link.read(true).map_err(|_| UNCHECKED)?;
    let now = link.shown()?.config;
    let lost = lost.filter(|_| !is_done(&now));
    Ok(Seen { now, lost })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelogin::ElevatedServiceAction;
    use crate::settings_access::SETTINGS_LOCKED;
    use crate::state::{now_unix, Host, Scope};
    use std::os::windows::fs::OpenOptionsExt;
    use tailnet_desk_protocol::{DesktopKind, ErrorCode, ServiceIpcResponse as Response};
    use tailnet_desk_service::HostManager;

    /// What becomes of a request that changes something.
    #[derive(Clone, Copy, PartialEq)]
    enum Answer {
        Arrives,
        IsLost,
        /// And nothing can be read after it.
        IsLostForGood,
        SaysNo,
        /// A previous release still demands elevation for ordinary switches.
        RequiresAdmin,
        /// Somebody else is a moment faster.
        ComesAfter(HostOption),
        /// Somebody else changes this right after it, before the app looks.
        ComesBefore(HostOption),
        /// The same, and the answer is lost.
        IsLostBefore(HostOption),
    }

    /// The app and its files, and a real `HostManager` in place of the service.
    struct Pc {
        state: AppState,
        dir: std::path::PathBuf,
        store: HostStore,
        service: Option<HostManager>,
        answer: Answer,
        /// As in 1.3.8: it knows neither `state` nor `was` and does not tell its options.
        old: bool,
        /// Windows does not say whether the service runs.
        unsure: bool,
        /// The settings belong to an administrator, and the app is not one.
        admin: bool,
        unchecked_options: bool,
        sent: Vec<Request>,
    }

    impl Drop for Pc {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Pc {
        fn new() -> Self {
            static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let number = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("td-options-{}-{number}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let service = HostStore::for_dir(dir.join("service"), false);
            Self {
                state: AppState::default(),
                store: HostStore::for_dir(dir.clone(), false),
                service: Some(HostManager::new(service)),
                dir,
                answer: Answer::Arrives,
                old: false,
                unsure: false,
                admin: false,
                unchecked_options: false,
                sent: Vec::new(),
            }
        }

        /// With this in the files of the app.
        fn with(options: &[HostOption]) -> Self {
            let mut pc = Self::new();
            let service = pc.service.take();
            for option in options {
                pc.press(*option).unwrap();
            }
            pc.service = service;
            pc
        }

        fn link<T>(&mut self, op: impl FnOnce(&mut Link<'_>) -> R<T>) -> R<Option<T>> {
            self.link_as(Ok(self.service.is_some()), &mut || (), op)
        }

        /// `running` is what Windows says about the service.
        fn link_as<T>(
            &mut self,
            running: R<bool>,
            known: &mut dyn FnMut(),
            op: impl FnOnce(&mut Link<'_>) -> R<T>,
        ) -> R<Option<T>> {
            let service = &self.service;
            let (answer, old, sent) = (self.answer, self.old, &mut self.sent);
            let admin = self.admin;
            let unchecked_options = self.unchecked_options;
            let mut gone = false;
            let pipe = &mut |req: &Request| {
                let service = service.as_ref().expect("no service was to be asked");
                let mut reply = match req {
                    _ if gone => return Err(UNAVAILABLE.into()),
                    Request::GetStatus => Response::Status {
                        running_as_system: true,
                        active_session_id: 1,
                        active_desktop: DesktopKind::Default,
                        sas_policy_enabled: false,
                        version: "1.3.8".into(),
                        allow_uac_control: false,
                        build_sha: None,
                        settings_protection_supported: true,
                    },
                    Request::GetHostSnapshot => service.answer(req),
                    _ => {
                        sent.push(req.clone());
                        if answer == Answer::SaysNo {
                            return Ok(Response::Error {
                                code: ErrorCode::Unauthorized,
                                message: "settings locked".into(),
                            });
                        }
                        let uac = matches!(
                            req,
                            Request::SetHostOptions { options, was: Some(was), .. }
                                if options.allow_uac_control != was.allow_uac_control
                        );
                        if answer == Answer::RequiresAdmin || (admin && uac) {
                            return Ok(Response::Error {
                                code: ErrorCode::Unauthorized,
                                message: "administrator required for host configuration".into(),
                            });
                        }
                        let other = |option: HostOption| {
                            let Response::HostSnapshot { options, .. } =
                                service.answer(&Request::GetHostSnapshot)
                            else {
                                panic!("no snapshot")
                            };
                            let mut options = *options.unwrap();
                            option.set(&mut options);
                            service.answer(&Request::SetHostOptions {
                                options,
                                was: None,
                                state: None,
                            });
                        };
                        if let Answer::ComesAfter(option) = answer {
                            other(option);
                        }
                        let reply = if admin && matches!(req, Request::SetHostOptions { .. }) {
                            checked_change(service, req)
                        } else {
                            service.answer(req)
                        };
                        if let Answer::ComesBefore(option) | Answer::IsLostBefore(option) = answer {
                            other(option);
                        }
                        gone = answer == Answer::IsLostForGood;
                        let lost = matches!(answer, Answer::IsLost | Answer::IsLostBefore(_));
                        if gone || lost {
                            return Err(UNAVAILABLE.into());
                        }
                        reply
                    }
                };
                if let Response::HostSnapshot {
                    options,
                    state,
                    settings_scope,
                    checked_host_options,
                    ..
                } = &mut reply
                {
                    *checked_host_options = !old && !unchecked_options;
                    if admin {
                        *settings_scope = tailnet_desk_protocol::HostSettingsScope::Admin;
                    }
                    if old {
                        (*options, *state) = (None, None);
                    }
                }
                Ok(reply)
            };
            let mut link = Link {
                state: &self.state,
                pipe,
                show: &mut |_, _| {},
                settings_supported: true,
                unsure: false,
            };
            use windows::Win32::System::Services::{SERVICE_RUNNING, SERVICE_STOPPED};
            let said = running.map(|runs| {
                Some(if runs {
                    SERVICE_RUNNING
                } else {
                    SERVICE_STOPPED
                })
            });
            link.reach(said, known, op)
        }

        fn press(&mut self, option: HostOption) -> R<HostOption> {
            self.press_if(option, |_| Ok(()))
        }

        fn press_if(
            &mut self,
            option: HostOption,
            authorize: impl FnOnce(SettingsOperation) -> R<()>,
        ) -> R<HostOption> {
            self.press_at(option, None, authorize)
        }

        fn press_at(
            &mut self,
            option: HostOption,
            clicked: Option<&str>,
            authorize: impl FnOnce(SettingsOperation) -> R<()>,
        ) -> R<HostOption> {
            let (state, dir, store) = (self.state.clone(), self.dir.clone(), self.store.clone());
            let files = Files {
                dir: &dir,
                store: &store,
            };
            let ask = |known: &mut dyn FnMut()| {
                let running = match self.unsure {
                    true => Err(UNAVAILABLE.into()),
                    false => Ok(self.service.is_some()),
                };
                if option.own_request().is_some() {
                    return self.link_as(running, known, |link| {
                        press(link, option, &dir, None, &mut || {})
                    });
                }
                let seen = self.link_as(running, &mut || {}, |link| {
                    press(link, option, &dir, clicked, known)
                })?;
                require_service_for_click(clicked, seen)
            };
            change_everywhere(&state, &files, option, ask, authorize)
        }

        /// As `press_option` does it, for somebody who saw `clicked`. `prompt` is Windows and
        /// the helper of the service.
        fn click(
            &mut self,
            option: HostOption,
            clicked: Option<&str>,
            prompt: impl FnOnce(&HostManager, [String; 4]) -> R<()>,
        ) -> R<HostOption> {
            let error = match self.press_at(option, clicked, |_| Ok(())) {
                Err(error) if needs_admin(&error) => error,
                done => return done,
            };
            let state = self.state.clone();
            let pc = std::cell::RefCell::new(&mut *self);
            let prompt = |on, state| {
                let action = ElevatedServiceAction::SetUacControl { on, state };
                let args = action.args_vec();
                assert_eq!(action.args_str(), args.join(" "));
                prompt(
                    pc.borrow().service.as_ref().unwrap(),
                    args.try_into().unwrap(),
                )
            };
            let look = || Ok(Some(pc.borrow_mut().look()));
            let Some(seen) = confirm_uac_control(&state, option, clicked, prompt, look) else {
                return Err(error);
            };
            let seen = seen?;
            let files = Files {
                dir: &self.dir,
                store: &self.store,
            };
            let refuse = |_| panic!("a service runs");
            change_everywhere(&state, &files, option, |_| Ok(Some(seen)), refuse)
        }

        /// What is on show after a look at the service.
        fn look(&mut self) -> HostConfigDto {
            let _ = self.link(|link| link.read(false));
            self.state.lock().unwrap().config()
        }

        /// As `set_host_enabled` does it.
        fn turn_on(&mut self, shown: &str) -> R<HostConfigDto> {
            self.turn_on_while(shown, |_| ())
        }

        /// `then` happens while the app itself is about to listen.
        fn turn_on_while(&mut self, shown: &str, then: impl FnOnce(&mut Self)) -> R<HostConfigDto> {
            if let Some(config) = self.link(|link| switch_on(link, Some(shown), true))? {
                return Ok(config);
            }
            let requested = now_unix()?;
            let recover = || crate::preferences::recover(&self.state, &self.dir).map(drop);
            let (store, state) = (&self.store, &self.state);
            security::check_start(store, state, requested, Some(shown), recover, || ())?;
            let generation = self.state.begin_host(true)?;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap();
            let listens = || std::net::TcpStream::connect(port).is_ok();
            assert!(listens());
            then(self);
            let host = Host {
                scope: Scope {
                    ip: std::net::Ipv4Addr::new(100, 65, 2, 2),
                    network: "office".into(),
                    self_peer_id: None,
                    name: "pc".into(),
                },
                generation,
                fingerprint: String::new(),
                not_receiving: None,
                _stop: tokio::sync::oneshot::channel().0,
            };
            let done = crate::host::open(&self.state, Some(shown), host, listener);
            assert_eq!(listens(), done.is_ok());
            assert_eq!(self.state.lock()?.host.is_some(), done.is_ok());
            done.map(|(config, _)| config)
        }

        fn restart(&mut self) {
            self.state = AppState::default();
            let prefs = crate::storage::preferences(&self.dir);
            self.state.lock().unwrap().commit_preferences(&prefs);
            security::refresh_from(&self.store, &self.state).unwrap();
        }

        /// The options with which the app itself would host after a restart.
        fn saved(&self) -> ServiceHostOptions {
            let prefs = crate::storage::preferences(&self.dir);
            let state = AppState::default();
            state.lock().unwrap().commit_preferences(&prefs);
            security::refresh_from(&self.store, &state).unwrap();
            let inner = state.lock().unwrap();
            in_files(&inner)
        }
    }

    const ALL: [HostOption; 10] = [
        ShareClipboard(true),
        AutoCreateDisplay(true),
        RemoteDisplayControl(true),
        CleanUpDisplays(true),
        UacControl(true),
        Curtain(true),
        Hevc(true),
        AutoLock(true),
        GhostPointer(false),
        DisarmAt(Some(4_000_000_000)),
    ];

    #[test]
    fn a_press_changes_one_option_in_the_service_and_in_the_files() {
        for option in ALL {
            // The app and the service differ in others.
            let others = [ShareClipboard(true), RemoteDisplayControl(true)];
            let mut pc = Pc::with(&others.map(|o| if o == option { Curtain(true) } else { o }));
            let (mut service, mut files) = (pc.look().options(), pc.saved());
            assert_ne!(service, files);
            pc.press(option).unwrap();
            option.set(&mut service);
            option.set(&mut files);
            assert_eq!(pc.look().options(), service, "{option:?}");
            assert_eq!(pc.saved(), files, "{option:?}");
            assert_eq!(pc.sent.len(), 1);
        }
    }

    // Case a.
    #[test]
    fn a_service_that_has_stored_nothing_shows_and_uses_its_own_defaults() {
        let mut pc = Pc::with(&[ShareClipboard(true), RemoteDisplayControl(true)]);
        let pin = Some("739154".into());
        let set_pin = Request::SetUnattendedPin { enabled: true, pin };
        pc.link(|link| change(link.pipe, set_pin)).unwrap();
        let shown = pc.look();
        assert!(!shown.share_clipboard_to_viewer && !shown.allow_remote_vdd_control);
        let on = Request::SetPreLoginAccess {
            enabled: true,
            state: shown.service_state(),
        };
        pc.link(|link| change(link.pipe, on)).unwrap();
        let now = pc.look();
        assert!(
            now.enabled
                && now.options()
                    == ServiceHostOptions {
                        allow_uac_control: true,
                        ..shown.options()
                    }
        );
        assert!(pc.saved().share_clipboard_to_viewer);
    }

    // Case c.
    #[test]
    fn what_was_turned_off_stays_off_when_hosting_starts() {
        let mut pc = Pc::with(&[RemoteDisplayControl(true)]);
        pc.press(RemoteDisplayControl(false)).unwrap();
        let shown = pc.look();
        assert!(!shown.enabled && !shown.allow_remote_vdd_control);
        let now = pc.turn_on(&shown.state).unwrap();
        assert!(now.enabled && now.options() == shown.options());
        assert!(!pc.saved().allow_remote_vdd_control);
        let start = pc.sent.last().unwrap();
        assert!(matches!(
            start,
            Request::SetHostEnabled {
                initial_options: None,
                state: Some(_),
                ..
            }
        ));
    }

    // Case d, and b as the app sees it.
    #[test]
    fn hosting_does_not_start_with_options_that_were_not_on_show() {
        let mut pc = Pc::new();
        pc.press(ShareClipboard(false)).unwrap();
        let shown = pc.look();
        // The change is known before the request is sent, or only to the service.
        pc.press(ShareClipboard(true)).unwrap();
        assert_eq!(pc.turn_on(&shown.state).err().unwrap(), STATE_CHANGED);
        assert!(!pc
            .sent
            .iter()
            .any(|r| matches!(r, Request::SetHostEnabled { .. })));
        let shown = pc.look();
        assert!(!shown.enabled && shown.share_clipboard_to_viewer);
        pc.answer = Answer::ComesAfter(RemoteDisplayControl(true));
        assert_eq!(pc.turn_on(&shown.state).err().unwrap(), STATE_CHANGED);
        pc.answer = Answer::Arrives;
        // The press after that is for what is on show by then.
        let shown = pc.state.lock().unwrap().config();
        assert!(!shown.enabled && shown.allow_remote_vdd_control);
        assert!(pc.turn_on(&shown.state).unwrap().enabled);
    }

    // Case e, and the same for each other option that can be taken away.
    #[test]
    fn what_was_taken_away_is_in_the_files_even_if_nobody_answers() {
        let soon = now_unix().unwrap() + 3_600;
        let given = [
            ShareClipboard(true),
            RemoteDisplayControl(true),
            AutoCreateDisplay(true),
            Curtain(true),
            GhostPointer(true),
            AutoLock(false),
            DisarmAt(Some(soon + 60)),
        ];
        let taken = [
            ShareClipboard(false),
            RemoteDisplayControl(false),
            AutoCreateDisplay(false),
            Curtain(false),
            GhostPointer(false),
            AutoLock(true),
            DisarmAt(Some(soon)),
        ];
        for (before, after) in given.into_iter().zip(taken) {
            for (option, answer, error, kept) in [
                (after, Answer::IsLostForGood, UNCHECKED, false),
                (after, Answer::SaysNo, SETTINGS_LOCKED, false),
                // What gives access waits for the service, a later end of hosting too.
                (before, Answer::IsLostForGood, UNCHECKED, true),
                (before, Answer::SaysNo, SETTINGS_LOCKED, true),
            ] {
                let mut pc = Pc::with(&[if option == after { before } else { after }]);
                pc.answer = answer;
                assert_eq!(pc.press(option).unwrap_err(), error, "{option:?}");
                let mut expected = pc.saved();
                option.set(&mut expected);
                assert_eq!(pc.saved() != expected, kept, "{option:?}");
                // The service has stopped, and the app starts again and hosts by itself.
                pc.service = None;
                pc.restart();
                let shown = pc.look();
                let now = pc.turn_on(&shown.state).unwrap();
                option.set(&mut expected);
                let mut wanted = now.options();
                option.set(&mut wanted);
                assert_eq!(now.options() != wanted, kept, "{option:?}");
            }
        }
    }

    // Case g.
    #[test]
    fn a_refused_change_is_not_made_in_the_files_either() {
        let mut pc = Pc::with(&[AutoLock(true)]);
        pc.answer = Answer::SaysNo;
        assert_eq!(pc.press(AutoLock(false)).unwrap_err(), SETTINGS_LOCKED);
        pc.service = None;
        // The app itself asks for the same proof.
        let refuse = |op| {
            assert_eq!(op, SettingsOperation::Weaken);
            Err("refused".into())
        };
        assert_eq!(pc.press_if(AutoLock(false), refuse).unwrap_err(), "refused");
        let shown = pc.look();
        assert!(pc.turn_on(&shown.state).unwrap().auto_lock_on_disconnect);
        // Only the service can do these.
        for option in [UacControl(true), Hevc(true)] {
            assert_eq!(pc.press(option).unwrap_err(), UNAVAILABLE);
        }
    }

    // The private store has no Windows principal. Check the token before
    // passing the change to the manager; its own tests cover the scope check.
    fn checked_change(service: &HostManager, req: &Request) -> Response {
        let mut request = req.clone();
        let Request::SetHostOptions { state, .. } = &mut request else {
            panic!("unexpected request");
        };
        let Response::HostSnapshot { state: live, .. } = service.answer(&Request::GetHostSnapshot)
        else {
            panic!("no snapshot");
        };
        if state.take() != live {
            return Response::Error {
                code: ErrorCode::Internal,
                message: tailnet_desk_service::STATE_CHANGED_MSG.into(),
            };
        }
        service.answer(&request)
    }

    fn no_prompt(_: &HostManager, _: [String; 4]) -> R<()> {
        panic!("unexpected UAC")
    }

    /// The helper after a "yes".
    fn helper(service: &HostManager, args: [String; 4]) -> R<()> {
        use tailnet_desk_service::prelogin as sp;
        let change = sp::parse_host_option_args(&args.map(Into::into)).unwrap();
        let ask = |req: &Request| {
            let mut reply = service.answer(req);
            if let Response::HostSnapshot { settings_scope, .. } = &mut reply {
                *settings_scope = tailnet_desk_protocol::HostSettingsScope::Admin;
            }
            Ok(reply)
        };
        let send = |req: &Request| Ok(Some(checked_change(service, req)));
        match sp::change_host_option(&change, ask, send) {
            sp::PRELOGIN_EXIT_OK => Ok(()),
            sp::PRELOGIN_EXIT_STATE_CHANGED => Err(STATE_CHANGED.into()),
            code => panic!("helper: {code}"),
        }
    }

    const SHARED: [fn(bool) -> HostOption; 5] = [
        ShareClipboard,
        AutoCreateDisplay,
        RemoteDisplayControl,
        CleanUpDisplays,
        UacControl,
    ];

    /// The settings of an administrator, with this value there and in the files.
    fn of_admin(option: HostOption) -> Pc {
        let mut pc = Pc::new();
        pc.press(option).unwrap();
        pc.admin = true;
        assert!(pc.look().options_need_confirmation);
        pc.sent.clear();
        pc
    }

    #[test]
    fn ordinary_options_never_elevate_or_mirror_on_legacy_admin_refusal() {
        for (before, wanted) in [
            (ShareClipboard(true), ShareClipboard(false)),
            (AutoCreateDisplay(true), AutoCreateDisplay(false)),
            (RemoteDisplayControl(true), RemoteDisplayControl(false)),
            (CleanUpDisplays(false), CleanUpDisplays(true)),
            (Curtain(true), Curtain(false)),
            (Hevc(true), Hevc(false)),
            (AutoLock(false), AutoLock(true)),
            (GhostPointer(true), GhostPointer(false)),
            (DisarmAt(None), DisarmAt(Some(4_000_000_000))),
        ] {
            let mut pc = of_admin(before);
            let shown = pc.look();
            let clicked = wanted
                .own_request()
                .is_none()
                .then_some(shown.state.as_str());
            let files = pc.saved();
            pc.answer = Answer::RequiresAdmin;
            assert_eq!(
                pc.click(wanted, clicked, no_prompt).unwrap_err(),
                SERVICE_OUTDATED,
                "{wanted:?}"
            );
            assert_eq!(pc.sent.len(), 1);
            assert_eq!(pc.saved(), files);
            assert_eq!(pc.look().options(), shown.options());
            pc.answer = Answer::Arrives;
            assert_eq!(pc.click(wanted, clicked, no_prompt), Ok(wanted));
            assert_eq!(wanted.as_in(&pc.saved()), wanted);
        }
    }

    #[test]
    fn uac_control_requires_a_matching_readback_even_after_helper_success() {
        let mut pc = of_admin(UacControl(true));
        let shown = pc.look();
        let result = pc.click(UacControl(false), Some(&shown.state), |_, _| Ok(()));
        assert_eq!(result.unwrap_err(), STATE_CHANGED);
        assert!(pc.saved().allow_uac_control);
    }

    #[test]
    fn a_first_admin_option_needs_the_exact_state_shown_after_ownership_changed() {
        for option in SHARED {
            let mut pc = Pc::new();
            let first = pc.look();
            assert!(!first.options_need_confirmation);
            let on = option(true);
            let wanted = option(on.in_service(&first) != Some(on));
            let files = pc.saved();
            // No host file exists yet. A newly registered policy has an
            // administrator owner, so this click lacks a checked state.
            pc.admin = true;
            assert_eq!(
                pc.click(wanted, None, no_prompt).unwrap_err(),
                STATE_CHANGED
            );
            assert!(pc.sent.is_empty());
            assert_eq!(pc.saved(), files);
            let shown = pc.look();
            assert!(shown.options_need_confirmation);
            assert_eq!(pc.click(wanted, Some(&shown.state), helper), Ok(wanted));
            assert_eq!(wanted.in_service(&pc.look()), Some(wanted));
            assert_eq!(wanted.as_in(&pc.saved()), wanted);
        }
    }

    #[test]
    fn only_uac_control_asks_windows_after_a_checked_admin_click() {
        for option in SHARED {
            for on in [true, false] {
                let mut pc = of_admin(option(!on));
                let shown = pc.look();
                let (mut service, mut files) = (shown.options(), pc.saved());
                let mut asked = false;
                let yes = |service: &HostManager, args| {
                    asked = true;
                    helper(service, args)
                };
                let wanted = option(on);
                assert_eq!(pc.click(wanted, Some(&shown.state), yes), Ok(wanted));
                assert_eq!(asked, matches!(wanted, UacControl(_)));
                wanted.set(&mut service);
                wanted.set(&mut files);
                assert_eq!(
                    pc.sent,
                    [Request::SetHostOptions {
                        options: service.clone(),
                        was: Some(shown.options()),
                        state: shown.service_state(),
                    }]
                );
                assert_eq!(pc.look().options(), service, "{wanted:?}");
                assert_eq!(pc.saved(), files, "{wanted:?}");
            }
        }
    }

    #[test]
    fn a_stale_or_locked_admin_click_changes_neither_copy() {
        for option in SHARED {
            for on in [true, false] {
                let mut pc = of_admin(option(!on));
                let shown = pc.look();
                let (service, files) = (shown.options(), pc.saved());
                let (wanted, seen) = (option(on), Some(shown.state.as_str()));
                assert_eq!(
                    pc.click(wanted, None, no_prompt).unwrap_err(),
                    STATE_CHANGED
                );
                let old = pc.click(wanted, Some("stale"), no_prompt);
                assert_eq!(old.unwrap_err(), STATE_CHANGED);
                pc.answer = Answer::SaysNo;
                assert_eq!(
                    pc.click(wanted, seen, no_prompt).unwrap_err(),
                    SETTINGS_LOCKED
                );
                pc.answer = Answer::Arrives;
                pc.old = true;
                let outdated = pc.click(wanted, Some("s"), no_prompt);
                assert_eq!(outdated.unwrap_err(), SERVICE_OUTDATED);
                pc.old = false;
                assert_eq!(pc.saved(), files);
                assert_eq!(pc.look().options(), service);

                // Another change wins before the checked write, or during consent.
                let raced = if matches!(wanted, UacControl(_)) {
                    let late = |service: &HostManager, args| {
                        service.answer(&Request::SetAllowGhostPointer { enabled: false });
                        helper(service, args)
                    };
                    pc.click(wanted, seen, late)
                } else {
                    pc.answer = Answer::ComesAfter(GhostPointer(false));
                    pc.click(wanted, seen, no_prompt)
                };
                assert_eq!(raced.unwrap_err(), STATE_CHANGED);
                let now = ServiceHostOptions {
                    allow_ghost_pointer: false,
                    ..service
                };
                assert_eq!(pc.look().options(), now, "{wanted:?}");
                assert_eq!(pc.saved(), files, "{wanted:?}");
            }
        }
    }

    #[test]
    fn a_cancelled_or_failed_uac_prompt_changes_neither_copy() {
        for on in [true, false] {
            let mut pc = of_admin(UacControl(!on));
            let shown = pc.look();
            let files = pc.saved();
            for error in [crate::prelogin::UAC_CANCELLED, "failed"] {
                let refuse = |_: &HostManager, _| Err(error.into());
                let refused = pc.click(UacControl(on), Some(&shown.state), refuse);
                assert_eq!(refused.unwrap_err(), error);
                assert_eq!(pc.saved(), files);
                assert_eq!(pc.look().options(), shown.options());
            }
        }
    }

    #[test]
    fn admin_auto_lock_is_kept_after_a_lost_reply_but_not_a_refusal() {
        let mut pc = of_admin(AutoLock(false));
        pc.answer = Answer::SaysNo;
        let refused = pc.click(AutoLock(true), None, no_prompt);
        assert_eq!(refused.unwrap_err(), SETTINGS_LOCKED);
        assert!(!pc.saved().auto_lock_on_disconnect);
        assert!(!pc.look().auto_lock_on_disconnect);

        pc.answer = Answer::IsLostForGood;
        for on in [true, false] {
            let lost = pc.click(AutoLock(on), None, no_prompt);
            assert_eq!(lost.unwrap_err(), UNCHECKED);
            // Only the restriction survives locally without confirmation.
            assert!(pc.saved().auto_lock_on_disconnect);
            assert_eq!(pc.look().auto_lock_on_disconnect, on);
        }
    }

    #[test]
    fn a_checked_click_with_a_lost_reply_requires_a_service_readback() {
        for (answer, expected) in [
            (Answer::IsLost, Ok(ShareClipboard(false))),
            (Answer::IsLostBefore(ShareClipboard(true)), Err(UNAVAILABLE)),
            (Answer::IsLostForGood, Err(UNCHECKED)),
        ] {
            let mut pc = of_admin(ShareClipboard(true));
            let shown = pc.look().state;
            pc.answer = answer;
            let done = pc.click(ShareClipboard(false), Some(&shown), no_prompt);
            assert_eq!(done, expected.map_err(str::to_owned));
            assert_eq!(pc.saved().share_clipboard_to_viewer, expected.is_err());
        }
    }

    #[test]
    fn an_admin_option_never_falls_back_to_a_different_host_or_an_older_service() {
        let mut pc = of_admin(ShareClipboard(true));
        let shown = pc.look().state;
        let files = pc.saved();
        let click = |pc: &mut Pc| pc.click(ShareClipboard(false), Some(&shown), no_prompt);
        pc.state.lock().unwrap().elevated = true;
        assert!(!pc.look().options_need_confirmation);
        assert_eq!(click(&mut pc).unwrap_err(), ADMIN_REQUIRED);
        pc.state.lock().unwrap().elevated = false;
        pc.unchecked_options = true;
        assert_eq!(click(&mut pc).unwrap_err(), SERVICE_OUTDATED);
        pc.unchecked_options = false;
        pc.admin = false;
        assert_eq!(click(&mut pc).unwrap_err(), STATE_CHANGED);
        pc.admin = true;
        pc.service = None;
        assert_eq!(click(&mut pc).unwrap_err(), UNAVAILABLE);
        assert!(pc.sent.is_empty());
        assert_eq!(pc.saved(), files);
    }

    #[test]
    fn a_confirmed_change_without_a_clear_answer_is_looked_up() {
        for arrives in [true, false] {
            let mut pc = of_admin(UacControl(true));
            let shown = pc.look().state;
            let unclear = |service: &HostManager, args| {
                if arrives {
                    helper(service, args)?;
                }
                Err(OPTION_UNCLEAR.into())
            };
            let done = pc.click(UacControl(false), Some(&shown), unclear);
            assert_eq!(done.is_ok(), arrives);
            assert!(arrives || done == Err(OPTION_UNCLEAR.into()));
            assert_eq!(pc.look().allow_uac_control, !arrives);
            assert_eq!(pc.saved().allow_uac_control, !arrives);
        }
    }

    // Case k.
    #[test]
    fn hosting_starts_only_where_it_was_on_show() {
        let mut pc = Pc::with(&[ShareClipboard(true)]);
        pc.service
            .as_ref()
            .unwrap()
            .answer(&Request::SetHostOptions {
                options: ServiceHostOptions {
                    share_clipboard_to_viewer: false,
                    ..Default::default()
                },
                was: None,
                state: None,
            });
        let by_service = pc.look();
        assert!(!by_service.share_clipboard_to_viewer);
        let service = pc.service.take();
        assert_eq!(pc.turn_on(&by_service.state).err().unwrap(), STATE_CHANGED);
        let by_app = pc.look();
        assert!(!by_app.enabled && by_app.share_clipboard_to_viewer);
        // And the other way round.
        pc.service = service;
        assert_eq!(pc.turn_on(&by_app.state).err().unwrap(), STATE_CHANGED);
        assert!(!pc.look().enabled);
        // Nor without any state, or one of another run of the app.
        pc.service = None;
        for state in ["", "s", "a", "a0", "s0"] {
            assert_eq!(pc.turn_on(state).err().unwrap(), STATE_CHANGED);
        }
        let shown = pc.look();
        assert!(pc.turn_on(&shown.state).unwrap().enabled);
    }

    #[test]
    fn an_older_service_is_asked_as_before() {
        let mut pc = Pc::with(&[ShareClipboard(false), RemoteDisplayControl(true)]);
        pc.old = true;
        let shown = pc.look();
        assert_eq!(shown.state, "s");
        assert!(!shown.share_clipboard_to_viewer && shown.allow_remote_vdd_control);
        pc.press(CleanUpDisplays(true)).unwrap();
        let options = ServiceHostOptions {
            cleanup_temp_vdd_on_disconnect: true,
            ..shown.options()
        };
        assert!(pc.look().cleanup_temp_vdd_on_disconnect);
        assert!(pc.turn_on("s").unwrap().enabled);
        let expected = [
            Request::SetHostOptions {
                options: options.clone(),
                was: None,
                state: None,
            },
            Request::SetHostEnabled {
                enabled: true,
                initial_options: Some(options),
                state: None,
            },
        ];
        assert_eq!(pc.sent, expected);
        // It cannot show that a change arrived if its answer is lost.
        pc.answer = Answer::IsLost;
        let lost = pc.press(ShareClipboard(false)).unwrap_err();
        assert_eq!(lost, UNAVAILABLE);
    }

    #[test]
    fn a_lost_answer_counts_if_the_service_shows_the_change() {
        let mut pc = Pc::new();
        pc.answer = Answer::IsLost;
        pc.press(RemoteDisplayControl(true)).unwrap();
        assert!(pc.saved().allow_remote_vdd_control);
        let shown = pc.look();
        assert!(pc.turn_on(&shown.state).unwrap().enabled);
        // And if nobody can see it, the user is told so.
        pc.answer = Answer::IsLostForGood;
        pc.link(|link| change(link.pipe, super::super::OFF))
            .unwrap_err();
        let shown = pc.look();
        assert!(!shown.enabled);
        assert_eq!(pc.turn_on(&shown.state).err().unwrap(), UNCHECKED);
        assert!(pc.state.lock().unwrap().config().connection_unchecked);
    }

    #[test]
    fn a_change_that_the_files_cannot_take_is_reported() {
        let mut pc = Pc::with(&[ShareClipboard(true)]);
        crate::storage::save_prefs(&pc.dir, &pc.state.lock().unwrap().prefs).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(pc.dir.join("preferences.json"))
            .unwrap();
        assert_eq!(pc.press(ShareClipboard(false)).unwrap_err(), OUT_OF_STEP);
        assert!(!pc.look().share_clipboard_to_viewer, "the service has it");
        // Also if the answer is lost and somebody else has turned it off.
        pc.answer = Answer::IsLostBefore(ShareClipboard(false));
        assert_eq!(pc.press(ShareClipboard(true)).unwrap_err(), OUT_OF_STEP);
        drop(held);
        assert!(pc.saved().share_clipboard_to_viewer);
    }

    #[test]
    fn the_app_itself_starts_only_with_what_it_had_on_show() {
        // A timer that passes changes what hosting would start with.
        let end = now_unix().unwrap() + 3;
        let mut pc = Pc::with(&[DisarmAt(Some(end))]);
        pc.service = None;
        let shown = pc.look();
        assert!(shown.host_disarm_at_unix.is_some());
        while now_unix().unwrap() <= end {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let now = pc.look();
        assert!(now.host_disarm_at_unix.is_none() && now.state != shown.state);
        assert_eq!(pc.turn_on(&shown.state).err().unwrap(), STATE_CHANGED);
        assert!(pc.turn_on(&now.state).unwrap().enabled);

        // The files could not be read when the app started.
        for name in ["preferences.json", "host_config.json"] {
            let mut pc = Pc::with(&[RemoteDisplayControl(true), GhostPointer(true)]);
            pc.service = None;
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(pc.dir.join(name))
                .unwrap();
            pc.state = AppState::default();
            let prefs = crate::storage::preferences(&pc.dir);
            pc.state.lock().unwrap().commit_preferences(&prefs);
            let _ = security::refresh_from(&pc.store, &pc.state);
            let shown = pc.look();
            drop(held);
            assert_eq!(
                pc.turn_on(&shown.state).err().unwrap(),
                STATE_CHANGED,
                "{name}"
            );
            let now = pc.look();
            assert!(!now.enabled && now.allow_remote_vdd_control && now.allow_ghost_pointer);
            assert!(pc.turn_on(&now.state).unwrap().enabled);
        }

        // A change while hosting is on its way.
        let mut pc = Pc::new();
        pc.service = None;
        let shown = pc.look();
        let done = pc.turn_on_while(&shown.state, |pc| {
            pc.press(Curtain(true)).unwrap();
        });
        assert_eq!(done.err().unwrap(), STATE_CHANGED);
        let now = pc.look();
        assert!(!now.enabled && now.allow_host_curtain);
        assert!(pc.turn_on(&now.state).unwrap().enabled);
        let inner = pc.state.lock().unwrap();
        assert!(inner.still_shown(None).is_err());
    }

    /// Holds a file as a virus scanner does.
    fn hold(path: &Path) -> std::fs::File {
        let mut open = std::fs::OpenOptions::new();
        open.read(true).share_mode(0).open(path).unwrap()
    }

    #[test]
    fn a_file_that_was_not_read_is_not_changed_before_the_service_agrees() {
        let soon = now_unix().unwrap() + 3_600;
        let mut pc = Pc::with(&[DisarmAt(Some(soon))]);
        let held = std::cell::Cell::new(Some(hold(&pc.dir.join("host_config.json"))));
        pc.state = AppState::default();
        let _ = security::refresh_from(&pc.store, &pc.state);
        assert!(pc.look().host_disarm_at_unix.is_none());
        pc.answer = Answer::SaysNo;
        // It can be read again just before the request is sent.
        let (state, dir, store) = (pc.state.clone(), pc.dir.clone(), pc.store.clone());
        let files = Files {
            dir: &dir,
            store: &store,
        };
        let ask = |known: &mut dyn FnMut()| {
            drop(held.take());
            known();
            pc.link(|link| press(link, DisarmAt(None), &dir, None, &mut || {}))
        };
        let done = change_everywhere(&state, &files, DisarmAt(None), ask, |_| panic!());
        assert_eq!(done.unwrap_err(), SETTINGS_LOCKED);
        assert_eq!(pc.saved().host_disarm_at_unix, Some(soon));
        // And with the consent of the service it is dropped there as well.
        pc.answer = Answer::Arrives;
        pc.press(DisarmAt(None)).unwrap();
        assert_eq!(pc.saved().host_disarm_at_unix, None);
    }

    #[test]
    fn a_busy_file_does_not_hold_up_an_option_of_the_other_one() {
        for (option, file) in [
            (ShareClipboard(false), "host_config.json"),
            (AutoLock(true), "preferences.json"),
        ] {
            let other_way = match option {
                AutoLock(_) => AutoLock(false),
                _ => ShareClipboard(true),
            };
            let mut pc = Pc::with(&[other_way, RemoteDisplayControl(true), GhostPointer(true)]);
            let held = hold(&pc.dir.join(file));
            pc.state = AppState::default();
            let prefs = crate::storage::preferences(&pc.dir);
            pc.state.lock().unwrap().commit_preferences(&prefs);
            pc.answer = Answer::IsLostForGood;
            pc.press(option).unwrap_err();
            drop(held);
            assert_eq!(option.as_in(&pc.saved()), option, "{file}");
        }
    }

    #[test]
    fn a_press_that_fails_before_the_service_is_known_changes_no_file() {
        let mut pc = Pc::with(&[ShareClipboard(true), AutoLock(false)]);
        pc.unsure = true;
        for option in [ShareClipboard(false), AutoLock(true)] {
            let before = pc.saved();
            assert_eq!(pc.press(option).unwrap_err(), UNAVAILABLE);
            assert_eq!(pc.saved(), before, "{option:?}");
        }
        assert_eq!(pc.sent, []);
    }

    #[test]
    fn an_older_service_never_gets_the_defaults_of_an_unread_file() {
        let mut pc = Pc::with(&[ShareClipboard(true), RemoteDisplayControl(true)]);
        pc.old = true;
        let held = hold(&pc.dir.join("preferences.json"));
        pc.state = AppState::default();
        let prefs = crate::storage::preferences(&pc.dir);
        pc.state.lock().unwrap().commit_preferences(&prefs);
        for option in [UacControl(true), CleanUpDisplays(true)] {
            let error = pc.press(option).unwrap_err();
            assert!(error.starts_with("[td:preferences.unreadable]"), "{error}");
        }
        assert_eq!(pc.sent, [], "nothing was sent");
        // What has a request of its own changes nothing else.
        pc.press(GhostPointer(true)).unwrap();
        drop(held);
        crate::preferences::recover(&pc.state, &pc.dir).unwrap();
        pc.press(CleanUpDisplays(true)).unwrap();
        let Some(Request::SetHostOptions { options, .. }) = pc.sent.last() else {
            panic!("not sent");
        };
        assert!(options.share_clipboard_to_viewer && options.allow_remote_vdd_control);
        // A new service gets only the difference, so it needs no file.
        let mut pc = Pc::with(&[ShareClipboard(true)]);
        let _held = hold(&pc.dir.join("preferences.json"));
        pc.state = AppState::default();
        let _ = crate::storage::preferences(&pc.dir);
        assert_eq!(pc.press(UacControl(true)).unwrap_err(), OUT_OF_STEP);
        assert!(pc.look().allow_uac_control);
    }

    #[test]
    fn the_files_get_what_the_service_has_after_the_answer() {
        for (option, back) in [
            (ShareClipboard(true), ShareClipboard(false)),
            (Curtain(true), Curtain(false)),
            (AutoLock(false), AutoLock(true)),
        ] {
            let mut pc = Pc::with(&[back]);
            pc.answer = Answer::ComesBefore(back);
            assert_eq!(pc.press(option), Ok(back), "what is in force");
            let mut expected = pc.saved();
            back.set(&mut expected);
            assert_eq!(pc.saved(), expected, "{option:?}");
            assert_eq!(option.as_in(&pc.look().options()), back);
            // The same if the files had it already, so that the press changes nothing there.
            let mut pc = Pc::with(&[option]);
            pc.answer = Answer::ComesBefore(back);
            assert_eq!(pc.press(option), Ok(back));
            assert_eq!(option.as_in(&pc.saved()), back);
        }
        // The log says what is in force, and not what was asked for.
        let mut pc = Pc::with(&[AutoLock(false)]);
        pc.answer = Answer::ComesBefore(AutoLock(false));
        let done = pc.press(AutoLock(true)).unwrap();
        assert_eq!(security::option_detail(done), Some("autoLockDisabled"));
        // What nobody has asked for here is not given here either.
        let mut pc = Pc::with(&[Curtain(true)]);
        pc.answer = Answer::ComesBefore(Curtain(true));
        assert_eq!(pc.press(Curtain(false)), Ok(Curtain(true)));
        assert!(!pc.saved().allow_host_curtain);
        let soon = now_unix().unwrap() + 3_600;
        let mut pc = Pc::with(&[DisarmAt(Some(soon))]);
        pc.answer = Answer::ComesBefore(DisarmAt(None));
        pc.press(DisarmAt(Some(soon + 60))).unwrap();
        assert_eq!(pc.saved().host_disarm_at_unix, Some(soon));
    }

    #[test]
    fn a_stricter_value_is_kept_even_if_the_press_itself_failed() {
        for (option, back) in [
            (ShareClipboard(true), ShareClipboard(false)),
            (AutoLock(false), AutoLock(true)),
        ] {
            // The files have what is asked for already.
            let mut pc = Pc::with(&[option]);
            pc.answer = Answer::IsLostBefore(back);
            assert_eq!(pc.press(option).unwrap_err(), UNAVAILABLE);
            assert_eq!(option.as_in(&pc.saved()), back);
            // What is looser was not agreed to here.
            let mut pc = Pc::with(&[option]);
            pc.answer = Answer::IsLostBefore(option);
            assert_eq!(pc.press(back).unwrap_err(), UNAVAILABLE);
            assert_eq!(option.as_in(&pc.saved()), back);
        }
        // An older service does not tell, so nothing is given.
        let mut pc = Pc::with(&[ShareClipboard(false)]);
        (pc.old, pc.answer) = (true, Answer::IsLost);
        assert_eq!(pc.press(ShareClipboard(true)).unwrap_err(), UNAVAILABLE);
        assert!(!pc.saved().share_clipboard_to_viewer);
    }

    #[test]
    fn an_older_service_is_believed_about_what_it_does_tell() {
        for (option, back, stricter) in [
            (AutoLock(true), AutoLock(false), AutoLock(true)),
            (AutoLock(false), AutoLock(true), AutoLock(true)),
            (Curtain(true), Curtain(false), Curtain(false)),
        ] {
            let mut pc = Pc::with(&[back]);
            (pc.old, pc.answer) = (true, Answer::ComesBefore(back));
            assert_eq!(pc.press(option), Ok(back), "this is what the log names");
            assert_eq!(option.as_in(&pc.saved()), stricter);
            // Nor is a lost answer a failure if the field shows the change.
            pc.answer = Answer::IsLost;
            assert_eq!(pc.press(option), Ok(option));
            assert_eq!(option.as_in(&pc.saved()), option);
        }
        // It has no field for the others, so what was asked counts.
        let mut pc = Pc::with(&[ShareClipboard(false)]);
        (pc.old, pc.answer) = (true, Answer::ComesBefore(ShareClipboard(false)));
        assert_eq!(pc.press(ShareClipboard(true)), Ok(ShareClipboard(true)));
    }

    #[test]
    fn without_a_service_nothing_is_saved_before_the_app_has_asked() {
        // It ran when the user pressed, and has stopped since.
        let mut pc = Pc::with(&[Curtain(true), AutoLock(false)]);
        pc.look();
        pc.service = None;
        for option in [
            Curtain(false),
            AutoLock(true),
            DisarmAt(Some(4_000_000_000)),
        ] {
            let before = pc.saved();
            let refused = pc.press_if(option, |_| Err("refused".into()));
            assert_eq!(refused.unwrap_err(), "refused");
            assert_eq!(pc.saved(), before, "{option:?}");
        }
    }

    #[test]
    fn the_app_asks_for_the_proof_that_a_change_needs() {
        let mut pc = Pc::new();
        pc.service = None;
        for (option, expected) in [
            (ShareClipboard(false), SettingsOperation::Mutate),
            (ShareClipboard(true), SettingsOperation::Weaken),
            (RemoteDisplayControl(true), SettingsOperation::Weaken),
            (Curtain(true), SettingsOperation::Weaken),
            (Curtain(false), SettingsOperation::Mutate),
            (DisarmAt(Some(4_000_000_000)), SettingsOperation::Mutate),
            (DisarmAt(None), SettingsOperation::Weaken),
        ] {
            let mut asked = None;
            pc.press_if(option, |op| {
                asked = Some(op);
                Ok(())
            })
            .unwrap();
            assert_eq!(asked, Some(expected), "{option:?}");
        }
    }
}
