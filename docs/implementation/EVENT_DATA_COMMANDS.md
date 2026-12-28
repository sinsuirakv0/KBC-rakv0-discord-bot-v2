# 外部Data Command実装

## 対象

Rust Coreへ`item`、`sale`、`gatya`を移植した。TypeScript Discord AdapterにはCommand固有処理を追加していない。

```text
messageCreate
→ CommandRuntime
→ item / sale / gatya Command
→ Command固有DataSource
→ 共有HttpService
→ parse・validate・format
→ CommandOutput（最大32 Action）
→ Action Queue
```

## 共通部品

2026-10-29。storageVersion=2は共通resolverが数字版の生成物とjp/Integrated-dataへ解決する。sale/gatya/skdの既存logical URLを維持し、本文を統合先から取得してhash照合する。[現行の保存契約と互換処理](../../crates/kbc-core/docs/ASSET_PLATFORM.md)。

2026-10-22。saleのAll_day_event.tsv / Mission_Name.csv、gatyaとskdのGatyaData_Option_Set*.tsvも、assetsのcurrentと採用元索引で新配置へ解決する。各CommandのHTTP Clientや取得ループは追加せず、共有HttpServiceで対応する。[関数・hash検証・上限](../../crates/kbc-core/docs/ASSET_PLATFORM.md)。

- `services/http.rs`: Client再利用、同時実行permit、timeout、status、Response size、UTF-8を検証する。
- `services/clock.rs`: 現在時刻をCommandへ注入し、DiscordやHTTPから時刻取得を分離する。
- `commands/common/schedule.rs`: event header日時の検証、JST表示、曜日、期間、time blockを共有する。
- `commands/common/output.rs`: Discord messageをUTF-16 1800単位で分割し、必要ならcode fenceを付けて`CommandOutput`へ追加する。

## Commandの分割

各Commandは必要な範囲だけ`mod.rs`、`data_source.rs`、`model.rs`へ分ける。

- `mod.rs`: 引数解釈、検索、表示整形、出力順序
- `data_source.rs`: URL、並列取得、JSON・CSV・TSVのparseと入力検証
- `model.rs`: Remote JSONとCommand内dataの型

DataSourceは共有`HttpService`だけを受け取る。CommandはDataSourceと`Clock`を受け取り、Runtime全体やContent Catalogを参照しない。

## Error

取得・parse・data検証の詳細は標準Errorへ記録し、Discordには旧版互換の`❌ データ取得に失敗しました`だけを返す。HTTP 404を許容するのは、`gatya`の任意名称Fileだけである。

出力が32 Actionを超えた場合はCommand実行失敗とし、Runtimeが`❌ コマンドの実行に失敗しました`へ置き換える。

## 現在の制限

`sale <文字列>`は旧版と同じ検索結果一覧を返す。結果が9件以下の場合にReactionを付け、30秒待ち、選択結果の詳細を返す部分は未実装である。この処理は`reactionAdd`を跨ぐため、Phase 9のSession Managerへ移す。

Cacheはない。1回のCommand内では`tokio::try_join!`で必要Fileを並行取得するが、Bot全体のHTTP同時実行数は共有Semaphoreで制限される。

## 激レアの表示修正（2026-10-07）

gatyaのformat_ratesへsuper_rare（激レア）を追加。モデルとJSONには存在していたため、取得・確率計算の変更は不要だった。レアと超激レアの間に表示し、0を省略する既存規則を維持する。レア6970・激レア2500・超激レア500・伝説レア30の回帰確認が通過した。LINE移植版にも同じ修正を適用した。

## userrank（2026-12-28）

`o.userrank` は報酬の範囲一覧を表示。既存ut等と同じ1〜9の数字リアクションで確定し、◀️/▶️で一覧のページを切り替える。本人だけが60秒以内に選択可能。`o.userrank p1` または `o.userrank 100〜2000`（両端含む）で直接表示でき、単独ランクにも対応。報酬ページの境界は2,000ランク単位（先頭・末尾を実データで調整）。空のページは提示しない。報酬本文は共有push_chunkedでコードブロックに分割する。

`UserRankCommand::execute` → `fetch` → `model::Data::parse` → 一覧のPickerまたはdetail。Pickerは既存Session Managerで選択・終了・編集を行い、確定時にfetchを再実行。公開中の `jp/Integrated-data/Data/rankGift.csv`、`res/GatyaitemName.csv`、`res/rankGiftMessage.tsv` を共通HttpService経由で毎回再取得し、キャッシュは作らない。報酬ID/数量のペアを終端-1まで取り出し、ランク昇順に並べる。通常IDは名称CSVの0始まり行、特殊IDは同じランクの達成文から上限・コンボ解放を読み、不明IDは数値で表示する。LINE版とページ・名称解釈を揃える。Adapter、Protocol、依存ライブラリの変更なし。

実アセット確認: 355報酬ランク、10〜30000、15ページ。特殊報酬53行を解釈。既存GitHub ActionsのRust整形・Clippy・workspaceテスト・TypeScript型検査・Protocol差分確認は成功。実Discord反応・送信は未確認。
