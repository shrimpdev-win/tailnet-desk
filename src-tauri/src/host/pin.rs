//! Changing the unattended PIN of the in-app host.

use super::*;
use tailnet_desk_tailnet::PinCredential;

/// Set (`derive` is `Some`) or remove the unattended PIN.
///
/// Nothing changes until the new PIN is ready: a refused one leaves the old PIN,
/// the remembered devices and any sign-in under way as they were.
///
/// `request` is from `request_pin`, taken when the user asked: a later request wins,
/// however long this one took to get here.
pub(crate) async fn change<D>(
    state: &AppState,
    request: u64,
    store: impl FnOnce() -> R<HostStore> + Send + 'static,
    derive: Option<D>,
) -> R<HostConfigDto>
where
    D: FnOnce() -> R<(Scope, PinCredential)> + Send + 'static,
{
    state.check_pin_request(request, None)?;
    let prepared = match derive {
        Some(derive) => {
            let permit = state
                .pin_gate
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "PIN worker unavailable")?;
            state.check_pin_request(request, None)?;
            let prepared = blocking(move || {
                let _permit = permit;
                derive()
            })
            .await?;
            Some(prepared)
        }
        None => None,
    };
    let state = state.clone();
    blocking(move || {
        // The same order as `request_local`: this gate, then the store's lock.
        let _transition = state
            .device_reset_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.check_pin_request(request, prepared.as_ref().map(|(scope, _)| scope))?;
        state.settings_access.invalidate_leases();
        let _devices = store()?
            .invalidate_device_grants()
            .map_err(|_| "[td:auth.rememberUnavailable] Device access unavailable")?;
        let g = state.begin_pin(prepared.is_some())?;
        let mut inner = state.lock()?;
        match prepared {
            Some((scope, credential)) => inner.commit_pin(g, scope, credential),
            None => Ok(inner.config()),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    type Derived = R<(Scope, PinCredential)>;

    fn scope() -> Scope {
        Scope {
            ip: "100.64.0.1".parse().unwrap(),
            network: "net".into(),
            self_peer_id: Some("self".into()),
            name: "self".into(),
        }
    }

    fn derived(pin: &str) -> Derived {
        Ok((
            scope(),
            PinCredential::from_pin(pin).map_err(|_| "Invalid PIN")?,
        ))
    }

    /// A store that remembers devices, and the file that holds their grants.
    fn remembering() -> (HostStore, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("tnd-pin-change-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        (store, dir)
    }

    fn grants(dir: &std::path::Path) -> Vec<u8> {
        std::fs::read(dir.join("remembered-host.bin")).unwrap()
    }

    async fn set(state: &AppState, store: &HostStore, pin: &'static str) -> R<HostConfigDto> {
        let store = store.clone();
        let request = state.request_pin()?;
        change(
            state,
            request,
            move || Ok(store),
            Some(move || derived(pin)),
        )
        .await
    }

    async fn clear(state: &AppState, store: &HostStore) -> R<HostConfigDto> {
        let store = store.clone();
        let request = state.request_pin()?;
        change(state, request, move || Ok(store), None::<fn() -> Derived>).await
    }

    #[tokio::test]
    async fn a_refused_pin_changes_nothing() {
        let state = AppState::default();
        let (store, dir) = remembering();
        assert!(
            set(&state, &store, "806413")
                .await
                .unwrap()
                .unattended_pin_configured
        );
        let before = grants(&dir);
        let observed = state.lock().unwrap().pin_generation;
        assert_eq!(
            set(&state, &store, "111111").await.err().unwrap(),
            "Invalid PIN"
        );
        assert_eq!(grants(&dir), before, "remembered devices were erased");
        // Sign-ins under way must not be thrown out either.
        assert_eq!(state.lock().unwrap().pin_generation, observed);
        assert!(state.lock().unwrap().config().unattended_pin_configured);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_accepted_pin_and_a_removal_retire_remembered_devices() {
        let state = AppState::default();
        let (store, dir) = remembering();
        let first = grants(&dir);
        set(&state, &store, "806413").await.unwrap();
        let second = grants(&dir);
        assert_ne!(first, second);
        assert!(
            !clear(&state, &store)
                .await
                .unwrap()
                .unattended_pin_configured
        );
        assert_ne!(second, grants(&dir));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_request_that_was_held_up_does_not_undo_a_later_removal() {
        let state = AppState::default();
        let (store, dir) = remembering();
        // Asked for first, but its permission check ends after the removal.
        let held_up = state.request_pin().unwrap();
        clear(&state, &store).await.unwrap();
        let after_removal = grants(&dir);
        let late = change(
            &state,
            held_up,
            {
                let store = store.clone();
                move || Ok(store)
            },
            Some(|| derived("806413")),
        );
        assert_eq!(late.await.err().unwrap(), "PIN request superseded");
        assert!(!state.lock().unwrap().config().unattended_pin_configured);
        assert_eq!(grants(&dir), after_removal);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_later_removal_wins_over_a_pin_still_being_prepared() {
        let state = AppState::default();
        let (store, dir) = remembering();
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let slow = {
            let (state, store) = (state.clone(), store.clone());
            tokio::spawn(async move {
                change(
                    &state,
                    state.request_pin()?,
                    move || Ok(store),
                    Some(move || {
                        started_tx.send(()).unwrap();
                        wait.recv().unwrap();
                        derived("806413")
                    }),
                )
                .await
            })
        };
        started.await.unwrap();
        clear(&state, &store).await.unwrap();
        let after_removal = grants(&dir);
        release.send(()).unwrap();
        assert_eq!(slow.await.unwrap().err().unwrap(), "PIN request superseded");
        assert!(!state.lock().unwrap().config().unattended_pin_configured);
        assert_eq!(grants(&dir), after_removal);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
