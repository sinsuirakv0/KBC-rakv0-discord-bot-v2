//! 最新のユーザーランク報酬を表示する。
mod model;

use std::{sync::Arc, time::Duration};

use kbc_protocol::CoreActionData;

use crate::{
    command::{
        Command, CommandContext, CommandExecutionError, CommandFuture, CommandMetadata,
        CommandOutput,
    },
    services::HttpService,
    session::{SessionContext, SessionContinuation, SessionFuture, SessionRequest, SessionResume},
};

use super::common::{
    file_picker::{NEXT_PAGE_EMOJI, NUMBER_EMOJIS, PREVIOUS_PAGE_EMOJI},
    output::push_chunked,
};
use model::{BASE, Data, Page, Query};

const FAILURE: &str = "データ取得に失敗しました。再実行してください。";

pub(super) struct UserRankCommand {
    metadata: CommandMetadata,
    help: String,
    http: Arc<HttpService>,
}

impl UserRankCommand {
    pub(super) fn new(help: &str, http: Arc<HttpService>) -> Self {
        Self {
            metadata: CommandMetadata {
                name: "userrank".into(),
                aliases: vec![],
                guild_only: true,
            },
            help: help.into(),
            http,
        }
    }
}

async fn fetch(http: &HttpService) -> Result<Data, String> {
    async fn text(http: &HttpService, path: &str) -> Result<String, String> {
        let bytes = http
            .request_bytes(
                reqwest::Method::GET,
                &format!("{BASE}/{path}"),
                &[("Cache-Control".into(), "no-cache".into())],
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
        String::from_utf8(bytes).map_err(|e| e.to_string())
    }
    let (csv, names, messages) = tokio::try_join!(
        text(http, "Data/rankGift.csv"),
        text(http, "res/GatyaitemName.csv"),
        text(http, "res/rankGiftMessage.tsv"),
    )?;
    Data::parse(&csv, &names, &messages).map_err(str::to_owned)
}

fn send(channel: &str, content: String) -> CoreActionData {
    CoreActionData::SendMessage {
        channel_id: channel.into(),
        content,
    }
}

fn error(channel: &str, error: String) -> CommandOutput {
    eprintln!("Userrank retrieval failed: {error}");
    CommandOutput::single(send(channel, FAILURE.into()))
}

fn detail(
    channel: &str,
    data: &Data,
    start: u32,
    end: u32,
) -> Result<CommandOutput, CommandExecutionError> {
    let mut output = CommandOutput::new();
    push_chunked(
        &mut output,
        channel,
        &format!(
            "ユーザーランク報酬 {start}〜{end}\n{}",
            data.range(start, end)
        ),
        "text",
    )?;
    Ok(output)
}

impl Command for UserRankCommand {
    fn metadata(&self) -> &CommandMetadata {
        &self.metadata
    }

    fn execute<'a>(&'a self, context: CommandContext, arguments: Vec<String>) -> CommandFuture<'a> {
        Box::pin(async move {
            let channel = context.channel_id();
            let Some(query) = Query::parse(&arguments) else {
                return Ok(CommandOutput::single(send(channel, self.help.clone())));
            };
            let data = match fetch(&self.http).await {
                Ok(data) => data,
                Err(reason) => return Ok(error(channel, reason)),
            };
            match query {
                Query::Index => {
                    let picker = Picker::new(Arc::new(data.pages()), 0, Arc::clone(&self.http));
                    let content = picker.format("数字で選択、矢印でページ切替");
                    let session = SessionRequest::new(
                        context.user_id().into(),
                        channel.into(),
                        Duration::from_secs(60),
                        Box::new(picker),
                    )?
                    .clear_reactions_on_completion();
                    Ok(CommandOutput::with_session(send(channel, content), session))
                }
                Query::Page(number) => match data.page(number) {
                    Some(page) => detail(channel, &data, page.start, page.end),
                    None => Ok(CommandOutput::single(send(
                        channel,
                        "指定ページはありません。".into(),
                    ))),
                },
                Query::Range(start, end) => detail(channel, &data, start, end),
            }
        })
    }
}

struct Picker {
    pages: Arc<Vec<Page>>,
    index: usize,
    reactions: Vec<String>,
    http: Arc<HttpService>,
}

impl Picker {
    fn new(pages: Arc<Vec<Page>>, index: usize, http: Arc<HttpService>) -> Self {
        let size = NUMBER_EMOJIS.len();
        let n = (pages.len() - index * size).min(size);
        let mut reactions = NUMBER_EMOJIS[..n]
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>();
        if index > 0 {
            reactions.push(PREVIOUS_PAGE_EMOJI.into());
        }
        if (index + 1) * size < pages.len() {
            reactions.push(NEXT_PAGE_EMOJI.into());
        }
        Self {
            pages,
            index,
            reactions,
            http,
        }
    }

    fn format(&self, footer: &str) -> String {
        let size = NUMBER_EMOJIS.len();
        let lines = self
            .pages
            .iter()
            .skip(self.index * size)
            .take(size)
            .enumerate()
            .map(|(i, page)| format!("{} {}", i + 1, page.label()))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "```text\nユーザーランク報酬（{}/{}）\n{lines}\n```\n{footer}",
            self.index + 1,
            self.pages.len().div_ceil(size)
        )
    }
}

impl SessionContinuation for Picker {
    fn reactions(&self) -> &[String] {
        &self.reactions
    }

    fn resume(self: Box<Self>, context: SessionContext, reaction: String) -> SessionFuture {
        Box::pin(async move {
            let channel = context.channel_id();
            if reaction == PREVIOUS_PAGE_EMOJI || reaction == NEXT_PAGE_EMOJI {
                let index = if reaction == PREVIOUS_PAGE_EMOJI {
                    self.index.saturating_sub(1)
                } else {
                    self.index + 1
                };
                if index >= self.pages.len().div_ceil(NUMBER_EMOJIS.len()) {
                    return Ok(SessionResume::complete(vec![]));
                }
                let next = Self::new(Arc::clone(&self.pages), index, Arc::clone(&self.http));
                let content = next.format("数字で選択、矢印でページ切替");
                return Ok(SessionResume::continue_with(
                    vec![CoreActionData::EditMessage {
                        channel_id: channel.into(),
                        message_id: context.message_id().into(),
                        content,
                    }],
                    Box::new(next),
                ));
            }

            let Some(offset) = NUMBER_EMOJIS.iter().position(|emoji| *emoji == reaction) else {
                return Ok(SessionResume::complete(vec![]));
            };
            let Some(page) = self.pages.get(self.index * NUMBER_EMOJIS.len() + offset) else {
                return Ok(SessionResume::complete(vec![]));
            };
            // 選択時にも最新CSVを取得する。固定ページ番号は維持し、古い本文を使わない。
            let output = match fetch(&self.http).await {
                Ok(data) => match data.page(page.number) {
                    Some(current) => detail(channel, &data, current.start, current.end)?,
                    None => CommandOutput::single(send(channel, "指定ページはありません。".into())),
                },
                Err(reason) => error(channel, reason),
            };
            let mut actions = vec![CoreActionData::EditMessage {
                channel_id: channel.into(),
                message_id: context.message_id().into(),
                content: self.format(&format!("選択: p{}", page.number)),
            }];
            actions.extend(output.into_actions());
            Ok(SessionResume::complete(actions))
        })
    }

    fn timeout_content(&self) -> Option<String> {
        Some(self.format("選択受付終了（o.userrank p番号 で表示できます）"))
    }
}
