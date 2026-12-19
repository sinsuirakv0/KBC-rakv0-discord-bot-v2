//! JP版監視の操作と通知先の設定。

use std::sync::{Arc, Mutex};

use chrono::{DateTime, FixedOffset, Utc};
use kbc_protocol::{ActionOutcome, CoreActionData};
use tokio::sync::{mpsc, watch};

use crate::command::{Command, CommandContext, CommandFuture, CommandMetadata, CommandOutput};
use crate::permissions::has_maintainer_access;
use crate::storage::{StorageError, StorageService};
use crate::task_runtime::TaskRuntime;

#[derive(Default)]
struct Observation {
    checked_at: Option<String>,
    version: Option<String>,
    error: Option<&'static str>,
}

pub(crate) struct BcUpdateMonitor {
    pub(crate) fast: watch::Sender<bool>,
    mode_write: tokio::sync::Mutex<()>,
    observation: Mutex<Observation>,
    test_sender: mpsc::Sender<(String, DateTime<Utc>)>,
    pub(crate) test_receiver: tokio::sync::Mutex<mpsc::Receiver<(String, DateTime<Utc>)>>,
    pipeline_status: Mutex<String>,
}

impl Default for BcUpdateMonitor {
    fn default() -> Self {
        let (test_sender, test_receiver) = mpsc::channel(1);
        Self {
            fast: watch::channel(false).0,
            mode_write: tokio::sync::Mutex::new(()),
            observation: Mutex::new(Observation::default()),
            test_sender,
            test_receiver: tokio::sync::Mutex::new(test_receiver),
            pipeline_status: Mutex::new("配布待機中".to_owned()),
        }
    }
}

impl BcUpdateMonitor {
    pub(crate) async fn restore_mode(&self, storage: &StorageService) -> Result<(), StorageError> {
        let _write = self.mode_write.lock().await;
        self.fast.send_replace(storage.android_fast().await?);
        Ok(())
    }

    pub(crate) async fn save_normal(&self, storage: &StorageService) -> Result<(), StorageError> {
        let _write = self.mode_write.lock().await;
        if !*self.fast.borrow() {
            storage.set_android_fast(false).await?;
        }
        Ok(())
    }

    pub(crate) fn observe(&self, result: Result<&str, &'static str>) {
        let mut state = self.observation.lock().expect("JP monitor observation");
        state.checked_at = Some(
            Utc::now()
                .with_timezone(&FixedOffset::east_opt(9 * 3600).expect("JST"))
                .format("%Y-%m-%d %H:%M:%S JST")
                .to_string(),
        );
        match result {
            Ok(version) => {
                state.version = Some(version.to_owned());
                state.error = None;
            }
            Err(error) => state.error = Some(error),
        }
    }

    pub(crate) fn pipeline_status(&self, status: String) {
        *self.pipeline_status.lock().expect("JP pipeline status") = status;
    }

    fn status(&self, detail: bool) -> String {
        let interval = if *self.fast.borrow() { 5 } else { 30 };
        let state = self.observation.lock().expect("JP monitor observation");
        let version = state.version.as_deref().unwrap_or("未確認");
        let mut message = format!("JP版監視 · {interval}秒間隔 · 最終確認版 {version}");
        if detail {
            let checked_at = state.checked_at.as_deref().unwrap_or("初回照会待ち");
            message.push_str(&format!("\n最終照会 {checked_at}"));
            let pipeline = self.pipeline_status.lock().expect("JP pipeline status");
            message.push_str(&format!("\n{pipeline}"));
        }
        if let Some(error) = state.error {
            message.push_str(&format!("\n{error}"));
        }
        message
    }
}

pub(crate) struct BcUpdateCommand {
    metadata: CommandMetadata,
    monitor: Arc<BcUpdateMonitor>,
    storage: Arc<StorageService>,
    tasks: Arc<TaskRuntime>,
}

impl BcUpdateCommand {
    pub(crate) fn new(
        monitor: Arc<BcUpdateMonitor>,
        storage: Arc<StorageService>,
        tasks: Arc<TaskRuntime>,
    ) -> Self {
        Self {
            metadata: CommandMetadata {
                name: "bc-update".to_owned(),
                aliases: Vec::new(),
                guild_only: true,
            },
            monitor,
            storage,
            tasks,
        }
    }

    async fn mode(&self, fast: bool) -> &'static str {
        let _write = self.monitor.mode_write.lock().await;
        if self.storage.is_configured() && self.storage.set_android_fast(fast).await.is_err() {
            return "監視モードの保存に失敗しました";
        }
        self.monitor.fast.send_replace(fast);
        if fast {
            "JP版の高速監視を開始しました · 5秒間隔"
        } else {
            "JP版の通常監視に戻しました · 30秒間隔"
        }
    }

    async fn test(&self, context: &CommandContext) -> &'static str {
        if std::env::var("BC_UPDATE_ACTIONS_TOKEN")
            .ok()
            .is_none_or(|token| token.trim().is_empty())
        {
            return "BC_UPDATE_ACTIONS_TOKEN が設定されていません";
        }
        let Some(guild) = context.guild_id() else {
            return "サーバー内で実行してください";
        };
        let channel = context.channel_id();
        let result = self
            .tasks
            .request_adapter(
                context.request_id(),
                CoreActionData::ResolveSendableChannel {
                    guild_id: guild.to_owned(),
                    channel_id: channel.to_owned(),
                },
            )
            .await;
        if !matches!(result, Ok(ActionOutcome::ChannelResolved { channel_id: id, .. }) if id == channel)
        {
            return "このトークへの送信権限を確認できませんでした";
        }
        match self
            .monitor
            .test_sender
            .try_send((channel.to_owned(), Utc::now()))
        {
            Ok(()) => {
                "JP版の本番再公開テストを受付しました。このトークだけに公開確認と工程別の所要時間を送ります。"
            }
            Err(_) => "別のテストが待機中です",
        }
    }

    async fn set_channel(&self, context: &CommandContext, enable: bool) -> &'static str {
        let Some(guild) = context.guild_id() else {
            return "サーバー内で実行してください";
        };
        let channel = enable.then_some(context.channel_id());
        if let Some(channel_id) = channel {
            let result = self
                .tasks
                .request_adapter(
                    context.request_id(),
                    CoreActionData::ResolveSendableChannel {
                        guild_id: guild.to_owned(),
                        channel_id: channel_id.to_owned(),
                    },
                )
                .await;
            if !matches!(result, Ok(ActionOutcome::ChannelResolved { channel_id: id, .. }) if id == channel_id)
            {
                return "このトークへの送信権限を確認できませんでした";
            }
        }
        match self.storage.set_bc_update_channel(guild, channel).await {
            Ok(()) if enable => "このトークにJP版の更新検知を通知します",
            Ok(()) => "JP版の更新検知の通知先を解除しました",
            Err(_) => "報告先の保存に失敗しました",
        }
    }
}

impl Command for BcUpdateCommand {
    fn metadata(&self) -> &CommandMetadata {
        &self.metadata
    }

    fn execute<'a>(&'a self, context: CommandContext, arguments: Vec<String>) -> CommandFuture<'a> {
        Box::pin(async move {
            let response = match arguments.as_slice() {
                [] => self.monitor.status(false),
                [argument] => match argument.to_ascii_lowercase().as_str() {
                    "status" => self.monitor.status(false),
                    "detail" => self.monitor.status(true),
                    action @ ("fast" | "normal" | "set" | "unset" | "test") => {
                        if !matches!(
                            has_maintainer_access(&self.storage, &context).await,
                            Ok(true)
                        ) {
                            "この操作にはBot管理者・Botメンテナー権限が必要です".to_owned()
                        } else if matches!(action, "fast" | "normal") {
                            self.mode(action == "fast").await.to_owned()
                        } else if action == "test" {
                            self.test(&context).await.to_owned()
                        } else {
                            self.set_channel(&context, action == "set").await.to_owned()
                        }
                    }
                    _ => usage().to_owned(),
                },
                _ => usage().to_owned(),
            };
            Ok(CommandOutput::single(CoreActionData::SendMessage {
                channel_id: context.into_channel_id(),
                content: response,
            }))
        })
    }
}

fn usage() -> &'static str {
    "o.bc-update <status|detail|fast|normal|set|unset|test>"
}

#[cfg(test)]
mod tests {
    use super::*;
    use kbc_protocol::RequestId;
    use std::time::Duration;
    use tokio::sync::mpsc;

    use crate::services::{HttpService, HttpServiceConfig};

    #[tokio::test]
    async fn mode_changes_require_bot_permissions() {
        let http = Arc::new(
            HttpService::new(HttpServiceConfig {
                max_concurrency: 1,
                request_timeout: Duration::from_secs(1),
                max_response_bytes: 1024,
            })
            .unwrap(),
        );
        let storage = Arc::new(StorageService::new(None, http));
        let (actions, _receiver) = mpsc::channel(1);
        let (_stop, shutdown) = watch::channel(false);
        let monitor = Arc::new(BcUpdateMonitor::default());
        let command = BcUpdateCommand::new(
            Arc::clone(&monitor),
            storage,
            Arc::new(TaskRuntime::start(actions, shutdown)),
        );
        let context = |user: &str| {
            CommandContext::new(
                Some("123456789012345678".to_owned()),
                "123456789012345679".to_owned(),
                user.to_owned(),
                Vec::new(),
                RequestId::new("bc-update-test"),
            )
        };

        for (user, action, expected) in [
            ("123456789012345677", "fast", false),
            ("1447045405257760820", "fast", true),
            ("1447045405257760820", "normal", false),
        ] {
            let output = command
                .execute(context(user), vec![action.to_owned()])
                .await
                .unwrap();
            assert_eq!(output.into_actions().count(), 1);
            assert_eq!(*monitor.fast.borrow(), expected);
        }
    }
}
