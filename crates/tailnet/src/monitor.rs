//! Watches the local Tailscale identity that a listener is bound to.
use super::*;
use std::{future::Future, time::Duration};
use tokio::time::{sleep, Instant};

const INTERVAL: Duration = Duration::from_secs(30);

/// Returns once the local identity no longer matches `expected`, or can no
/// longer be confirmed. A CLI that is merely slow is not a lost network, so
/// timeouts are ridden out until the last confirmation is too old to rely on.
pub async fn watch_local_status<T: PartialEq + Send + 'static>(
    expected: &T,
    parse: fn(&TailnetStatus) -> Result<T, String>,
) {
    watch(expected, || async move {
        tokio::task::spawn_blocking(move || {
            let status = CliTailscaleClient::new()
                .with_timeout(BACKGROUND_CLI_TIMEOUT)
                .verified_local_status()?;
            parse(&status).map_err(TailnetError::TailscaleUnavailable)
        })
        .await
        .unwrap_or_else(|e| Err(TailnetError::TailscaleUnavailable(e.to_string())))
    })
    .await
}

async fn watch<T: PartialEq, F: Future<Output = Result<T, TailnetError>>>(
    expected: &T,
    mut observe: impl FnMut() -> F,
) {
    let mut confirmed = Instant::now();
    loop {
        sleep(INTERVAL).await;
        for delay in [0u64, 1, 2, 5] {
            if delay != 0 {
                sleep(Duration::from_secs(delay)).await;
            }
            match observe().await {
                Ok(observed) if observed == *expected => {
                    confirmed = Instant::now();
                    break;
                }
                Ok(_) => return,
                Err(TailnetError::TailscaleTimeout) if confirmed.elapsed() < VERIFICATION_TTL => {}
                Err(TailnetError::TailscaleTimeout) => return,
                Err(_) if delay == 5 => return,
                Err(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[tokio::test(start_paused = true)]
    async fn slow_cli_keeps_the_listener_only_until_the_confirmation_is_stale() {
        let start = Instant::now();
        watch(&1, || ready(Err(TailnetError::TailscaleTimeout))).await;
        assert!(start.elapsed() >= VERIFICATION_TTL);
        assert!(start.elapsed() < VERIFICATION_TTL + INTERVAL + Duration::from_secs(8));
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_after_timeouts_renews_the_confirmation() {
        let start = Instant::now();
        let mut calls = 0;
        // One answer in every eight calls, far beyond a single TTL.
        watch(&1, || {
            calls += 1;
            ready(match calls {
                200.. => Ok(2),
                n if n % 8 == 0 => Ok(1),
                _ => Err(TailnetError::TailscaleTimeout),
            })
        })
        .await;
        assert_eq!(calls, 200);
        assert!(start.elapsed() > VERIFICATION_TTL * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_or_missing_identity_still_ends_the_watch_at_once() {
        let start = Instant::now();
        watch(&1, || ready(Ok(2))).await;
        assert_eq!(start.elapsed(), INTERVAL);

        let start = Instant::now();
        watch(&1, || {
            ready(Err::<i32, _>(TailnetError::TailscaleUnavailable(
                "stopped".into(),
            )))
        })
        .await;
        assert_eq!(start.elapsed(), INTERVAL + Duration::from_secs(8));
    }
}
