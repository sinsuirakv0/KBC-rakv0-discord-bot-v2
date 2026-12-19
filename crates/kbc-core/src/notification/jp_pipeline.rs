//! JP版の配布。テストも本番と同じworkflowを起動し、通知先だけを分離する。

use std::sync::Arc;
use std::time::Duration;

use kbc_protocol::{ActionOutcome, CoreActionData};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    AndroidDelivery, DetectionEvent, NotificationService, StorePlatform, StoreVersionSource,
    format_detection, new_attempt_id, notification_nonce, published_jp_version, wait_for_shutdown,
};
use crate::services::HttpService;

const OWNER: &str = "sinsuirakv0";
const APK: (&str, &str) = ("battlecats-apk", "download-battlecats.yml");
const ZIP: (&str, &str) = ("KBC-rakv0-assets", "publish-integrated.yml");
const WEB: (&str, &str) = ("kbc-web", "verified-jp-db.yml");

#[derive(Clone, Copy)]
enum Mode {
    Production,
    Test,
}

impl Mode {
    fn test(self) -> bool {
        matches!(self, Self::Test)
    }
}

#[derive(Deserialize)]
struct Dispatch {
    workflow_run_id: u64,
}

#[derive(Deserialize)]
struct RunList {
    workflow_runs: Vec<RunIdentity>,
}

#[derive(Deserialize)]
struct RunIdentity {
    id: u64,
    display_title: String,
}

#[derive(Deserialize)]
struct Run {
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Published {
    status: String,
    source_region: String,
    version_name: String,
    build_id: String,
}

struct Pipeline<'a> {
    http: &'a HttpService,
    headers: Vec<(String, String)>,
    mode: Mode,
    version: &'a str,
    id: &'a str,
}

impl<'a> Pipeline<'a> {
    fn new(
        http: &'a HttpService,
        mode: Mode,
        version: &'a str,
        id: &'a str,
    ) -> Result<Self, String> {
        let token = std::env::var("BC_UPDATE_ACTIONS_TOKEN")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or("BC_UPDATE_ACTIONS_TOKEN 未設定")?;
        Ok(Self {
            http,
            headers: vec![
                ("authorization".to_owned(), format!("Bearer {token}")),
                (
                    "accept".to_owned(),
                    "application/vnd.github+json".to_owned(),
                ),
                ("content-type".to_owned(), "application/json".to_owned()),
                ("x-github-api-version".to_owned(), "2026-03-10".to_owned()),
            ],
            mode,
            version,
            id,
        })
    }

    async fn find_run(&self, workflow: (&str, &str)) -> Result<Option<u64>, String> {
        let (repo, file) = workflow;
        let url = format!(
            "https://api.github.com/repos/{OWNER}/{repo}/actions/workflows/{file}/runs?branch=main&event=workflow_dispatch&per_page=30"
        );
        let response = self
            .http
            .request_bytes(Method::GET, &url, &self.headers, None)
            .await
            .map_err(|_| format!("{repo}: 既存run照合失敗"))?;
        let runs: RunList =
            serde_json::from_slice(&response).map_err(|_| format!("{repo}: run一覧が無効"))?;
        let title = format!("JP {} {}", self.version, self.id);
        let mut matches = runs
            .workflow_runs
            .iter()
            .filter(|run| run.display_title == title);
        let found = matches.next().map(|run| run.id);
        if matches.next().is_some() {
            return Err(format!("{repo}: 同じ配布IDのrunが複数存在します"));
        }
        Ok(found)
    }

    async fn dispatch(&self, workflow: (&str, &str), inputs: Value) -> Result<u64, String> {
        let (repo, file) = workflow;
        if let Some(run_id) = self.find_run(workflow).await? {
            return Ok(run_id);
        }
        let url = format!(
            "https://api.github.com/repos/{OWNER}/{repo}/actions/workflows/{file}/dispatches"
        );
        let body = json!({"ref": "main", "inputs": inputs});
        let response = self
            .http
            .request(
                Method::POST,
                &url,
                &self.headers,
                Some(body.to_string().into_bytes()),
            )
            .await;
        if let Ok(response) = response {
            if !response.status.is_success() && response.status.is_client_error() {
                return Err(format!("{repo}: 起動失敗 HTTP {}", response.status));
            }
            if let Ok(run) = serde_json::from_slice::<Dispatch>(&response.body)
                && response.status.is_success()
                && run.workflow_run_id != 0
            {
                return Ok(run.workflow_run_id);
            }
        }
        // 起動応答の消失・旧APIの204は既存runの照合だけを再試行する。
        // 同じPOSTを繰り返さないため二重起動を避ける。
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if let Ok(Some(run_id)) = self.find_run(workflow).await {
                return Ok(run_id);
            }
        }
        Err(format!("{repo}: run ID 不明。二重起動防止のため停止"))
    }

    async fn wait(&self, repo: &str, run_id: u64) -> Result<(), String> {
        let url = format!("https://api.github.com/repos/{OWNER}/{repo}/actions/runs/{run_id}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(70 * 60);
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("{repo}: run {run_id} の完了待ちが期限切れ"));
            }
            if let Ok(response) = self
                .http
                .request(Method::GET, &url, &self.headers, None)
                .await
                && response.status.is_success()
                && let Ok(run) = serde_json::from_slice::<Run>(&response.body)
                && run.status == "completed"
            {
                return if run.conclusion.as_deref() == Some("success") {
                    Ok(())
                } else {
                    Err(format!(
                        "{repo}: run {run_id} は {}",
                        run.conclusion.as_deref().unwrap_or("unknown")
                    ))
                };
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    }

    async fn current_build(&self) -> Result<String, String> {
        let url = "https://api.github.com/repos/sinsuirakv0/KBC-rakv0-assets/contents/metadata/jp/current.json?ref=main";
        let mut headers = self.headers.clone();
        headers.retain(|(key, _)| key != "accept");
        headers.push((
            "accept".to_owned(),
            "application/vnd.github.raw+json".to_owned(),
        ));
        headers.push(("cache-control".to_owned(), "no-cache".to_owned()));
        let bytes = self
            .http
            .request_bytes(Method::GET, url, &headers, None)
            .await
            .map_err(|_| "公開版の取得失敗")?;
        let current: Published =
            serde_json::from_slice(&bytes).map_err(|_| "公開版の形式が無効")?;
        if current.status != "verified"
            || current.source_region != "jp"
            || current.version_name != self.version
            || current.build_id.is_empty()
        {
            return Err("検証済みJP公開版が対象版と一致しません".to_owned());
        }
        Ok(current.build_id)
    }

    fn inputs(&self, workflow: (&str, &str)) -> Value {
        workflow_inputs(self.version, self.id, self.mode, workflow)
    }
}

fn workflow_inputs(version: &str, id: &str, mode: Mode, workflow: (&str, &str)) -> Value {
    let mut inputs = json!({
        "expected_version": version,
        "update_id": id,
        "test_rebuild": mode.test(),
    });
    if workflow == WEB {
        inputs["publish"] = json!(true);
    }
    inputs
}

impl NotificationService {
    pub(super) async fn run_jp_production_pipeline(
        &self,
        mut updates: watch::Receiver<Option<AndroidDelivery>>,
    ) {
        let mut shutdown = self.shutdown_receiver.clone();
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                result = updates.changed() => if result.is_err() { return; },
            }
            let update = updates.borrow_and_update().clone();
            let Some(update) = update else { continue };
            let Some(version) = update.event.store_update.as_ref().map(|v| &v.version) else {
                continue;
            };
            let task = async {
                let _lock = self.jp_pipeline_lock.lock().await;
                let id = format!("prod-{}", update.event.event_id.replace(':', "-"));
                self.publish_jp(version, &id, Mode::Production, None).await
            };
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                result = task => if let Err(error) = result {
                    self.android.pipeline_status(error.clone());
                    eprintln!("bc-update pipeline {error}");
                },
            }
        }
    }

    pub(super) async fn run_jp_test_pipeline(&self) {
        let mut shutdown = self.shutdown_receiver.clone();
        let mut receiver = self.android.test_receiver.lock().await;
        loop {
            let channel = tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                channel = receiver.recv() => match channel {
                    Some(channel) => channel,
                    None => return,
                },
            };
            let id = match new_attempt_id() {
                Ok(id) => format!("test-{id}"),
                Err(_) => {
                    self.test_message(&channel, "test-error", "テストID生成に失敗しました")
                        .await;
                    continue;
                }
            };
            let task = async {
                let _lock = self.jp_pipeline_lock.lock().await;
                let current = published_jp_version(&self.store_http)
                    .await
                    .map_err(str::to_owned)?;
                let mut source =
                    StoreVersionSource::new(StorePlatform::Android, Arc::clone(&self.store_http));
                let observed = source.fetch().await.map_err(|_| "Google Play照会失敗")?;
                let confirmed = source.fetch().await.map_err(|_| "Google Play再照会失敗")?;
                if observed != current || confirmed != current {
                    return Err(
                        "Google Play版と公開版が一致しません。本番更新を待ってください".to_owned(),
                    );
                }
                // 現行版再実行のため比較対象も現行版。通常の通知レコードへ保存しない。
                let event =
                    DetectionEvent::store_update(StorePlatform::Android, &current, &current);
                let message = format_detection(&event, true).map_err(|_| "通知生成に失敗")?;
                let notice = format!("[TEST・現行版再公開]\n{message}");
                let (_, result) = tokio::join!(
                    self.test_message(&channel, &id, &notice),
                    self.publish_jp(&current, &id, Mode::Test, Some(&channel)),
                );
                result
            };
            let result = tokio::select! {
                _ = wait_for_shutdown(&mut shutdown) => return,
                result = task => result,
            };
            if let Err(error) = result {
                self.android.pipeline_status(error.clone());
                self.test_message(
                    &channel,
                    &format!("{id}-error"),
                    &format!("テスト失敗: {error}"),
                )
                .await;
            }
        }
    }

    async fn test_message(&self, channel: &str, id: &str, content: &str) {
        let outcome = self
            .perform_action(
                id,
                CoreActionData::SendNotification {
                    channel_id: channel.to_owned(),
                    content: content.to_owned(),
                    nonce: notification_nonce(&format!("{id}:{channel}")),
                    allowed_role_ids: Vec::new(),
                },
            )
            .await;
        if !matches!(outcome, Ok(ActionOutcome::Success { .. })) {
            eprintln!("bc-update test notification failed");
        }
    }

    async fn publish_jp(
        &self,
        version: &str,
        id: &str,
        mode: Mode,
        test_channel: Option<&str>,
    ) -> Result<(), String> {
        let pipeline = Pipeline::new(&self.http, mode, version, id)?;
        let mut links = Vec::new();
        let mut build_id: Option<String> = None;
        for workflow in [APK, ZIP, WEB] {
            let (repo, _) = workflow;
            self.android
                .pipeline_status(format!("{id} {version} · {repo} 起動中"));
            let mut inputs = pipeline.inputs(workflow);
            if let Some(build) = &build_id {
                inputs["expected_build_id"] = json!(build);
            }
            let run_id = pipeline.dispatch(workflow, inputs).await?;
            let link = format!("https://github.com/{OWNER}/{repo}/actions/runs/{run_id}");
            links.push(link.clone());
            self.android
                .pipeline_status(format!("{id} {version} · {repo} 実行中\n{link}"));
            if let Some(channel) = test_channel {
                let notice_id = format!("{id}-{repo}");
                let notice = format!("JP {version} · {repo} 起動\n{link}");
                let (_, result) = tokio::join!(
                    self.test_message(channel, &notice_id, &notice),
                    pipeline.wait(repo, run_id),
                );
                result?;
            } else {
                pipeline.wait(repo, run_id).await?;
            }
            let current = pipeline.current_build().await?;
            if build_id.as_ref().is_some_and(|build| build != &current) {
                return Err("公開世代が変更されました。後続を停止".to_owned());
            }
            build_id = Some(current);
        }
        let status = format!(
            "JP {version} · APK・KBCS用ZIP・Web workflow 成功\n{}",
            links.join("\n")
        );
        self.android.pipeline_status(status.clone());
        if let Some(channel) = test_channel {
            self.test_message(channel, &format!("{id}-done"), &status)
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_and_production_dispatch_identical_workflows() {
        for workflow in [APK, ZIP, WEB] {
            let production = workflow_inputs("16.1.1", "example", Mode::Production, workflow);
            let mut test = workflow_inputs("16.1.1", "example", Mode::Test, workflow);
            assert_eq!(test["test_rebuild"], true);
            test["test_rebuild"] = json!(false);
            assert_eq!(test, production);
            assert_eq!(
                production.get("publish"),
                (workflow == WEB).then_some(&Value::Bool(true))
            );
        }
    }
}
