//! 外部更新を永続化し、Discord Actionの結果まで追跡する通知Runtime。

mod jp_pipeline;
mod store_shadow;

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, FixedOffset, SecondsFormat, Timelike, Utc};
use kbc_protocol::{
    ActionId, ActionOutcome, CoreAction, CoreActionData, PROTOCOL_VERSION, RequestId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::commands::bc_update::BcUpdateMonitor;
use crate::commands::skd::data_source::{ScheduleType, SkdDataSource};
use crate::commands::skd::with_related_sites;
use crate::services::HttpService;
use crate::storage::{NotificationCategory, StorageError, StorageService, Subscription};
use crate::store_update::{
    StorePlatform, StoreVersionSource, asset_version_code, compare_versions, published_jp_version,
    valid_version,
};

const MAX_CONCURRENT_REQUESTS: usize = 4;
const MAX_DETAIL_MESSAGES: usize = 128;
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const STORE_POLL_INTERVAL: Duration = Duration::from_secs(5);
const ANDROID_POLL_INTERVAL: Duration = Duration::from_secs(30);
const STORE_ERROR_BACKOFF: [Duration; 3] = [
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum DetectionPhase {
    Detected,
    Types,
    Ready,
}

impl DetectionPhase {
    fn label(self) -> &'static str {
        match self {
            Self::Detected => "detected",
            Self::Types => "types",
            Self::Ready => "ready",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleFile {
    path: String,
    hash: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleSource {
    before_ref: String,
    after_ref: String,
    files: HashMap<ScheduleType, ScheduleFile>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoreUpdate {
    previous_version: String,
    version: String,
}

#[derive(Clone)]
struct AndroidDelivery {
    event: DetectionEvent,
    reset_fast: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DetectionEvent {
    version: u8,
    pub(crate) event_id: String,
    pub(crate) category: NotificationCategory,
    phase: DetectionPhase,
    detected_at: String,
    types: Vec<ScheduleType>,
    source: Option<ScheduleSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store_update: Option<StoreUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    abyss_border: Option<crate::commands::abyss_model::Feed>,
}

impl DetectionEvent {
    fn store_update(platform: StorePlatform, previous_version: &str, version: &str) -> Self {
        let category = match platform {
            StorePlatform::Android => NotificationCategory::UpdateAndroid,
            StorePlatform::Ios => NotificationCategory::UpdateIos,
        };
        Self {
            version: 1,
            event_id: format!(
                "store-version:{}:{}",
                platform.key(),
                version.replace('.', "_")
            ),
            category,
            phase: DetectionPhase::Detected,
            detected_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            types: Vec::new(),
            source: None,
            store_update: Some(StoreUpdate {
                previous_version: previous_version.to_owned(),
                version: version.to_owned(),
            }),
            abyss_border: None,
        }
    }

    fn parse(value: Value) -> Result<Self, NotificationError> {
        let mut event: Self =
            serde_json::from_value(value).map_err(|_| NotificationError::new("invalid-event"))?;
        event
            .validate()
            .map_err(|_| NotificationError::new("invalid-event"))?;
        let timestamp = parse_timestamp(&event.detected_at)
            .map_err(|_| NotificationError::new("invalid-event"))?;
        event.detected_at = timestamp.to_rfc3339_opts(SecondsFormat::Millis, true);
        event.types = ScheduleType::ALL
            .into_iter()
            .filter(|data_type| event.types.contains(data_type))
            .collect();
        Ok(event)
    }

    fn validate(&self) -> Result<(), StorageError> {
        if self.version != 1 || !valid_event_id(&self.event_id) {
            return Err(StorageError::new("invalid-event"));
        }
        parse_timestamp(&self.detected_at)
            .map_err(|_| StorageError::new("invalid-event-timestamp"))?;
        if self.types.len() > ScheduleType::ALL.len()
            || self.types.iter().collect::<HashSet<_>>().len() != self.types.len()
        {
            return Err(StorageError::new("invalid-event-types"));
        }
        if self.category.border_region().is_none() && self.abyss_border.is_some() {
            return Err(StorageError::new("unexpected-abyss-border"));
        }
        if matches!(
            self.category,
            NotificationCategory::UpdateAndroid | NotificationCategory::UpdateIos
        ) {
            let Some(update) = &self.store_update else {
                return Err(StorageError::new("missing-store-update"));
            };
            if self.phase != DetectionPhase::Detected
                || !self.types.is_empty()
                || self.source.is_some()
                || !valid_version(&update.previous_version)
                || !valid_version(&update.version)
                || compare_versions(&update.version, &update.previous_version)
                    != Some(CmpOrdering::Greater)
            {
                return Err(StorageError::new("invalid-store-update"));
            }
            return Ok(());
        }
        if self.category.border_region().is_some() {
            if self.store_update.is_some()
                || self.phase != DetectionPhase::Detected
                || !self.types.is_empty()
                || self.source.is_some()
                || !self
                    .abyss_border
                    .as_ref()
                    .is_some_and(|feed| feed.valid(Utc::now().timestamp_millis()))
            {
                return Err(StorageError::new("invalid-abyss-border"));
            }
            return Ok(());
        }
        if self.store_update.is_some() {
            return Err(StorageError::new("unexpected-store-update"));
        }
        if self.category != NotificationCategory::Skd {
            if self.phase != DetectionPhase::Detected
                || !self.types.is_empty()
                || self.source.is_some()
            {
                return Err(StorageError::new("invalid-control-event"));
            }
            return Ok(());
        }
        if self.phase == DetectionPhase::Types && self.types.is_empty() {
            return Err(StorageError::new("missing-schedule-types"));
        }
        match (&self.phase, &self.source) {
            (DetectionPhase::Ready, Some(source)) => validate_source(source, &self.types),
            (DetectionPhase::Ready, None) => Err(StorageError::new("missing-schedule-source")),
            (_, None) => Ok(()),
            (_, Some(_)) => Err(StorageError::new("unexpected-schedule-source")),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum DeliveryStatus {
    Pending,
    Attempting,
    Sent,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeliveryPart {
    status: DeliveryStatus,
    attempt_id: Option<String>,
    message_id: Option<String>,
    content: Option<String>,
}

impl DeliveryPart {
    fn pending() -> Self {
        Self {
            status: DeliveryStatus::Pending,
            attempt_id: None,
            message_id: None,
            content: None,
        }
    }

    fn validate(&self) -> bool {
        self.attempt_id
            .as_ref()
            .is_none_or(|value| valid_uuid(value))
            && self
                .message_id
                .as_ref()
                .is_none_or(|value| valid_snowflake(value))
            && (self.status != DeliveryStatus::Sent || self.message_id.is_some())
    }
}

#[derive(Clone)]
struct CompletedFollowUp {
    index: usize,
    attempt_id: String,
    message_id: String,
    content: String,
}

struct FollowUpTarget {
    channel_id: String,
    contents: Vec<String>,
    completed: Option<CompletedFollowUp>,
    active: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeliveryRecord {
    channel_id: String,
    status: DeliveryStatus,
    attempt_id: Option<String>,
    message_id: Option<String>,
    content: Option<String>,
    follow_ups: Option<Vec<DeliveryPart>>,
}

impl DeliveryRecord {
    fn pending(channel_id: String) -> Self {
        Self {
            channel_id,
            status: DeliveryStatus::Pending,
            attempt_id: None,
            message_id: None,
            content: None,
            follow_ups: None,
        }
    }

    fn part(&self) -> DeliveryPart {
        DeliveryPart {
            status: self.status,
            attempt_id: self.attempt_id.clone(),
            message_id: self.message_id.clone(),
            content: self.content.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EventRecord {
    schema_version: u8,
    pub(crate) event: DetectionEvent,
    deliveries: Vec<DeliveryRecord>,
    detail_contents: Option<Vec<String>>,
}

impl EventRecord {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        if self.schema_version != 1 {
            return Err(StorageError::new("invalid-event-record"));
        }
        self.event.validate()?;
        let mut channels = HashSet::new();
        for delivery in &self.deliveries {
            if !valid_snowflake(&delivery.channel_id)
                || !channels.insert(delivery.channel_id.as_str())
                || !delivery.part().validate()
            {
                return Err(StorageError::new("invalid-delivery"));
            }
            if let Some(parts) = &delivery.follow_ups
                && (parts.len() != self.detail_contents.as_ref().map_or(0, Vec::len)
                    || parts.iter().any(|part| !part.validate()))
            {
                return Err(StorageError::new("invalid-delivery"));
            }
        }
        if let Some(contents) = &self.detail_contents
            && (contents.is_empty()
                || contents.len() > MAX_DETAIL_MESSAGES
                || contents
                    .iter()
                    .any(|content| content.encode_utf16().count() > 2_000))
        {
            return Err(StorageError::new("invalid-details"));
        }
        Ok(())
    }
}

pub(crate) struct NotificationService {
    storage: Arc<StorageService>,
    http: Arc<HttpService>,
    store_http: Arc<HttpService>,
    android: Arc<BcUpdateMonitor>,
    skd: SkdDataSource,
    action_sender: mpsc::Sender<CoreAction>,
    waiters: Mutex<HashMap<ActionId, oneshot::Sender<ActionOutcome>>>,
    request_permits: Arc<Semaphore>,
    delivery_lock: Mutex<()>,
    jp_pipeline_lock: Mutex<()>,
    action_sequence: AtomicU64,
    shutdown_receiver: watch::Receiver<bool>,
    store_monitor: Mutex<Option<JoinHandle<()>>>,
    border_source: Arc<crate::commands::abyssborder::BorderSource>,
}

impl NotificationService {
    pub(crate) fn new(
        storage: Arc<StorageService>,
        http: Arc<HttpService>,
        store_http: Arc<HttpService>,
        action_sender: mpsc::Sender<CoreAction>,
        shutdown_receiver: watch::Receiver<bool>,
    ) -> Self {
        Self {
            storage,
            http: Arc::clone(&http),
            store_http,
            android: Arc::new(BcUpdateMonitor::default()),
            skd: SkdDataSource::new(Arc::clone(&http)),
            border_source: Arc::new(crate::commands::abyssborder::BorderSource::new(http)),
            action_sender,
            waiters: Mutex::new(HashMap::new()),
            request_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
            delivery_lock: Mutex::new(()),
            jp_pipeline_lock: Mutex::new(()),
            action_sequence: AtomicU64::new(1),
            shutdown_receiver,
            store_monitor: Mutex::new(None),
        }
    }

    pub(crate) async fn prepare(self: &Arc<Self>) -> Result<(), NotificationError> {
        {
            let mut monitor = self.store_monitor.lock().await;
            if monitor.is_none() {
                let service = Arc::clone(self);
                *monitor = Some(tokio::spawn(async move {
                    service.run_store_monitors().await;
                }));
            }
        }
        if self.storage.is_configured() {
            self.storage.initialize().await.map_err(storage_failure)?;
        }
        Ok(())
    }

    pub(crate) fn border_source(&self) -> Arc<crate::commands::abyssborder::BorderSource> {
        Arc::clone(&self.border_source)
    }

    pub(crate) fn android_monitor(&self) -> Arc<BcUpdateMonitor> {
        Arc::clone(&self.android)
    }

    pub(crate) async fn shutdown(&self) -> Result<(), NotificationError> {
        let monitor = self.store_monitor.lock().await.take();
        if let Some(monitor) = monitor {
            monitor
                .await
                .map_err(|error| NotificationError::detail("worker-join", error))?;
        }
        Ok(())
    }

    pub(crate) async fn submit(&self, value: Value) -> Result<(), NotificationError> {
        let submitted_at = Instant::now();
        let event = DetectionEvent::parse(value)?;
        if event.category.border_region().is_some() {
            return Err(NotificationError::new("invalid-event"));
        }
        let event_id = event.event_id.clone();
        let category = event.category.label();
        let phase = event.phase.label();
        let _permit = Arc::clone(&self.request_permits)
            .try_acquire_owned()
            .map_err(|_| NotificationError::new("busy"))?;
        let queue_started_at = Instant::now();
        let _delivery = self.delivery_lock.lock().await;
        let queue_wait_ms = queue_started_at.elapsed().as_millis();
        if *self.shutdown_receiver.borrow() {
            return Err(NotificationError::new("unavailable"));
        }
        eprintln!(
            "Notification timing: event_id={event_id} category={category} phase={phase} stage=delivery-start queue_wait_ms={queue_wait_ms}"
        );
        let result = self.deliver(event).await;
        eprintln!(
            "Notification timing: event_id={event_id} category={category} phase={phase} stage=delivery-finish queue_wait_ms={queue_wait_ms} total_ms={} result={}",
            submitted_at.elapsed().as_millis(),
            notification_result_label(&result)
        );
        result
    }

    pub(crate) async fn handle_action_result(
        &self,
        action_id: &ActionId,
        outcome: &ActionOutcome,
    ) -> bool {
        let waiter = self.waiters.lock().await.remove(action_id);
        if let Some(waiter) = waiter {
            let _ = waiter.send(outcome.clone());
            true
        } else {
            false
        }
    }

    async fn run_store_monitors(&self) {
        let (confirmed, delivery) = watch::channel(None);
        let pipeline = confirmed.subscribe();
        tokio::join!(
            self.run_android_monitor(confirmed),
            self.run_jp_production_pipeline(pipeline),
            self.run_jp_test_pipeline(),
            async {
                if self.storage.is_configured() {
                    tokio::join!(
                        self.run_android_delivery(delivery),
                        self.run_store_monitor(StorePlatform::Ios),
                        self.run_abyss_border(),
                        store_shadow::run(
                            &self.http,
                            &self.storage,
                            self.shutdown_receiver.clone()
                        ),
                    );
                }
            },
        );
    }

    // 共有JSONを読み取り、1時間単位の既存通知レコードで配送を重複排除する。
    async fn run_abyss_border(&self) {
        use crate::commands::abyss_model::{Region, hourly_slot, source_url, until_next_hour};
        let mut shutdown = self.shutdown_receiver.clone();
        let mut last_hour = -1;
        loop {
            let slot = hourly_slot(Utc::now().timestamp_millis());
            if let Some(hour) = slot
                .filter(|hour| *hour != last_hour)
                .filter(|_| source_url().is_some())
            {
                last_hour = hour;
                let result = async {
                    let subscriptions = self
                        .storage
                        .subscriptions()
                        .await
                        .map_err(storage_failure)?;
                    let regions: Vec<_> = Region::ALL
                        .into_iter()
                        .filter(|region| {
                            subscriptions.iter().any(|sub| {
                                sub.category == NotificationCategory::for_region(*region)
                            })
                        })
                        .collect();
                    if regions.is_empty() {
                        return Ok(());
                    }
                    let feeds = self
                        .border_source
                        .get_hourly()
                        .await
                        .map_err(|_| NotificationError::new("abyss-border-source"))?;
                    for region in regions {
                        if hourly_slot(Utc::now().timestamp_millis()) != Some(hour) {
                            break;
                        }
                        let state = feeds.state(region);
                        // 開催期間外・未計測は登録を残して次の公開を待つ。
                        let Some(feed) = state.snapshot.as_ref().filter(|_| state.active) else {
                            continue;
                        };
                        let event = DetectionEvent {
                            version: 1,
                            event_id: format!(
                                "abyss-border:{}:{}:{hour}",
                                region.key(),
                                feed.ranking_id
                            ),
                            category: NotificationCategory::for_region(region),
                            phase: DetectionPhase::Detected,
                            detected_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                            types: Vec::new(),
                            source: None,
                            store_update: None,
                            abyss_border: Some(feed.clone()),
                        };
                        let delivered = {
                            let _delivery = self.delivery_lock.lock().await;
                            self.deliver(event).await
                        };
                        match delivered {
                            Ok(()) => {}
                            Err(error) => {
                                eprintln!("Abyss border {} notification: {error}", region.key())
                            }
                        }
                    }
                    Ok::<(), NotificationError>(())
                };
                if let Err(error) = tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown) => return,
                    value = result => value,
                } {
                    eprintln!("Abyss border notification: {error}");
                }
            }
            tokio::select! {
                _ = sleep(Duration::from_millis(until_next_hour(Utc::now().timestamp_millis()))) => {},
                _ = wait_for_shutdown(&mut shutdown) => return,
            }
        }
    }

    async fn run_android_monitor(&self, confirmed: watch::Sender<Option<AndroidDelivery>>) {
        let mut source =
            StoreVersionSource::new(StorePlatform::Android, Arc::clone(&self.store_http));
        let mut known = None;
        if self.storage.is_configured() {
            if let Err(error) = self.android.restore_mode(&self.storage).await {
                eprintln!("JP監視モードの復元に失敗: {}", error.code());
            }
            known = self
                .storage
                .store_version(StorePlatform::Android)
                .await
                .ok()
                .flatten();
        }
        let mut change = self.android.fast.subscribe();
        let mut shutdown = self.shutdown_receiver.clone();
        let mut delay = Duration::ZERO;
        let mut failures = 0_usize;
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                _ = change.changed() => {},
                _ = sleep(delay) => {},
            }
            let started = Instant::now();
            let result = tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                result = self.observe_android(&mut source, &mut known) => result,
            };
            let mut backoff = Duration::ZERO;
            match result {
                Ok((version, previous)) => {
                    failures = 0;
                    self.android.observe(Ok(&version));
                    if let Some(previous) = previous {
                        let reset_fast = self.android.fast.send_if_modified(std::mem::take);
                        change.borrow_and_update();
                        confirmed.send_replace(Some(AndroidDelivery {
                            event: DetectionEvent::store_update(
                                StorePlatform::Android,
                                &previous,
                                &version,
                            ),
                            reset_fast,
                        }));
                    }
                }
                Err(message) => {
                    self.android.observe(Err(message));
                    backoff = STORE_ERROR_BACKOFF[failures.min(STORE_ERROR_BACKOFF.len() - 1)];
                    failures = failures.saturating_add(1);
                }
            }
            let interval = if *change.borrow() {
                STORE_POLL_INTERVAL
            } else {
                ANDROID_POLL_INTERVAL
            };
            delay = if backoff.is_zero() {
                interval.checked_sub(started.elapsed()).unwrap_or(interval)
            } else {
                backoff.max(interval)
            };
        }
    }

    async fn observe_android(
        &self,
        source: &mut StoreVersionSource,
        known: &mut Option<String>,
    ) -> Result<(String, Option<String>), &'static str> {
        if known.is_none() {
            *known = Some(published_jp_version(&self.store_http).await?);
        }
        let version = source
            .fetch()
            .await
            .map_err(|_| "Google Playの版の取得に失敗しました")?;
        match known
            .as_deref()
            .and_then(|previous| compare_versions(&version, previous))
        {
            Some(CmpOrdering::Equal) => return Ok((version, None)),
            Some(CmpOrdering::Greater) => {}
            _ => return Err("Google Playの版が確認済みの版より古いため再照会します"),
        }
        let confirmation = source
            .fetch()
            .await
            .map_err(|_| "Google Playの再照会に失敗しました")?;
        if confirmation != version {
            return Err("Google Playの再照会で同じ版を確認できませんでした");
        }
        let previous = known.replace(version.clone());
        Ok((version, previous))
    }

    async fn run_android_delivery(&self, mut delivery: watch::Receiver<Option<AndroidDelivery>>) {
        let mut shutdown = self.shutdown_receiver.clone();
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                changed = delivery.changed() => if changed.is_err() { return; },
            }
            loop {
                let Some(AndroidDelivery { event, reset_fast }) =
                    delivery.borrow_and_update().clone()
                else {
                    break;
                };
                let version = event
                    .store_update
                    .as_ref()
                    .expect("Android update")
                    .version
                    .clone();
                let operation = async {
                    let saved = if reset_fast {
                        self.android.save_normal(&self.storage).await
                    } else {
                        Ok(())
                    };
                    let _delivery = self.delivery_lock.lock().await;
                    self.deliver(event).await?;
                    self.storage
                        .set_store_version(StorePlatform::Android, &version)
                        .await
                        .map_err(storage_failure)?;
                    saved.map_err(storage_failure)
                };
                let result = tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown) => return,
                    result = operation => result,
                };
                match result {
                    Ok(()) => break,
                    Err(error) => eprintln!("JP版の更新通知に失敗: {error}"),
                }
                tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown) => return,
                    _ = sleep(ANDROID_POLL_INTERVAL) => {},
                    changed = delivery.changed() => if changed.is_err() { return; },
                }
            }
        }
    }

    async fn run_store_monitor(&self, platform: StorePlatform) {
        let mut source = StoreVersionSource::new(platform, Arc::clone(&self.http));
        let mut failures = 0_usize;
        loop {
            if *self.shutdown_receiver.borrow() {
                return;
            }
            let delay = match self.poll_store_version(platform, &mut source).await {
                Ok(()) => {
                    failures = 0;
                    STORE_POLL_INTERVAL
                }
                Err(error) => {
                    eprintln!("{} version monitor failed: {error}", platform.label());
                    let delay = STORE_ERROR_BACKOFF
                        [failures.min(STORE_ERROR_BACKOFF.len().saturating_sub(1))];
                    failures = failures.saturating_add(1);
                    delay
                }
            };
            let mut shutdown = self.shutdown_receiver.clone();
            tokio::select! {
                _ = sleep(delay) => {}
                _ = wait_for_shutdown(&mut shutdown) => return,
            }
        }
    }

    async fn poll_store_version(
        &self,
        platform: StorePlatform,
        source: &mut StoreVersionSource,
    ) -> Result<(), NotificationError> {
        let category = match platform {
            StorePlatform::Android => NotificationCategory::UpdateAndroid,
            StorePlatform::Ios => NotificationCategory::UpdateIos,
        };
        let subscriptions = self
            .storage
            .subscriptions()
            .await
            .map_err(storage_failure)?;
        if !subscriptions
            .iter()
            .any(|subscription| subscription.category == category)
        {
            return Ok(());
        }
        let version = source
            .fetch()
            .await
            .map_err(|error| NotificationError::detail("store-request", error))?;
        let Some(previous_version) = self
            .storage
            .store_version(platform)
            .await
            .map_err(storage_failure)?
        else {
            self.storage
                .set_store_version(platform, &version)
                .await
                .map_err(storage_failure)?;
            eprintln!(
                "{} version baseline initialized: {version}",
                platform.label()
            );
            return Ok(());
        };
        match compare_versions(&version, &previous_version) {
            Some(CmpOrdering::Equal) => return Ok(()),
            Some(CmpOrdering::Less) | None => {
                return Err(NotificationError::new("store-version-regressed"));
            }
            Some(CmpOrdering::Greater) => {}
        }
        let confirmed_version = source
            .fetch()
            .await
            .map_err(|error| NotificationError::detail("store-confirmation", error))?;
        if confirmed_version != version {
            return Err(NotificationError::new("store-version-unconfirmed"));
        }
        let event = DetectionEvent::store_update(platform, &previous_version, &version);
        let _delivery = self.delivery_lock.lock().await;
        if *self.shutdown_receiver.borrow() {
            return Err(NotificationError::new("unavailable"));
        }
        self.deliver(event).await?;
        self.storage
            .set_store_version(platform, &version)
            .await
            .map_err(storage_failure)?;
        eprintln!(
            "{} version update delivered: {previous_version} -> {version}",
            platform.label()
        );
        Ok(())
    }

    async fn deliver(&self, event: DetectionEvent) -> Result<(), NotificationError> {
        let delivery_started_at = Instant::now();
        let event_id = event.event_id.clone();
        let category = event.category.label();
        let phase = event.phase.label();
        let storage_started_at = Instant::now();
        let mut subscriptions = self
            .storage
            .subscriptions()
            .await
            .map_err(storage_failure)?;
        if event.category == NotificationCategory::UpdateAndroid {
            for subscription in self
                .storage
                .bc_update_subscriptions()
                .await
                .map_err(storage_failure)?
            {
                if !subscriptions.iter().any(|existing| {
                    existing.channel_id == subscription.channel_id
                        && existing.category == subscription.category
                }) {
                    subscriptions.push(subscription);
                }
            }
        }
        let record = self
            .storage
            .update_notification(&event_id, |current| {
                merge_event(current, event.clone(), &subscriptions)
            })
            .await
            .map_err(storage_failure)?;
        eprintln!(
            "Notification timing: event_id={event_id} category={category} phase={phase} stage=record-ready duration_ms={} subscriptions={}",
            storage_started_at.elapsed().as_millis(),
            subscriptions.len()
        );
        let active_channels = subscriptions
            .iter()
            .filter(|subscription| subscription.category == record.event.category)
            .map(|subscription| subscription.channel_id.clone())
            .collect::<HashSet<_>>();
        let channels = record
            .deliveries
            .iter()
            .filter(|delivery| active_channels.contains(&delivery.channel_id))
            .map(|delivery| delivery.channel_id.clone())
            .collect::<Vec<_>>();
        let content = format_detection(&record.event, true)?;
        let initial_content = format_detection(&record.event, false)?;
        let mut failed = false;
        let mut reconciliation = false;
        for (channel_index, channel_id) in channels.iter().enumerate() {
            if event_id.starts_with("abyss-border:")
                && !crate::commands::abyss_model::event_in_slot(
                    &event_id,
                    Utc::now().timestamp_millis(),
                )
            {
                break;
            }
            let role_ids = subscriptions
                .iter()
                .find(|subscription| {
                    subscription.category == record.event.category
                        && subscription.channel_id == *channel_id
                })
                .map(|subscription| subscription.role_ids.as_slice())
                .unwrap_or_default();
            let channel_initial_content = with_role_mentions(&initial_content, role_ids);
            let channel_content = with_role_mentions(&content, role_ids);
            let primary_started_at = Instant::now();
            match self
                .deliver_primary(
                    &event_id,
                    channel_id,
                    &channel_initial_content,
                    &channel_content,
                    role_ids,
                )
                .await
            {
                Ok(()) => {}
                Err(DeliveryFailure::Failed) => failed = true,
                Err(DeliveryFailure::Reconciliation) => reconciliation = true,
            }
            eprintln!(
                "Notification timing: event_id={event_id} stage=primary-finish channel_index={} channel_id={} duration_ms={}",
                channel_index + 1,
                channel_id,
                primary_started_at.elapsed().as_millis()
            );
        }
        if record.event.source.is_some() && !channels.is_empty() {
            let details_started_at = Instant::now();
            let details = match self.details(&event_id).await {
                Ok(details) => details,
                Err(error) => {
                    eprintln!("Schedule notification details failed: {error}");
                    failed = true;
                    Vec::new()
                }
            };
            eprintln!(
                "Notification timing: event_id={event_id} stage=details-ready duration_ms={} detail_count={}",
                details_started_at.elapsed().as_millis(),
                details.len()
            );
            let mut targets = Vec::new();
            for (channel_index, channel_id) in channels.iter().enumerate() {
                let related_urls = match subscriptions.iter().find(|subscription| {
                    subscription.category == record.event.category
                        && subscription.channel_id == *channel_id
                }) {
                    Some(subscription) => {
                        match self.storage.skd_related_urls(&subscription.guild_id).await {
                            Ok(urls) => urls,
                            Err(error) => {
                                eprintln!("Related site settings load failed: {error}");
                                failed = true;
                                continue;
                            }
                        }
                    }
                    None => Vec::new(),
                };
                let can_send_details = self
                    .load_record(&event_id)
                    .await
                    .ok()
                    .and_then(|record| find_delivery(&record, channel_id).ok().cloned())
                    .is_some_and(|delivery| delivery.message_id.is_some());
                if !can_send_details {
                    eprintln!(
                        "Notification timing: event_id={event_id} stage=detail-target-skipped channel_index={} channel_id={} reason=primary-unavailable",
                        channel_index + 1,
                        channel_id
                    );
                    continue;
                }
                let mut contents = Vec::with_capacity(details.len());
                let mut valid = true;
                for detail in &details {
                    let Some(detail) = with_related_sites(detail, &related_urls) else {
                        eprintln!("Related site message exceeded the Discord content limit");
                        failed = true;
                        valid = false;
                        break;
                    };
                    contents.push(detail);
                }
                if valid {
                    targets.push(FollowUpTarget {
                        channel_id: channel_id.clone(),
                        contents,
                        completed: None,
                        active: true,
                    });
                }
            }
            let dispatch_started_at = Instant::now();
            for index in 0..details.len() {
                for target in &mut targets {
                    if !target.active {
                        continue;
                    }
                    let previous = target.completed.clone();
                    match self
                        .deliver_follow_up_step(
                            &event_id,
                            &target.channel_id,
                            index,
                            details.len(),
                            &target.contents[index],
                            previous.as_ref(),
                        )
                        .await
                    {
                        Ok(completed) => target.completed = completed,
                        Err(error) => {
                            if let Some(completed) = previous.as_ref()
                                && self
                                    .complete_follow_up(&event_id, &target.channel_id, completed)
                                    .await
                                    .is_err()
                            {
                                failed = true;
                            }
                            target.completed = None;
                            target.active = false;
                            match error {
                                DeliveryFailure::Failed => failed = true,
                                DeliveryFailure::Reconciliation => reconciliation = true,
                            }
                        }
                    }
                }
            }
            for target in &mut targets {
                let Some(completed) = target.completed.take() else {
                    continue;
                };
                match self
                    .complete_follow_up(&event_id, &target.channel_id, &completed)
                    .await
                {
                    Ok(()) => {}
                    Err(DeliveryFailure::Failed) => failed = true,
                    Err(DeliveryFailure::Reconciliation) => reconciliation = true,
                }
            }
            eprintln!(
                "Notification timing: event_id={event_id} stage=details-finish duration_ms={} detail_count={} target_count={}",
                dispatch_started_at.elapsed().as_millis(),
                details.len(),
                targets.len()
            );
        }
        let result = if failed {
            Err(NotificationError::new("delivery-failed"))
        } else if reconciliation {
            Err(NotificationError::new("reconciliation-required"))
        } else {
            Ok(())
        };
        eprintln!(
            "Notification timing: event_id={event_id} category={category} phase={phase} stage=deliver-complete duration_ms={} channels={} result={}",
            delivery_started_at.elapsed().as_millis(),
            channels.len(),
            notification_result_label(&result)
        );
        result
    }

    async fn deliver_primary(
        &self,
        event_id: &str,
        channel_id: &str,
        initial_content: &str,
        final_content: &str,
        allowed_role_ids: &[String],
    ) -> Result<(), DeliveryFailure> {
        let primary_started_at = Instant::now();
        let load_started_at = Instant::now();
        let record = self.load_record(event_id).await?;
        let load_ms = load_started_at.elapsed().as_millis();
        let mut delivery = find_delivery(&record, channel_id)?.clone();
        if delivery.message_id.is_none() {
            if delivery.status == DeliveryStatus::Attempting {
                return Err(DeliveryFailure::Reconciliation);
            }
            let attempt_id = new_attempt_id().map_err(|_| DeliveryFailure::Failed)?;
            let attempt_started_at = Instant::now();
            self.storage
                .update_notification(event_id, |current| {
                    let mut record = required_record(current)?;
                    let delivery = find_delivery_mut(&mut record, channel_id)?;
                    if delivery.status != DeliveryStatus::Pending {
                        return Err(StorageError::new("delivery-already-updated"));
                    }
                    delivery.status = DeliveryStatus::Attempting;
                    delivery.attempt_id = Some(attempt_id);
                    Ok(record)
                })
                .await
                .map_err(|_| DeliveryFailure::Failed)?;
            let attempt_checkpoint_ms = attempt_started_at.elapsed().as_millis();
            let nonce = notification_nonce(&format!("{event_id}:{channel_id}"));
            let action_started_at = Instant::now();
            let outcome = self
                .perform_action(
                    event_id,
                    CoreActionData::SendNotification {
                        channel_id: channel_id.to_owned(),
                        content: initial_content.to_owned(),
                        nonce,
                        allowed_role_ids: allowed_role_ids.to_vec(),
                    },
                )
                .await
                .map_err(|_| DeliveryFailure::Failed)?;
            let action_ms = action_started_at.elapsed().as_millis();
            let Some(message_id) = successful_message_id(outcome) else {
                return Err(DeliveryFailure::Failed);
            };
            let sent_started_at = Instant::now();
            let updated = self
                .storage
                .update_notification(event_id, |current| {
                    let mut record = required_record(current)?;
                    let delivery = find_delivery_mut(&mut record, channel_id)?;
                    delivery.status = DeliveryStatus::Sent;
                    delivery.message_id = Some(message_id);
                    delivery.content = Some(initial_content.to_owned());
                    Ok(record)
                })
                .await
                .map_err(|_| DeliveryFailure::Failed)?;
            let sent_checkpoint_ms = sent_started_at.elapsed().as_millis();
            eprintln!(
                "Notification timing: event_id={event_id} stage=primary-sent channel_id={channel_id} load_ms={load_ms} attempt_checkpoint_ms={attempt_checkpoint_ms} action_ms={action_ms} sent_checkpoint_ms={sent_checkpoint_ms}"
            );
            delivery = find_delivery(&updated, channel_id)?.clone();
        }
        if delivery.content.as_deref() != Some(final_content) {
            let message_id = delivery
                .message_id
                .clone()
                .ok_or(DeliveryFailure::Reconciliation)?;
            let edit_started_at = Instant::now();
            let outcome = self
                .perform_action(
                    event_id,
                    CoreActionData::EditMessage {
                        channel_id: channel_id.to_owned(),
                        message_id,
                        content: final_content.to_owned(),
                    },
                )
                .await
                .map_err(|_| DeliveryFailure::Failed)?;
            let edit_action_ms = edit_started_at.elapsed().as_millis();
            if !matches!(outcome, ActionOutcome::Success { .. }) {
                return Err(DeliveryFailure::Failed);
            }
            let edit_checkpoint_started_at = Instant::now();
            self.storage
                .update_notification(event_id, |current| {
                    let mut record = required_record(current)?;
                    find_delivery_mut(&mut record, channel_id)?.content =
                        Some(final_content.to_owned());
                    Ok(record)
                })
                .await
                .map_err(|_| DeliveryFailure::Failed)?;
            eprintln!(
                "Notification timing: event_id={event_id} stage=primary-edited channel_id={channel_id} load_ms={load_ms} action_ms={edit_action_ms} checkpoint_ms={} duration_ms={}",
                edit_checkpoint_started_at.elapsed().as_millis(),
                primary_started_at.elapsed().as_millis()
            );
        }
        Ok(())
    }

    async fn details(&self, event_id: &str) -> Result<Vec<String>, NotificationError> {
        let details_started_at = Instant::now();
        let record = self.load_record(event_id).await.map_err(delivery_error)?;
        if let Some(contents) = record.detail_contents {
            eprintln!(
                "Notification timing: event_id={event_id} stage=details-cache-hit duration_ms={} detail_count={}",
                details_started_at.elapsed().as_millis(),
                contents.len()
            );
            return Ok(contents);
        }
        let source = record
            .event
            .source
            .as_ref()
            .ok_or_else(|| NotificationError::new("missing-schedule-source"))?;
        let detected_at = parse_timestamp(&record.event.detected_at)
            .map_err(|_| NotificationError::new("invalid-event"))?;
        let files = record
            .event
            .types
            .iter()
            .map(|data_type| {
                let file = source
                    .files
                    .get(data_type)
                    .ok_or_else(|| NotificationError::new("invalid-event"))?;
                Ok((*data_type, file.path.clone(), file.hash.clone()))
            })
            .collect::<Result<Vec<_>, NotificationError>>()?;
        let generation_started_at = Instant::now();
        let contents = self
            .skd
            .notification_details(&source.before_ref, &source.after_ref, &files, detected_at)
            .await
            .map_err(|error| NotificationError::detail("details-unavailable", error))?;
        let generation_ms = generation_started_at.elapsed().as_millis();
        let persist_started_at = Instant::now();
        let saved = self
            .storage
            .update_notification(event_id, |current| {
                let mut record = required_record(current)?;
                if record.detail_contents.is_none() {
                    record.detail_contents = Some(contents.clone());
                }
                Ok(record)
            })
            .await
            .map_err(storage_failure)?;
        let result = saved.detail_contents.unwrap_or(contents);
        eprintln!(
            "Notification timing: event_id={event_id} stage=details-generated generation_ms={generation_ms} persist_ms={} duration_ms={} detail_count={}",
            persist_started_at.elapsed().as_millis(),
            details_started_at.elapsed().as_millis(),
            result.len()
        );
        Ok(result)
    }

    async fn deliver_follow_up_step(
        &self,
        event_id: &str,
        channel_id: &str,
        index: usize,
        detail_count: usize,
        content: &str,
        previous: Option<&CompletedFollowUp>,
    ) -> Result<Option<CompletedFollowUp>, DeliveryFailure> {
        let step_started_at = Instant::now();
        let attempt_id = new_attempt_id().map_err(|_| DeliveryFailure::Failed)?;
        let checkpoint_started_at = Instant::now();
        let attempt_id_for_update = attempt_id.clone();
        let previous = previous.cloned();
        let record = self
            .storage
            .update_notification(event_id, |current| {
                let mut record = required_record(current)?;
                checkpoint_follow_up(
                    &mut record,
                    channel_id,
                    index,
                    detail_count,
                    &attempt_id_for_update,
                    previous.as_ref(),
                )?;
                Ok(record)
            })
            .await
            .map_err(|_| DeliveryFailure::Failed)?;
        let checkpoint_ms = checkpoint_started_at.elapsed().as_millis();
        let part = find_delivery(&record, channel_id)?
            .follow_ups
            .as_ref()
            .and_then(|parts| parts.get(index))
            .ok_or(DeliveryFailure::Failed)?
            .clone();
        if part.status == DeliveryStatus::Sent {
            eprintln!(
                "Notification timing: event_id={event_id} stage=detail-skip channel_id={channel_id} detail_index={} checkpoint_ms={checkpoint_ms} reason=already-sent",
                index + 1
            );
            return Ok(None);
        }
        if part.status != DeliveryStatus::Attempting
            || part.attempt_id.as_deref() != Some(attempt_id.as_str())
        {
            eprintln!(
                "Notification timing: event_id={event_id} stage=detail-stop channel_id={channel_id} detail_index={} checkpoint_ms={checkpoint_ms} reason=reconciliation",
                index + 1
            );
            return Err(DeliveryFailure::Reconciliation);
        }
        let action_started_at = Instant::now();
        let nonce = notification_nonce(&format!("{event_id}:{channel_id}:detail:{index}"));
        let outcome = self
            .perform_action(
                event_id,
                CoreActionData::SendNotification {
                    channel_id: channel_id.to_owned(),
                    content: content.to_owned(),
                    nonce,
                    allowed_role_ids: Vec::new(),
                },
            )
            .await
            .map_err(|_| DeliveryFailure::Failed)?;
        let action_ms = action_started_at.elapsed().as_millis();
        let Some(message_id) = successful_message_id(outcome) else {
            return Err(DeliveryFailure::Failed);
        };
        eprintln!(
            "Notification timing: event_id={event_id} stage=detail-sent channel_id={channel_id} detail_index={} checkpoint_ms={checkpoint_ms} action_ms={action_ms} duration_ms={}",
            index + 1,
            step_started_at.elapsed().as_millis()
        );
        Ok(Some(CompletedFollowUp {
            index,
            attempt_id,
            message_id,
            content: content.to_owned(),
        }))
    }

    async fn complete_follow_up(
        &self,
        event_id: &str,
        channel_id: &str,
        completed: &CompletedFollowUp,
    ) -> Result<(), DeliveryFailure> {
        let checkpoint_started_at = Instant::now();
        self.storage
            .update_notification(event_id, |current| {
                let mut record = required_record(current)?;
                apply_completed_follow_up(&mut record, channel_id, completed)?;
                Ok(record)
            })
            .await
            .map_err(|_| DeliveryFailure::Failed)?;
        eprintln!(
            "Notification timing: event_id={event_id} stage=detail-checkpoint channel_id={channel_id} detail_index={} duration_ms={}",
            completed.index + 1,
            checkpoint_started_at.elapsed().as_millis()
        );
        Ok(())
    }

    async fn load_record(&self, event_id: &str) -> Result<EventRecord, DeliveryFailure> {
        self.storage
            .update_notification(event_id, required_record)
            .await
            .map_err(|_| DeliveryFailure::Failed)
    }

    async fn perform_action(
        &self,
        event_id: &str,
        action: CoreActionData,
    ) -> Result<ActionOutcome, NotificationError> {
        if event_id.starts_with("abyss-border:")
            && !crate::commands::abyss_model::event_in_slot(event_id, Utc::now().timestamp_millis())
        {
            return Err(NotificationError::new("abyss-border-slot-expired"));
        }
        let sequence = self.action_sequence.fetch_add(1, Ordering::Relaxed);
        let action_id = ActionId::new(format!("notification:{sequence}"));
        let request_id = RequestId::new(format!("notification:{event_id}"));
        let (sender, receiver) = oneshot::channel();
        self.waiters.lock().await.insert(action_id.clone(), sender);
        let mut shutdown = self.shutdown_receiver.clone();
        let sent = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => false,
            result = self.action_sender.send(CoreAction {
                protocol_version: PROTOCOL_VERSION,
                action_id: action_id.clone(),
                request_id,
                action,
            })
            => result.is_ok(),
        };
        if !sent {
            self.waiters.lock().await.remove(&action_id);
            return Err(NotificationError::new("unavailable"));
        }
        let mut shutdown = self.shutdown_receiver.clone();
        let outcome = tokio::select! {
            result = timeout(ACTION_TIMEOUT, receiver) => result.ok().and_then(Result::ok),
            _ = wait_for_shutdown(&mut shutdown) => None,
        };
        self.waiters.lock().await.remove(&action_id);
        outcome.ok_or_else(|| NotificationError::new("action-result-unavailable"))
    }
}

fn merge_event(
    current: Option<EventRecord>,
    event: DetectionEvent,
    subscriptions: &[Subscription],
) -> Result<EventRecord, StorageError> {
    let Some(mut record) = current else {
        let mut channels = HashSet::new();
        let deliveries = subscriptions
            .iter()
            .filter(|subscription| subscription.category == event.category)
            .filter(|subscription| channels.insert(subscription.channel_id.as_str()))
            .map(|subscription| DeliveryRecord::pending(subscription.channel_id.clone()))
            .collect();
        return Ok(EventRecord {
            schema_version: 1,
            event,
            deliveries,
            detail_contents: None,
        });
    };
    if record.event.category != event.category {
        return Err(StorageError::new("event-category-mismatch"));
    }
    if record.event.store_update != event.store_update {
        return Err(StorageError::new("store-update-mismatch"));
    }
    if let Some(source) = event.source {
        if record
            .event
            .source
            .as_ref()
            .is_some_and(|current| current != &source)
        {
            return Err(StorageError::new("schedule-source-mismatch"));
        }
        record.event.source = Some(source);
        record.event.phase = DetectionPhase::Ready;
        record.event.types = event.types;
    } else {
        record.event.types = ScheduleType::ALL
            .into_iter()
            .filter(|data_type| {
                record.event.types.contains(data_type) || event.types.contains(data_type)
            })
            .collect();
    }
    Ok(record)
}

fn validate_source(source: &ScheduleSource, types: &[ScheduleType]) -> Result<(), StorageError> {
    if !valid_revision(&source.before_ref)
        || !valid_revision(&source.after_ref)
        || types.is_empty()
        || source.files.len() != types.len()
    {
        return Err(StorageError::new("invalid-schedule-source"));
    }
    for data_type in types {
        let Some(file) = source.files.get(data_type) else {
            return Err(StorageError::new("invalid-schedule-source"));
        };
        let prefix = format!("raw/{}_", data_type.label());
        let timestamp = file
            .path
            .strip_prefix(&prefix)
            .and_then(|value| value.strip_suffix(".tsv"));
        if timestamp.is_none_or(|value| {
            value.is_empty() || !value.chars().all(|character| character.is_ascii_digit())
        }) || file.hash.len() != 32
            || !file
                .hash
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        {
            return Err(StorageError::new("invalid-schedule-source"));
        }
    }
    Ok(())
}

fn required_record(current: Option<EventRecord>) -> Result<EventRecord, StorageError> {
    current.ok_or_else(|| StorageError::new("missing-event-record"))
}

fn find_delivery<'a>(
    record: &'a EventRecord,
    channel_id: &str,
) -> Result<&'a DeliveryRecord, DeliveryFailure> {
    record
        .deliveries
        .iter()
        .find(|delivery| delivery.channel_id == channel_id)
        .ok_or(DeliveryFailure::Failed)
}

fn find_delivery_mut<'a>(
    record: &'a mut EventRecord,
    channel_id: &str,
) -> Result<&'a mut DeliveryRecord, StorageError> {
    record
        .deliveries
        .iter_mut()
        .find(|delivery| delivery.channel_id == channel_id)
        .ok_or_else(|| StorageError::new("missing-delivery"))
}

fn find_follow_up_mut<'a>(
    record: &'a mut EventRecord,
    channel_id: &str,
    index: usize,
) -> Result<&'a mut DeliveryPart, StorageError> {
    find_delivery_mut(record, channel_id)?
        .follow_ups
        .as_mut()
        .and_then(|parts| parts.get_mut(index))
        .ok_or_else(|| StorageError::new("missing-follow-up"))
}

fn checkpoint_follow_up(
    record: &mut EventRecord,
    channel_id: &str,
    index: usize,
    detail_count: usize,
    attempt_id: &str,
    previous: Option<&CompletedFollowUp>,
) -> Result<(), StorageError> {
    let length = record
        .detail_contents
        .as_ref()
        .ok_or_else(|| StorageError::new("missing-details"))?
        .len();
    if length != detail_count {
        return Err(StorageError::new("detail-count-mismatch"));
    }
    find_delivery_mut(record, channel_id)?
        .follow_ups
        .get_or_insert_with(|| vec![DeliveryPart::pending(); length]);
    if let Some(previous) = previous {
        apply_completed_follow_up(record, channel_id, previous)?;
    }
    let part = find_follow_up_mut(record, channel_id, index)?;
    if part.status == DeliveryStatus::Pending {
        part.status = DeliveryStatus::Attempting;
        part.attempt_id = Some(attempt_id.to_owned());
    }
    Ok(())
}

fn apply_completed_follow_up(
    record: &mut EventRecord,
    channel_id: &str,
    completed: &CompletedFollowUp,
) -> Result<(), StorageError> {
    let part = find_follow_up_mut(record, channel_id, completed.index)?;
    if part.status == DeliveryStatus::Attempting
        && part.attempt_id.as_deref() == Some(completed.attempt_id.as_str())
    {
        part.status = DeliveryStatus::Sent;
        part.message_id = Some(completed.message_id.clone());
        part.content = Some(completed.content.clone());
    } else if part.status != DeliveryStatus::Sent {
        return Err(StorageError::new("follow-up-state-mismatch"));
    }
    Ok(())
}

fn format_detection(
    event: &DetectionEvent,
    include_types: bool,
) -> Result<String, NotificationError> {
    if let (Some(feed), Some(region)) = (&event.abyss_border, event.category.border_region()) {
        return Ok(feed.format(region, feed.current.observed_at_ms));
    }
    let detected_at = format_detected_at(&event.detected_at)?;
    if let Some(update) = &event.store_update {
        let platform = match event.category {
            NotificationCategory::UpdateAndroid => StorePlatform::Android,
            NotificationCategory::UpdateIos => StorePlatform::Ios,
            _ => return Err(NotificationError::new("invalid-event")),
        };
        let version = asset_version_code(&update.version)
            .ok_or_else(|| NotificationError::new("invalid-event"))?;
        let compare = asset_version_code(&update.previous_version)
            .ok_or_else(|| NotificationError::new("invalid-event"))?;
        return Ok(format!(
            "NEW Version\n{} Ver.{}\n検知時刻: {detected_at}\nKBC\nhttps://kbc-rakv0.vercel.app/pages/asset-explorer/?dataset=Local&version={version}&compare={compare}&view=diff&layout=grid&offset=200\n{}\n{}\n※反映まで少し時間がかかります",
            platform.key(),
            update.version,
            platform.store_name(),
            platform.store_url()
        ));
    }
    let title = match event.category {
        NotificationCategory::Skd => "**スケジュール更新**",
        NotificationCategory::Ad => "adの更新を検知",
        NotificationCategory::Notice => "popup_noticeの更新を検知",
        NotificationCategory::UpdateAndroid
        | NotificationCategory::UpdateIos
        | NotificationCategory::AbyssBorder
        | NotificationCategory::AbyssBorderEn
        | NotificationCategory::AbyssBorderKr
        | NotificationCategory::AbyssBorderTw => {
            return Err(NotificationError::new("invalid-event"));
        }
    };
    let mut lines = vec![title.to_owned(), format!("検知時刻: {detected_at}")];
    if event.category == NotificationCategory::Skd && include_types && !event.types.is_empty() {
        lines.push(format!(
            "種類: {}",
            event
                .types
                .iter()
                .map(|data_type| data_type.label())
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    Ok(lines.join("\n"))
}

fn format_detected_at(value: &str) -> Result<String, NotificationError> {
    let timezone = FixedOffset::east_opt(9 * 60 * 60).expect("JST offset is valid");
    let date = parse_timestamp(value)
        .map_err(|_| NotificationError::new("invalid-event"))?
        .with_timezone(&timezone);
    let weekday =
        ["日", "月", "火", "水", "木", "金", "土"][date.weekday().num_days_from_sunday() as usize];
    Ok(format!(
        "{:04}/{:02}/{:02}({weekday}) {:02}:{:02}:{:02}",
        date.year(),
        date.month(),
        date.day(),
        date.hour(),
        date.minute(),
        date.second()
    ))
}

fn with_role_mentions(content: &str, role_ids: &[String]) -> String {
    if role_ids.is_empty() {
        return content.to_owned();
    }
    format!(
        "{}\n{content}",
        role_ids
            .iter()
            .map(|role_id| format!("<@&{role_id}>"))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

fn successful_message_id(outcome: ActionOutcome) -> Option<String> {
    match outcome {
        ActionOutcome::Success {
            message_id: Some(message_id),
        } if valid_snowflake(&message_id) => Some(message_id),
        _ => None,
    }
}

fn notification_nonce(value: &str) -> String {
    hex_encode(&Sha256::digest(value.as_bytes()))[..24].to_owned()
}

fn new_attempt_id() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let value = hex_encode(&bytes);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &value[0..8],
        &value[8..12],
        &value[12..16],
        &value[16..20],
        &value[20..32]
    ))
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.chars().enumerate().all(|(index, character)| {
            if [8, 13, 18, 23].contains(&index) {
                character == '-'
            } else {
                character.is_ascii_hexdigit()
            }
        })
}

fn valid_snowflake(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|character| character.is_ascii_digit())
}

fn valid_event_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || ":_-".contains(character))
}

fn valid_revision(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|character| character.is_ascii_hexdigit())
}

fn parse_timestamp(value: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
    DateTime::parse_from_rfc3339(value).map(|date| date.with_timezone(&Utc))
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn storage_failure(error: StorageError) -> NotificationError {
    NotificationError::detail("delivery-failed", error)
}

fn notification_result_label(result: &Result<(), NotificationError>) -> &'static str {
    match result {
        Ok(()) => "ok",
        Err(error) => error.code(),
    }
}

fn delivery_error(error: DeliveryFailure) -> NotificationError {
    match error {
        DeliveryFailure::Failed => NotificationError::new("delivery-failed"),
        DeliveryFailure::Reconciliation => NotificationError::new("reconciliation-required"),
    }
}

#[derive(Clone, Copy)]
enum DeliveryFailure {
    Failed,
    Reconciliation,
}

#[derive(Debug)]
pub struct NotificationError {
    code: &'static str,
}

impl NotificationError {
    fn new(code: &'static str) -> Self {
        Self { code }
    }

    fn detail(code: &'static str, error: impl Display) -> Self {
        eprintln!("Notification operation failed ({code}): {error}");
        Self::new(code)
    }

    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl Display for NotificationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code)
    }
}

async fn wait_for_shutdown(receiver: &mut watch::Receiver<bool>) {
    if *receiver.borrow() {
        return;
    }
    while receiver.changed().await.is_ok() {
        if *receiver.borrow() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CompletedFollowUp, DeliveryRecord, DeliveryStatus, DetectionEvent, DetectionPhase,
        EventRecord, apply_completed_follow_up, checkpoint_follow_up, format_detection,
    };
    use crate::storage::NotificationCategory;
    use crate::store_update::StorePlatform;

    #[test]
    fn formats_store_update_notification() {
        let mut event = DetectionEvent::store_update(StorePlatform::Ios, "15.6.0", "15.7.0");
        event.detected_at = "2026-09-26T03:34:56Z".to_owned();
        assert_eq!(
            format_detection(&event, true).unwrap(),
            "NEW Version\nios Ver.15.7.0\n検知時刻: 2026/09/26(土) 12:34:56\nKBC\nhttps://kbc-rakv0.vercel.app/pages/asset-explorer/?dataset=Local&version=150700&compare=150600&view=diff&layout=grid&offset=200\nApp Store\nhttps://apps.apple.com/jp/app/id547145938\n※反映まで少し時間がかかります"
        );
    }

    #[test]
    fn checkpoints_previous_detail_with_the_next_attempt() {
        let channel_id = "123456789012345678";
        let mut record = EventRecord {
            schema_version: 1,
            event: DetectionEvent {
                version: 1,
                event_id: "skd:test".to_owned(),
                category: NotificationCategory::Skd,
                phase: DetectionPhase::Detected,
                detected_at: "2026-09-26T03:34:56Z".to_owned(),
                types: Vec::new(),
                source: None,
                store_update: None,
                abyss_border: None,
            },
            deliveries: vec![DeliveryRecord::pending(channel_id.to_owned())],
            detail_contents: Some(vec!["first".to_owned(), "second".to_owned()]),
        };
        let first_attempt = "00000000-0000-4000-8000-000000000001";
        checkpoint_follow_up(&mut record, channel_id, 0, 2, first_attempt, None).unwrap();
        let first = CompletedFollowUp {
            index: 0,
            attempt_id: first_attempt.to_owned(),
            message_id: "223456789012345678".to_owned(),
            content: "first".to_owned(),
        };
        let second_attempt = "00000000-0000-4000-8000-000000000002";
        checkpoint_follow_up(&mut record, channel_id, 1, 2, second_attempt, Some(&first)).unwrap();
        let parts = record.deliveries[0].follow_ups.as_ref().unwrap();
        assert_eq!(parts[0].status, DeliveryStatus::Sent);
        assert_eq!(parts[1].status, DeliveryStatus::Attempting);

        apply_completed_follow_up(
            &mut record,
            channel_id,
            &CompletedFollowUp {
                index: 1,
                attempt_id: second_attempt.to_owned(),
                message_id: "323456789012345678".to_owned(),
                content: "second".to_owned(),
            },
        )
        .unwrap();
        assert_eq!(
            record.deliveries[0].follow_ups.as_ref().unwrap()[1].status,
            DeliveryStatus::Sent
        );
        record.validate().unwrap();
    }
}
