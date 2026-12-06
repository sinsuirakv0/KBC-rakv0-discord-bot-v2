## JP v16.0.4 ARM64 との対応

- project::parse_animationは0046ece0に合わせてヘッダーの先頭3整数とキーを原本順に保持する。ver.0ではpower=0。原本の最終キー、0046f0fcの有限総数・無限の区別、Botの表示用区間を独立して保持する。
- evaluate::integer_poseは全トラックを反映してから親グラフを検査する。-1は根として有効。evaluate_trackは原本順の左閉右開区間を選び、easing=2はpowf→sqrt→mul_add→truncで0046ff24と0046ff40を再現する。calculate_transformsは親→子の順。根の平行移動にはアニメーションの加算値を渡す。
- layout::packet_boundsは可視UV矩形の角と対角線の交点をraster::quad_pointで投影する。raster::draw_quadも0,1,3 / 2,3,1で4頂点を使用し、厳密に平行四辺形の場合は従来のアフィン経路を使う。α=0は乗算も省略。
- PNG・MP4・GIFは同じ描画パケットとRasterizerを使用する。ルーノスの原本はKBC_MOTION_TEST_ASSETSにImageDataディレクトリを指定して、cargo test -p kbc-core original_attack_key_boundaries -- --ignored で検証できる。端末上のGPUとBotの最終画素の一致は未確認。

## 無効cutと符号付き描画α

`project::parse_animation` は `0046f0fc` に合わせて有限時間の終端計算をW幅で行う。範囲外cutは読み込み可能とし、`evaluate::calculate_part_transform` で継承値を更新してから前回の行列を保持する。非描画グループ-1は行列を更新する。該当素材はシーク時に先行フレームも評価し、子への継承を復元する。トラックの存在しない部品への参照はパーサーで検査する。

頂点まではW/X幅の演算と単精度の積和を使う。255基準のαは符号付きのまま描画パケットに渡し、0で描画を省略する。CPUラスタライザーへ渡す値はtiny-skiaの許容範囲に収める。Botの素材契約は1枚のスプライトとimgcut。特殊テクスチャの参照先と端末の最終画素はKBCSのARM64比較器が扱う範囲と異なる。
