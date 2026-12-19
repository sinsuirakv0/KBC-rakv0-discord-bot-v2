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
| `o.bc-update set` / `o.bc-update unset` | 実行したチャンネルまたはスレッドをJP版の検知通知先に登録、または解除する。登録はサーバーごとに1件。 |

`fast`、`normal`、`set`、`unset` はBot管理者とBotメンテナーだけが実行できる。通知先はDiscord AdapterでBotの送信可否を確認し、既存のデータ保管先に保存する。同じトークに `o.push update android` の登録もある場合は既存の通知とロール設定を使う。

## 監視設計

Rust Coreの`NotificationService`がAndroidとiOSの監視を1本ずつ所有する。JP版はDiscordの受信キューやコマンドのHTTP枠を経由せず、専用の1照会枠で動く。確認済みイベントは別の配送処理へ渡し、Discordの送達や保存を待つ間もストア照会を続ける。通知先の有無にかかわらず通常は30秒間隔。iOSは通知登録があるときに5秒間隔で照会する。失敗時は15秒、60秒、300秒を上限側へ適用し、成功後は現在のモードの間隔に戻る。

- Android: Google Play公開Pageから起動時に`ds:5`のRPC情報を取得し、以後は小さい`batchexecute`応答から公開`versionName`を読む。RPCまたはschemaが変わった場合は公開Pageを再取得して1回だけ再試行する。
- iOS: Apple公式iTunes Search APIの日本向けLookupから`version`を読む。各照会へcache-busterを付ける。5秒間隔はAppleの案内する概ね20回/分以内の12回/分である。

候補Versionを見つけた時は同じSourceを即時にもう一度読み、一致した場合だけ確定する。`15.6.0`から`15.6.1`のような数値Segmentの増加だけを通知し、一時的な巻き戻りは通知しない。Androidだけ、またはiOSだけの更新は該当Platformだけへ通知する。

## 永続化と配送

Androidはprivate Data Repositoryの`state/store-versions.json`で最後に通知した版と高速モードを復元する。保存済みのAndroid版がない場合は、assetsの検証済みJP公開版を比較基準にする。iOSは最初の観測値を基準として保存する。通知Event IDはPlatformとVersionから作る。

更新時は既存Notification Runtimeを利用し、Event Record、送信前の`attempting`、Discord Action結果、`sent`を保存する。Androidのメモリ上の観測版は確認成立時に進め、永続の通知版は配送成功後に進める。一時的な送信失敗は配送タスクが再試行する。`attempting`の結果が不明な場合は既存仕様どおり調停を要求する。このコマンドの稼働範囲は公開版の監視とDiscord通知。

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
