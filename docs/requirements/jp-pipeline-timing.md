# JP更新計測
- 起点は本番の検知イベントのUTC時刻、テストは現行版の二重照会を終えた擬似検知。受付から擬似検知までの待ち時間も別表示。
- 同一updateIdのcandidate / zip-published receiptから対象のbuildId・revisionを固定。
- Explorer: Pagesの通常catalogが候補revisionを指し、そのLocal一覧APIが取得可能。
- DB: Pagesのビルド済みready.jsonから各検索JSONのSHA-256を確認し、実際の全JSONをストリーミング照合。配布IDを静的公開マーカーにも含めるため、テストも実際のPages再配備を確認する。
- KBCS: latest release manifestが対象版・buildIdを指し、全フルZIPの公開URLから先頭4バイトを取得し、サイズを確認。全量転送完了の測定ではない。
- テストのExplorer/DBは配布IDを更新した現行版再公開。公開済みZIPは不変のまま、再検証完了後に公開URLを確認する。
- 3 workflowのjob/step時刻はGitHub Actions APIの実時刻を使用、飛ばされたstepは除外。Discordの文字数上限以下に分割。
- 8秒間隔＋通信時間でポーリング。未確認は未確認表示、成功扱いしない。全workflow完了後10分で公開確認終了。既存の排他・署名検証を維持。
- APK内部の構造化ログだけを許可リストで取得し、並行準備、認証、ファイル転送、復号・検証を表示。生ログ・トークン・URLは出力しない。
