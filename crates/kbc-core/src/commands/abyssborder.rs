use chrono::Utc;
use kbc_protocol::CoreActionData;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use super::abyss_model::{BorderCommand, CACHE_MS, RegionalFeed, parse_args, source_url};
use crate::command::{Command, CommandContext, CommandFuture, CommandMetadata, CommandOutput};
use crate::permissions::is_bot_administrator;
use crate::services::HttpService;
use crate::storage::{NotificationCategory, StorageService, Subscription};

pub(crate) struct BorderSource {
    http: Arc<HttpService>,
    cache: Mutex<Option<(Instant, Result<RegionalFeed, &'static str>)>>,
}

impl BorderSource {
    pub(crate) fn new(http: Arc<HttpService>) -> Self {
        Self {
            http,
            cache: Mutex::new(None),
        }
    }

    pub(crate) async fn get(&self) -> Result<RegionalFeed, &'static str> {
        self.fetch(false).await
    }

    pub(crate) async fn get_hourly(&self) -> Result<RegionalFeed, &'static str> {
        self.fetch(true).await
    }

    async fn fetch(&self, force: bool) -> Result<RegionalFeed, &'static str> {
        let url = source_url().ok_or("共通ボーダーデータ取得先が未設定です。")?;
        let mut cache = self.cache.lock().await;
        if let Some((fetched, result)) = cache.as_ref() {
            let ttl = if result.is_ok() {
                CACHE_MS as u64
            } else {
                60_000
            };
            if !force && fetched.elapsed() < Duration::from_millis(ttl) {
                return result.clone();
            }
        }
        let result = async {
            let text = self
                .http
                .get_text(&url)
                .await
                .map_err(|_| "ボーダーデータの取得に失敗しました。")?;
            let feed: RegionalFeed =
                serde_json::from_str(&text).map_err(|_| "ボーダーデータの形式が不正です。")?;
            if !feed.valid(Utc::now().timestamp_millis()) {
                return Err("ボーダーデータの形式が不正です。");
            }
            Ok(feed)
        }
        .await;
        *cache = Some((Instant::now(), result.clone()));
        result
    }
}

pub(super) struct AbyssBorderCommand {
    metadata: CommandMetadata,
    help: String,
    source: Arc<BorderSource>,
    storage: Arc<StorageService>,
}

impl AbyssBorderCommand {
    pub(super) fn new(help: &str, source: Arc<BorderSource>, storage: Arc<StorageService>) -> Self {
        Self {
            metadata: CommandMetadata {
                name: "abyssborder".into(),
                aliases: Vec::new(),
                guild_only: true,
            },
            help: help.into(),
            source,
            storage,
        }
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> String {
        let command = parse_args(args);
        let (region, enabled) = match command {
            BorderCommand::Show(region) => {
                return self
                    .source
                    .get()
                    .await
                    .map(|feed| {
                        feed.state(region)
                            .format(region, Utc::now().timestamp_millis())
                    })
                    .unwrap_or_else(str::to_owned);
            }
            BorderCommand::Set(region) => (region, true),
            BorderCommand::Del(region) => (region, false),
            BorderCommand::Help => return self.help.clone(),
        };
        if !is_bot_administrator(ctx.user_id()) {
            return "BOT管理者のみ設定できます。".into();
        }
        let Some(guild_id) = ctx.guild_id() else {
            return self.help.clone();
        };
        if enabled && source_url().is_none() {
            return "共通ボーダーデータ取得先が未設定です。".into();
        }
        let subscription = Subscription {
            guild_id: guild_id.into(),
            channel_id: ctx.channel_id().into(),
            category: NotificationCategory::for_region(region),
            role_ids: Vec::new(),
        };
        match self.storage.set_subscription(subscription, enabled).await {
            Ok(()) if enabled => format!(
                "{}: 毎時00分のボーダー通知を登録しました。開催期間外は待機します。",
                region.key().to_ascii_uppercase()
            ),
            Ok(()) => format!(
                "{}: ボーダー通知を停止しました。",
                region.key().to_ascii_uppercase()
            ),
            Err(_) => "ボーダー通知の設定を保存できませんでした。".into(),
        }
    }
}

impl Command for AbyssBorderCommand {
    fn metadata(&self) -> &CommandMetadata {
        &self.metadata
    }

    fn execute<'a>(&'a self, context: CommandContext, arguments: Vec<String>) -> CommandFuture<'a> {
        Box::pin(async move {
            let content = self.run(&context, &arguments).await;
            Ok(CommandOutput::single(CoreActionData::SendMessage {
                channel_id: context.into_channel_id(),
                content,
            }))
        })
    }
}
