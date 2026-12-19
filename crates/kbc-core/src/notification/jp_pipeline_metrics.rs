//! Run-correlated readiness and Actions timestamps. No new HTTP client or queue.
use super::{Mode, NotificationService, OWNER, Pipeline};
use chrono::{DateTime, Utc};
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};
use tokio::{sync::watch, time::Instant};

const ASSETS: &str = "https://api.github.com/repos/sinsuirakv0/KBC-rakv0-assets";
const SITE: &str = "https://kbc-rakv0.pages.dev";
const RELEASE: &str = "https://github.com/sinsuirakv0/KBC-rakv0-assets/releases";

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    schema_version: u32,
    stage: String,
    update_id: String,
    version_name: String,
    revision: String,
    build_id: String,
    test_rebuild: bool,
}

fn hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
}

fn valid_build(value: &str) -> bool {
    let parts: Vec<_> = value.split('-').collect();
    parts.len() == 4
        && parts[0] == "jp"
        && !parts[1].is_empty()
        && parts[1].bytes().all(|v| v.is_ascii_digit())
        && hex(parts[2], 16)
        && hex(parts[3], 16)
}

fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

pub(super) fn elapsed(origin: DateTime<Utc>, end: DateTime<Utc>) -> String {
    let ms = end.signed_duration_since(origin).num_milliseconds().max(0);
    format!(
        "{}分{:02}.{:03}秒",
        ms / 60_000,
        (ms / 1000) % 60,
        ms % 1000
    )
}

#[derive(Clone, Copy)]
pub(super) struct WorkflowOutcome {
    pub(super) apk: bool,
    pub(super) zip: bool,
    pub(super) web: bool,
}

#[derive(Default)]
pub(super) struct Readiness {
    pub(super) explorer: Option<DateTime<Utc>>,
    pub(super) db: Option<DateTime<Utc>>,
    pub(super) zip: Option<DateTime<Utc>>,
}

impl Readiness {
    pub(super) fn summary(&self, origin: DateTime<Utc>, mode: Mode) -> String {
        let value = |time: Option<DateTime<Utc>>| {
            time.map(|v| elapsed(origin, v))
                .unwrap_or_else(|| "未確認".to_owned())
        };
        let title = if mode.test() {
            "現行版再公開テスト（Explorer/DBは新しい配布、ZIPは既存版の再検証）"
        } else {
            "検知から公開アクセス確認まで"
        };
        format!(
            "{title}\nアセットエクスプローラー: {}\nキャラ・敵・ステージDB: {}\nKBCS用ZIP: {}\n※公開確認は8秒間隔＋通信時間。ZIPは全フルZIPの先頭取得・サイズ確認（全量DLではない）。",
            value(self.explorer),
            value(self.db),
            value(self.zip)
        )
    }
}

#[derive(Deserialize)]
struct Jobs {
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    name: String,
    started_at: Option<String>,
    completed_at: Option<String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    conclusion: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
}

impl Pipeline<'_> {
    async fn receipt(&self, stage: &str) -> Option<Receipt> {
        let url = format!("{ASSETS}/contents/ready.json?ref=jp-pipeline-{stage}");
        let mut headers = self.headers.clone();
        headers.retain(|(name, _)| name != "accept");
        headers.push(("accept".into(), "application/vnd.github.raw+json".into()));
        headers.push(("cache-control".into(), "no-cache".into()));
        let body = self
            .http
            .request_bytes(Method::GET, &url, &headers, None)
            .await
            .ok()?;
        let receipt: Receipt = serde_json::from_slice(&body).ok()?;
        (receipt.schema_version == 1
            && receipt.stage == stage
            && receipt.update_id == self.id
            && receipt.version_name == self.version
            && receipt.test_rebuild == self.mode.test()
            && hex(&receipt.revision, 40)
            && valid_build(&receipt.build_id))
        .then_some(receipt)
    }

    async fn public_json(&self, url: &str) -> Option<Value> {
        // Do not forward the private GitHub token to public endpoints.
        let body = self
            .http
            .request_bytes(
                Method::GET,
                url,
                &[("cache-control".into(), "no-cache".into())],
                None,
            )
            .await
            .ok()?;
        let value = std::str::from_utf8(&body)
            .ok()?
            .trim_start_matches('\u{feff}');
        serde_json::from_str(value).ok()
    }

    async fn explorer_ready(&self, c: &Receipt) -> bool {
        let Some(catalog) = self
            .public_json(&format!("{SITE}/api/asset-explorer?op=catalog"))
            .await
        else {
            return false;
        };
        if catalog["current"]["status"] != "verified"
            || catalog["current"]["sourceRegion"] != "jp"
            || catalog["current"]["versionName"] != c.version_name
            || catalog["current"]["buildId"] != c.build_id
            || catalog["revision"] != c.revision
        {
            return false;
        }
        let Some(dataset) = catalog["current"]["datasetId"].as_str() else {
            return false;
        };
        if !c.build_id.starts_with(&format!("{dataset}-")) {
            return false;
        }
        // Same API and unpinned catalog entry point as the real Explorer, then
        // request the selected generation's list (not just metadata).
        let url = format!(
            "{SITE}/api/asset-explorer?op=list&dataset=Local&version={dataset}&revision={}&limit=1",
            c.revision
        );
        let integrated = format!(
            "{SITE}/api/asset-explorer?op=list&dataset=Integrated-data&version={}&revision={}&limit=1",
            c.build_id, c.revision
        );
        let (local, all) = tokio::join!(self.public_json(&url), self.public_json(&integrated));
        let valid = |value: Option<Value>, dataset: &str, version: &str| {
            value.is_some_and(|v| {
                v["version"] == version
                    && v["dataset"] == dataset
                    && v["total"].as_u64().is_some_and(|n| n > 0)
                    && v["items"].as_array().is_some_and(|items| !items.is_empty())
            })
        };
        valid(local, "Local", dataset) && valid(all, "Integrated-data", &c.build_id)
    }

    async fn db_ready(&self, c: &Receipt, confirmed: &mut BTreeMap<String, String>) -> bool {
        let Some(marker) = self
            .public_json(&format!("{SITE}/data/verified/ready.json"))
            .await
        else {
            return false;
        };
        if marker["schemaVersion"] != 1
            || marker["gameVersion"] != c.version_name
            || marker["buildId"] != c.build_id
            || marker["updateId"] != self.id
        {
            return false;
        }
        if !marker["revision"].as_str().is_some_and(|v| hex(v, 40)) {
            return false;
        }
        // In a new production generation the release revision is the candidate
        // revision. On same-version tests the immutable official release may
        // still reference its original commit.
        if !self.mode.test() && marker["revision"] != c.revision {
            return false;
        }
        for kind in ["units", "enemies", "stages"] {
            let Some(path) = marker["assets"][kind][0].as_str() else {
                return false;
            };
            let Some(hash) = marker["assets"][kind][1].as_str() else {
                return false;
            };
            if !hex(hash, 64) || path != format!("/data/verified/{kind}-{}.json", &hash[..20]) {
                return false;
            }
            if confirmed.get(kind).is_some_and(|v| v == hash) {
                continue;
            }
            if !self
                .http
                .verify_public_sha256(&format!("{SITE}{path}"), hash)
                .await
            {
                return false;
            }
            confirmed.insert(kind.to_owned(), hash.to_owned());
        }
        true
    }

    async fn zip_ready(&self, c: &Receipt, confirmed: &mut BTreeMap<String, String>) -> bool {
        let Some(m) = self
            .public_json(&format!("{RELEASE}/latest/download/manifest.json"))
            .await
        else {
            return false;
        };
        if m["schemaVersion"] != 1
            || m["header"]["buildId"] != c.build_id
            || m["header"]["versionName"] != c.version_name
            || m["header"]["sourceRegion"] != "jp"
        {
            return false;
        }
        let Some(tag) = m["tag"].as_str() else {
            return false;
        };
        let parts: Vec<_> = tag.split('-').collect();
        if parts.len() != 5
            || parts[0] != "integrated"
            || parts[1] != "jp"
            || !parts[2..]
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        let Some(archives) = m["archives"].as_object() else {
            return false;
        };
        if archives.len() > 20
            || ![
                "Data",
                "res",
                "Image",
                "ImageData",
                "Unit",
                "Map",
                "Number",
                "assets",
                "music",
                "Download",
            ]
            .iter()
            .all(|k| archives.contains_key(*k))
        {
            return false;
        }
        for (folder, archive) in archives {
            if folder.is_empty()
                || !folder
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return false;
            }
            let Some(size) = archive["size"]
                .as_u64()
                .filter(|n| *n >= 4 && *n < 1_900_000_000)
            else {
                return false;
            };
            let Some(hash) = archive["sha256"].as_str().filter(|v| hex(v, 64)) else {
                return false;
            };
            let filename = format!("{folder}.zip");
            let url = format!("{RELEASE}/download/{tag}/{filename}");
            if archive["file"] != filename || archive["url"] != url {
                return false;
            }
            if confirmed.get(folder).is_some_and(|v| v == hash) {
                continue;
            }
            if !self.http.probe_public_zip(&url, size).await {
                return false;
            }
            confirmed.insert(folder.clone(), hash.to_owned());
        }
        true
    }

    // The watch contains completion of all workflows; DB tests must wait for
    // their actual rebuild, rather than immediately accepting the old page.
    pub(super) async fn probe_readiness(
        &self,
        done: watch::Receiver<Option<WorkflowOutcome>>,
        service: &NotificationService,
        channel: Option<&str>,
        origin: DateTime<Utc>,
    ) -> Readiness {
        let mut times = Readiness::default();
        let mut candidate = None;
        let mut zip_published = false;
        let mut db_checks = BTreeMap::new();
        let mut zip_checks = BTreeMap::new();
        let hard_deadline = Instant::now() + Duration::from_secs(125 * 60);
        let mut after_workflows = None;
        loop {
            let status = *done.borrow();
            if status.is_some_and(|outcome| !outcome.apk) || Instant::now() >= hard_deadline {
                return times;
            }
            if status.is_some() {
                let deadline = after_workflows
                    .get_or_insert_with(|| Instant::now() + Duration::from_secs(10 * 60));
                if Instant::now() >= *deadline {
                    return times;
                }
            }
            if candidate.is_none() {
                candidate = self.receipt("candidate").await;
            }
            if let Some(c) = &candidate {
                if !zip_published && status.is_none_or(|outcome| outcome.zip) {
                    zip_published = self
                        .receipt("zip-published")
                        .await
                        .is_some_and(|z| z.build_id == c.build_id && z.revision == c.revision);
                }
                // Record completion individually so a DB download or a slow
                // ZIP probe cannot inflate the timestamp of an earlier result.
                let explorer = async {
                    if times.explorer.is_none() && self.explorer_ready(c).await {
                        Some(Utc::now())
                    } else {
                        None
                    }
                };
                let db = async {
                    if times.db.is_none()
                        && status.is_none_or(|outcome| outcome.web)
                        && self.db_ready(c, &mut db_checks).await
                    {
                        Some(Utc::now())
                    } else {
                        None
                    }
                };
                let zip = async {
                    if times.zip.is_none()
                        && status.is_none_or(|outcome| outcome.zip)
                        && zip_published
                        && self.zip_ready(c, &mut zip_checks).await
                    {
                        Some(Utc::now())
                    } else {
                        None
                    }
                };
                let (e, d, z) = tokio::join!(explorer, db, zip);
                if let Some(channel) = channel {
                    for (name, key, time) in [
                        ("アセットエクスプローラー", "explorer", e),
                        ("キャラ・敵・ステージDB", "db", d),
                        ("KBCS用ZIP", "zip", z),
                    ] {
                        if let Some(time) = time {
                            let label = if self.mode.test() && key == "zip" {
                                "既存ZIP再検証成功"
                            } else {
                                "公開アクセス確認"
                            };
                            service
                                .test_message(
                                    channel,
                                    &format!("{}-ready-{key}", self.id),
                                    &format!("{name} · {label} +{}", elapsed(origin, time)),
                                )
                                .await;
                        }
                    }
                }
                times.explorer = times.explorer.or(e);
                times.db = times.db.or(d);
                times.zip = times.zip.or(z);
                if times.explorer.is_some()
                    && (times.db.is_some() || status.is_some_and(|outcome| !outcome.web))
                    && (times.zip.is_some() || status.is_some_and(|outcome| !outcome.zip))
                {
                    return times;
                }
            }
            tokio::time::sleep(Duration::from_secs(8)).await;
        }
    }

    pub(super) async fn timeline(
        &self,
        repo: &str,
        run: u64,
        origin: DateTime<Utc>,
    ) -> Vec<String> {
        let url = format!(
            "https://api.github.com/repos/{OWNER}/{repo}/actions/runs/{run}/jobs?filter=latest&per_page=100"
        );
        let response = self
            .http
            .request_bytes(Method::GET, &url, &self.headers, None)
            .await;
        let Some(jobs) = response
            .ok()
            .and_then(|body| serde_json::from_slice::<Jobs>(&body).ok())
        else {
            return vec![format!("{repo} · 工程タイムライン取得失敗")];
        };
        let mut lines = Vec::new();
        let summarize = |name: &str, start: Option<&str>, end: Option<&str>| {
            let start = start.and_then(parse_time);
            let end = end.and_then(parse_time);
            match (start, end) {
                (Some(a), Some(b)) => format!(
                    "{name}: +{} → +{}（所要 {}）",
                    elapsed(origin, a),
                    elapsed(origin, b),
                    elapsed(a, b)
                ),
                _ => format!("{name}: 時刻未取得"),
            }
        };
        for job in jobs.jobs {
            lines.push(summarize(
                &format!("■ {}", job.name),
                job.started_at.as_deref(),
                job.completed_at.as_deref(),
            ));
            for step in job.steps {
                if step.conclusion.as_deref() == Some("skipped") {
                    continue;
                }
                lines.push(summarize(
                    &step.name,
                    step.started_at.as_deref(),
                    step.completed_at.as_deref(),
                ));
            }
            if repo == "battlecats-apk" {
                let url = format!(
                    "https://api.github.com/repos/{OWNER}/{repo}/actions/jobs/{}/logs",
                    job.id
                );
                match self
                    .http
                    .request_bytes(Method::GET, &url, &self.headers, None)
                    .await
                {
                    Ok(bytes) => {
                        lines.extend(apk_details(&String::from_utf8_lossy(&bytes), origin))
                    }
                    Err(_) => lines.push("APK内部計測ログ: 取得できませんでした".into()),
                }
            }
        }
        let mut messages = Vec::new();
        let heading = format!("**{repo} · 工程別（検知からの時刻）**");
        let mut message = heading.clone();
        for line in lines {
            if message.encode_utf16().count() + line.encode_utf16().count() + 1 > 1800 {
                messages.push(std::mem::replace(&mut message, heading.clone()));
            }
            message.push('\n');
            message.push_str(&line);
        }
        messages.push(message);
        messages
    }
}

// GitHub supplies the timestamp of each stdout line. Only the explicitly
// emitted allowlisted structured measurement records are interpreted. Never
// forward logs, URLs, credentials or arbitrary messages to Discord.
fn apk_details(log: &str, origin: DateTime<Utc>) -> Vec<String> {
    let mut lines = Vec::new();
    let names = [
        ("expand_assets", "アセット展開"),
        ("build_engine", "検証エンジン準備"),
        ("acquire_apks", "APK取得全体"),
        ("extract", "APK署名検証・展開"),
        ("decrypt", "復号化"),
        ("verify-existing", "復号済みデータ検証"),
        ("build", "派生データ生成"),
    ];
    let span = |name: &str, a: DateTime<Utc>, b: DateTime<Utc>| {
        format!(
            "{name}: +{} → +{}（所要 {}）",
            elapsed(origin, a),
            elapsed(origin, b),
            elapsed(a, b)
        )
    };
    for line in log.lines() {
        if lines.len() >= 80 {
            break;
        }
        let Some((timestamp, body)) = line.split_once(' ') else {
            continue;
        };
        let Some(end) = parse_time(timestamp) else {
            continue;
        };
        if let Some(payload) = body.strip_prefix("KBC_TIMING ") {
            let Ok(v) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            let Some(name) = v["name"]
                .as_str()
                .and_then(|name| names.iter().find(|item| item.0 == name).map(|item| item.1))
            else {
                continue;
            };
            let times = v["startMs"]
                .as_i64()
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .zip(
                    v["endMs"]
                        .as_i64()
                        .and_then(DateTime::<Utc>::from_timestamp_millis),
                );
            if let Some((a, b)) = times.filter(|(a, b)| b >= a) {
                lines.push(span(name, a, b));
            }
            continue;
        }
        if !body.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(body) else {
            continue;
        };
        let Some(phase) = v["phase"].as_str() else {
            continue;
        };
        let name = match phase {
            "play_login" => "Google Play認証",
            "play_metadata" => "Play取得情報照会",
            "play_transport_complete" => "Rustダウンローダー全体",
            _ => continue,
        };
        if let Some(ms) = v["elapsed_ms"]
            .as_i64()
            .filter(|ms| (0..=3_600_000).contains(ms))
        {
            let start = end - chrono::TimeDelta::milliseconds(ms);
            lines.push(span(name, start, end));
        }
        if phase == "play_transport_complete" {
            if let Some(files) = v["report"]["files"].as_array() {
                for file in files.iter().take(64) {
                    let Some(name) = file["name"]
                        .as_str()
                        .and_then(|n| n.strip_prefix("jp.co.ponos.battlecats"))
                        .filter(|n| {
                            n.len() <= 100
                                && n.ends_with(".apk")
                                && n.bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                        })
                    else {
                        continue;
                    };
                    let Some(ms) = file["elapsed_ms"].as_u64() else {
                        continue;
                    };
                    let Some(bytes) = file["bytes"].as_u64() else {
                        continue;
                    };
                    let requests = file["recovery"]["requests"].as_u64().unwrap_or(0);
                    let resumes = file["recovery"]["resumed_responses"].as_u64().unwrap_or(0);
                    lines.push(format!(
                        "  {name}: {:.3}秒 / {:.2} MiB / GET {requests}回・再開 {resumes}回",
                        ms as f64 / 1000.0,
                        bytes as f64 / 1048576.0
                    ));
                }
            }
        }
    }
    if lines.is_empty() {
        lines.push("APK内部計測ログ: 該当する計測なし".into());
    }
    lines.insert(0, "■ APK内部工程（並列区間は合算しない）".into());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn elapsed_uses_detection_origin_and_preserves_seconds() {
        let a = parse_time("2026-12-19T00:00:00.125Z").unwrap();
        let b = parse_time("2026-12-19T00:01:03.500Z").unwrap();
        assert_eq!(elapsed(a, b), "1分03.375秒");
        assert!(valid_build("jp-160101-0123456789abcdef-fedcba9876543210"));
        assert!(!valid_build("jp-160101-0123456789abcdef-../unsafe"));
        let log = "2026-12-19T00:00:01Z KBC_TIMING {\"name\":\"decrypt\",\"startMs\":1797638400125,\"endMs\":1797638400500}\n2026-12-19T00:00:02Z ignored-secret";
        let parsed = apk_details(log, a);
        assert_eq!(parsed.len(), 2);
        assert!(parsed[1].starts_with("復号化:"));
        assert!(!parsed.join(" ").contains("ignored-secret"));
    }
}

