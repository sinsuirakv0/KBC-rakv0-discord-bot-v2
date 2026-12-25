# グランドアビスボーダー通知（共通の読取専用データ源）

- `o.abyssborder [jp|en|kr|tw]` は指定地域の最新結果。地域省略時はJP。取得成功から10分未満は共通JSONのキャッシュを表示する。
- `o.abyssborder set [jp|en|kr|tw]` / `del [jp|en|kr|tw]` は現在チャンネル（LINE: OCトーク）の地域別定期送信登録 / 解除。BOT管理者のみ。地域を先に書く形式も対応。LINEは `!` prefixにも対応、通常Talkは表示のみ。
- 各地域で開催中・最新の観測がある場合、JST毎時00分に1回だけ送信。新規観測が間に合わない場合は同じ開催の直近結果を取得日時付きで送信する。01分以降の遅延送信を行わない。同じ時刻枠を再起動時に重複送信しない。
- 開催期間外・未計測時は通知しない。登録先を保持したまま待機し、毎時00分に共通JSONを確認して開催再開時に自動復帰する。地域ごと独立し、通信失敗を期間外と誤認しない。
- Webの確認対象と同じ100、90、80、70、60、50、40、30、20、10、5、4、3、2、1%。残キャラは編成中10体を除く。
- 同一ランキングID内の比較用スナップショットが50〜70分前の場合は実際の経過分数を表示し、階層・キャラ数それぞれを比較（▲・▼・±0）。比較値がない場合は差分なし。
- Botは共有HTTPサービスを通じてGETだけを行う。公式ランキングへのスコア登録やアカウント作成は行わない。

## データ供給との境界

既定の共通APIは `https://kbc-rakv0.pages.dev/api/ranking/abyss-border`。環境変数 `KBC_ABYSS_BORDER_URL` は任意の上書き設定。APIは開催情報と公開済みの観測結果を返し、未公開の観測値は生成しない。以下は仕様のフィクスチャであり現在値ではない。

```json
{
  "regions": {
    "jp": {
      "active": true,
      "snapshot": {
        "rankingId": 123,
        "current": {"observedAtMs": 1800000000000, "borders":[
          {"percentile":10,"floor":28,"remainingCharacters":13}
        ]},
        "previous": {"observedAtMs": 1799996400000, "borders":[
          {"percentile":10,"floor":26,"remainingCharacters":10}
        ]}
      }
    },
    "en": {"active": false, "snapshot": null},
    "kr": {"active": true, "snapshot": null},
    "tw": {"active": false, "snapshot": null}
  }
}
```

4地域のキーとactiveは必須。active=falseは期間外でsnapshot=null、active=trueかつsnapshot=nullは開催中・未計測。observedAtMsは実際の観測完了時刻（Unixミリ秒）、rankingIdはその地域の開催ID。公開元は地域ごとに観測時刻付きのスナップショットを公開する。手動の更新確認は最新の共通JSONを読むだけで、スキャンの起動はしない。異なる開催の結果はpreviousへ含めない。不明値はnull、未確定の行は省略可。環境変数未設定時は既定URLが使われる。

Discordでは既存NotificationService・Guild設定Storage・配送記録を共用する。BorderSourceはServiceとCommandから同じ4地域分の有限キャッシュを参照する。

## 検証
4地域コマンド・開催期間外表示・差分計算の2テストをRust 1.98.0で確認。共通JSONの本番公開・実トークへの送信・公式ランキングへの通信は未実施。

## Web共有キー
Discord Bot v2とのDMでBOT管理者のみが `o.abyssborder key` を実行できる。既存 `URLKEY_SECRET` を既存クラブ用とは別用途のHMAC-SHA256に用いて、2時間有効の専用キーを発行する。サーバー内ではキーを表示しない。Webの共有JSON自動保存欄へ入力し、通常の手動ボーダー確認完了時に更新を依頼する。ランキングへの追加送信は行わない。
