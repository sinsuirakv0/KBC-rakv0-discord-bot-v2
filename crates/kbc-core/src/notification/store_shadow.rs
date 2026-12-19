//! Read-only comparison with the existing Android notification baseline.

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, sleep};

use crate::services::HttpService;
use crate::storage::StorageService;
use crate::store_update::{StorePlatform, StoreVersionSource, compare_versions};

use super::wait_for_shutdown;

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(900);
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(300);

pub(super) async fn run(
    http: &Arc<HttpService>,
    storage: &StorageService,
    mut shutdown: watch::Receiver<bool>,
) {
    if std::env::var("BC_UPDATE_SHADOW").as_deref() == Ok("off") {
        return;
    }

    let mut source = StoreVersionSource::new(StorePlatform::Android, Arc::clone(http));
    let mut last_result = None;
    let mut last_logged = Instant::now();
    let mut delay = CHECK_INTERVAL;
    loop {
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => return,
            _ = sleep(delay) => {}
        }

        let result = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => return,
            result = sample(&mut source, storage) => result,
        };
        if last_result.as_ref() != Some(&result) || last_logged.elapsed() >= HEARTBEAT_INTERVAL {
            match &result {
                Ok((observed, baseline)) => eprintln!(
                    "bc-update-shadow platform=android result={} store={} legacy={}",
                    comparison(observed, baseline.as_deref()),
                    observed,
                    baseline.as_deref().unwrap_or("none"),
                ),
                Err(reason) => eprintln!("bc-update-shadow platform=android result={reason}"),
            }
            last_logged = Instant::now();
        }
        let changed = last_result.as_ref() != Some(&result);
        delay = if result.is_ok() || changed {
            CHECK_INTERVAL
        } else {
            (delay * 2).min(MAX_RETRY_INTERVAL)
        };
        last_result = Some(result);
    }
}

async fn sample(
    source: &mut StoreVersionSource,
    storage: &StorageService,
) -> Result<(String, Option<String>), &'static str> {
    let store = source.fetch().await.map_err(|_| "store-read-failed")?;
    let mut baseline = storage
        .store_version(StorePlatform::Android)
        .await
        .map_err(|_| "baseline-read-failed")?;

    if comparison(&store, baseline.as_deref()) == "store-ahead" {
        let confirmed = source.fetch().await.map_err(|_| "confirmation-failed")?;
        if confirmed != store {
            return Err("store-unconfirmed");
        }
        // The legacy notifier might have caught up during confirmation.
        baseline = storage
            .store_version(StorePlatform::Android)
            .await
            .map_err(|_| "baseline-read-failed")?;
    }
    Ok((store, baseline))
}

fn comparison(store: &str, baseline: Option<&str>) -> &'static str {
    let Some(baseline) = baseline else {
        return "no-baseline";
    };
    match compare_versions(store, baseline) {
        Some(Ordering::Equal) => "match",
        Some(Ordering::Greater) => "store-ahead",
        Some(Ordering::Less) => "store-behind",
        None => "invalid-version",
    }
}

#[cfg(test)]
mod tests {
    use super::comparison;

    #[test]
    fn compares_versions_without_treating_missing_baseline_as_new() {
        assert_eq!(comparison("16.1.0", None), "no-baseline");
        assert_eq!(comparison("16.1.0", Some("16.1.0")), "match");
        assert_eq!(comparison("16.10.0", Some("16.9.0")), "store-ahead");
        assert_eq!(comparison("16.1.0", Some("16.1.1")), "store-behind");
        assert_eq!(comparison("16.1.0", Some("unknown")), "invalid-version");
    }
}
