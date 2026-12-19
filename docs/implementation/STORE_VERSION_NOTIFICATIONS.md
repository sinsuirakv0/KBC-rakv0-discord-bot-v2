# ストア版アップデート通知

## 利用方法

AndroidとiOSは通知先・メンションRole・検知状態を分離する。

```text
o.push update android
o.push update android off
o.push update android role:<ロールID>
o.push update android role:<ロールID> del

o.push update ios
o.push update ios off
o.push update ios role:<ロールID>
o.push update ios role:<ロールID> del
```

すべて固定Bot管理者またはBotメンテナーだけが実行できる。Roleは先に`o.maint pushsetting <ロールID> add`で通知用Roleへ登録する。

### JP版の監視操作

| コマンド | 動作 |
| --- | --- |
| `o.bc-update` / `o.bc-update status` | 監視間隔、最後に確認できたGoogle Playの版を表示する。 |
| `o.bc-update detail` | 最終照会時刻と、失敗時は直近の状態も表示する。 |
| `o.bc-update fast` | 即時照会に切り替え、以後は5秒間隔。新版が確定した時点で30秒に戻る。 |
| `o.bc-update normal` | 30秒間隔に戻す。 |
| `o.bc-update test` | Google Playと公開JP版が同一の場合、現行版の取得・公開を実際に再実行する。検知・進捗は実行トークだけ。 |
| `o.bc-update set` / `o.bc-update unset` | 実行したチャンネルまたはスレッドをJP版の検知通知先に登録、または解除する。登録はサーバーごとに1件。 |

`fast`、`normal`、`set`、`unset`、`test` はBot管理者とBotメンテナーだけが実行できる。通知先はDiscord AdapterでBotの送信可否を確認し、既存のデータ保管先に保存する。同じトークに `o.push update android` の登録もある場合は既存の通知とロール設定を使う。

## 監視設計

Rust Coreの`NotificationService`がAndroidとiOSの監視を1本ずつ所有する。JP版はDiscordの受信キューやコマンドのHTTP枠を経由せず、専用の1照会枠で動く。確認済みイベントは別の配送処理へ渡し、Discordの送達や保存を待つ間もストア照会を続ける。通知先の有無にかかわらず通常は30秒間隔。iOSは通知登録があるときに5秒間隔で照会する。失敗時は15秒、60秒、300秒を上限側へ適用し、成功後は現在のモードの間隔に戻る。

- Android: Google Play公開Pageから起動時に`ds:5`のRPC情報を取得し、以後は小さい`batchexecute`応答から公開`versionName`を読む。RPCまたはschemaが変わった場合は公開Pageを再取得して1回だけ再試行する。
- iOS: Apple公式iTunes Search APIの日本向けLookupから`version`を読む。各照会へcache-busterを付ける。5秒間隔はAppleの案内する概ね20回/分以内の12回/分である。

候補Versionを見つけた時は同じSourceを即時にもう一度読み、一致した場合だけ確定する。`15.6.0`から`15.6.1`のような数値Segmentの増加だけを通知し、一時的な巻き戻りは通知しない。Androidだけ、またはiOSだけの更新は該当Platformだけへ通知する。

## 永続化と配送

Androidはprivate Data Repositoryの`state/store-versions.json`で最後に通知した版と高速モードを復元する。保存済みのAndroid版がない場合は、assetsの検証済みJP公開版を比較基準にする。iOSは最初の観測値を基準として保存する。通知Event IDはPlatformとVersionから作る。

更新時は既存Notification Runtimeを利用し、Event Record、送信前の`attempting`、Discord Action結果、`sent`を保存する。Androidのメモリ上の観測版は確認成立時に進め、永続の通知版は配送成功後に進める。一時的な送信失敗は配送タスクが再試行する。`attempting`の結果が不明な場合は既存仕様どおり調停を要求する。この監視とは独立した配布Workerで、確認済みイベントから共通のJP配布経路を開始する。

通知本文は次の形式とする。Androidでは2行目の`ios`を`android`へ、`App Store`とURLを`Google Play`とGoogle Play URLへ置き換える。KBC差分URLの`version`と`compare`は各Versionを`15.7.0 → 150700`の形式へ変換する。

```text
NEW Version
ios Ver.15.7.0
検知時刻: 2026/09/26(土) 12:34:56
KBC
https://kbc-rakv0.vercel.app/pages/asset-explorer/?dataset=Local&version=150700&compare=150600&view=diff&layout=grid&offset=200
App Store
https://apps.apple.com/jp/app/id547145938
※反映まで少し時間がかかります
```

## 既知の境界

Google Playには他社Appの公開Versionを取得する公式APIがないため、公開Pageが利用するRPC schemaへ依存する。schema変更はbackoff付きErrorとして扱い、誤ったVersionを通知しない。Apple側もStoreの公開反映より先に検知することはできない。したがって「配信後できるだけ早く」は満たすが、Store内部で公開される前の検知は保証しない。

## JP Android の読み取り専用照合

通常通知とは別に、公開ストア版と Android 通知の保存版を通常 60 秒間隔で
比較します。稼働ログの `bc-update-shadow` に初回・変化・15 分ごとの状態を
記録します。保存版がない環境は `no-baseline`、取得が一致しない場合は
`store-unconfirmed` です。版の先行を報告する前にストア版を再確認します。
ログは Bot の既存通知の保存版との比較であり、旧 GitHub Actions の結果とは
別途、版と時刻を照合します。

この照合はログ出力専用です。Android の検知通知とモード切替は `o.bc-update` の監視が担当します。
ログ照合を停止するには `BC_UPDATE_SHADOW=off` を指定して再起動します。


## JP配布と現行版の再公開テスト

`BC_UPDATE_ACTIONS_TOKEN` に `battlecats-apk`、`KBC-rakv0-assets`、`kbc-web` の Actions read/write 権限を持つトークンを実行環境で設定する。既存の通知保存用Tokenとは分離する。未設定なら配布だけが失敗し、通常の更新検知通知は継続する。

本番・テストともにRustの `notification/jp_pipeline.rs` の固定3本を利用する。

1. APKの `download-battlecats.yml`：対象版を確認、取得、検証、assetsへ公開。
2. KBCS用ZIPの `publish-integrated.yml`（assets側）：検証済みの同じbuildIdでフル・差分ZIPを生成し、Releaseを公開。
3. Webの `verified-jp-db.yml`：同じ公開世代を通常の変換器で生成・独立検証し、mainへの公開を試みる。

Botは3本すべてに同時にdispatchし、run IDを並行監視する。APKが検証済み候補commitをstage refへ送るとZIPが包装・検証を開始し、ZIP検証完了のreceiptを受けてAPKはmainへpushする。ZIPはmain昇格を確認してReleaseを公開し、Webはそのreceiptを確認して先行準備済みのCLIで処理を再開する。receiptは固定3ブランチのready.jsonで、updateId、版、buildId、revision、テスト区分が一致した場合だけ利用する。関連runの失敗時は残りを停止する。コマンド応答や検知通知を待ってStore監視を止めない。旧定期経路は復旧用として残す。ステータスは `o.bc-update detail` でも確認可能で、WebのActions成功とCloudflareの配信完了は別である。Botの再起動を跨ぐ配布runの自動再開は未実装。

並行配布では `parallel_pipeline=true` を共通指定し、テストは `test_rebuild=true` だけを切り替える。APKの版とdatasetId・buildIdが既存公開版と同じことを確認し、データが同じでもZIPとWebを再生成する。実際の公開を行い、Git差分がない場合は不要なcommitを作らない。ZIPの既存版は元の比較元で再生成し、既存の全ZIPとmanifestのsize・SHA256に完全一致することを検証する。既存Releaseを再利用し、同じversionCodeの新ReleaseやZIPを重複作成しない。解析資料用の準備タグはテストから作らない。

テスト通知は通常の購読一覧・ロール・検知版の永続状態を使わず、実行トークへ明示的に送信する。テスト実行による通常通知先の変更はない。
