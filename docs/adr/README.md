# 設計判断の記録

| 番号 | 題名 | 状態 |
|---|---|---|
| 0001 | [DMG の検証で一時的な競合だけを再試行する](0001-dmg-verification.md) | 採用 |
| 0002 | [ライブ変換を未確定のまま表示し、次の入力で読みの編集に戻す](0002-live-conversion.md) | 採用 |
| 0003 | [推論が遅れたときは一時的に並列数を下げる](0003-inference-threads.md) | 採用 |
| 0004 | [文全体を先に評価し、表記が変わらなければ文節を採点する](0004-segment-fallback.md) | 採用 |
| 0005 | [再接続時に未変換の読みとカーソル位置を復元する](0005-restore-cursor.md) | 採用 |
| 0006 | [mise のロック対象を開発と CI で使う 4 環境に固定する](0006-mise-lock-platforms.md) | 採用 |
| 0007 | [macOS のビルドと導入テストを同じランナーで実行する](0007-macos-runner.md) | 導入テストは [0012](0012-pkg-install-runner.md) で変更 |
| 0008 | [サジェストを表示できる打鍵だけで予測を求める](0008-prediction-requests.md) | 採用 |
| 0009 | [監視中の辞書の差分解析を既知のファイルに限る](0009-monitored-index.md) | 採用 |
| 0010 | [文書の反映を確認したら全文探索と採点を続けて進める](0010-ack-sentence-search.md) | 採用 |
| 0011 | [全文探索用の Mozc を休止時に解放する](0011-probe-lifetime.md) | 採用 |
| 0012 | [PKG の導入を署名に使っていない Mac で検証する](0012-pkg-install-runner.md) | 採用 |
| 0013 | [Windows の更新時に実行中のエンジンが使うファイルを照合する](0013-windows-engine-image.md) | 照合の方法を [0043](0043-windows-setup-commands.md) で変更 |
| 0014 | [導入時の初回接続を両 OS で最大90秒待つ](0014-engine-startup.md) | 採用 |
| 0015 | [macOS の更新はエンジンの応答を確認するまで復元可能にする](0015-macos-update.md) | 採用 |
| 0016 | [プロジェクト辞書の自動反映と管理操作を CLI から使えるようにする](0016-project-cli.md) | 採用 |
| 0017 | [Windows で未確定の文字がある間だけページ送りと変換・無変換を扱う](0017-conversion-keys.md) | 採用 |
| 0018 | [正式版に同梱した Tsumugi を Hugging Face でも配布する](0018-tsumugi-hub.md) | 採用 |
| 0019 | [入力のない間に行う履歴の保存だけを最大10秒待つ](0019-idle-sync.md) | 採用 |
| 0020 | [学習の変更を同期してから読みごとに公開する](0020-learning-journal.md) | 採用 |
| 0021 | [Windows で異常終了の記録を残さない](0021-crash-records.md) | 採用 |
| 0022 | [サンドボックスの中のアプリには変換だけを提供する](0022-sandboxed-hosts.md) | 採用 |
| 0023 | [候補の選択に入力欄の種類を添える](0023-selection-privacy.md) | 採用 |
| 0024 | [Windows の学習の除外を、更新で変わるパスにも効かせる](0024-windows-learning-exclusions.md) | 採用 |
| 0025 | [公開前に学習環境と同梱モデルを照合する](0025-tsumugi-release-check.md) | 採用 |
| 0026 | [正式版の試行と本番で同じ版更新を検証する](0026-release-version-check.md) | 採用 |
| 0027 | [ライブ変換の仮表示を Tsumugi で見直す](0027-live-refinement.md) | 採用 |
| 0028 | [奏の設定から Windows のキーボードの詳細設定を開く](0028-advanced-keyboard-settings.md) | 採用 |
| 0029 | [読みの組み立てとかな漢字変換を Rust で分離して評価する](0029-rust-conversion.md) | 採用（評価経路） |
| 0030 | [ローカル検証版で Rust 変換器を入力エンジンにつなぐ](0030-rust-engine-preview.md) | [0031](0031-rust-only.md) で通常版に移行 |
| 0031 | [通常版のかな漢字変換を Rust に一本化する](0031-rust-only.md) | 採用 |
| 0032 | [辞書生成時に予測索引を作り、全文候補に連語の優先順位を付ける](0032-ranking-and-startup.md) | 採用 |
| 0033 | [同じ文にある別の連語を候補の順位に反映する](0033-disjoint-phrases.md) | 採用 |
| 0034 | [配布辞書の検証に使った一時領域を起動時に解放する](0034-dictionary-scratch.md) | 採用 |
| 0035 | [入力開始から文書への反映までの制限を学習に適用する](0035-learning-scope.md) | 採用 |
| 0036 | [既存の連語が候補にない場合だけ補助の連語を使う](0036-supplementary-phrases.md) | 採用 |
| 0037 | [Apple Silicon で探索と全文採点の計算順をそろえる](0037-apple-silicon-scores.md) | 採用 |
| 0038 | [macOS で未確定文字を読み戻せないときは範囲とカーソルを照合する](0038-marked-substring.md) | 不一致の扱いを [0052](0052-marked-text-readback.md) で拡張 |
| 0039 | [起動時に開けなかったファイルを、入力のない間に読み直す](0039-read-again.md) | 採用 |
| 0040 | [診断ログを書けないときの置き場を決める](0040-log-places.md) | 採用 |
| 0041 | [macOS で接続できなくなったエンジンを終了させる](0041-unix-listener.md) | 採用 |
| 0042 | [設定とユーザー辞書の変更を、ほかの入力欄を待たずに反映する](0042-no-wait-for-other-input.md) | サジェストの扱いを [0054](0054-withdrawn-candidates.md)、辞書を保存する時期を [0055](0055-dictionary-save.md) で変更 |
| 0043 | [Windows の利用者ごとの準備をエンジンの実行ファイルで行う](0043-windows-setup-commands.md) | 採用。[0056](0056-await-engine.md) で応答の確認を追加 |
| 0044 | [AI 変換に対応しない CPU を、設定を保存する前に見分ける](0044-inference-cpu.md) | 採用 |
| 0045 | [結合テストを3つの OS の CI で実行し、どこでも動かないテストを検査で見つける](0045-contracts-in-ci.md) | 採用 |
| 0046 | [プロジェクト辞書の読み込みを、入力の受け付けと設定の保存から切り離す](0046-project-loading.md) | 解除の応答を [0053](0053-revocation-cleanup.md) で変更 |
| 0047 | [更新日時がわずかにずれた学習の追記を読み込み、保存の失敗を利用者に伝える](0047-learning-journal-restore.md) | 採用。[0058](0058-learning-queue.md) で待ち行列の扱いを追加 |
| 0048 | [学習の記録が上限に達したら、古い記録を新しい記録と入れ替える](0048-learning-limit.md) | 採用 |
| 0049 | [入力 DLL の panic をアプリに届かせず、場所だけをエンジンに知らせる](0049-frontend-panic.md) | 採用 |
| 0050 | [更新で移されたプログラムを、起動したときの場所で見分ける](0050-moved-programs.md) | 採用 |
| 0051 | [処理が長引くエンジンは、新しい要求をすぐ断り、終わらなければ起動し直す](0051-engine-liveness.md) | 採用 |
| 0052 | [macOS で未確定文字の表示直後と次の編集前の応答を比べる](0052-marked-text-readback.md) | 採用。部分確定直後の選択範囲は [0059](0059-long-composition.md) で変更 |
| 0053 | [承認の解除の後片付けで、ほかの承認の変更を待たせない](0053-revocation-cleanup.md) | 採用 |
| 0054 | [表示中の候補が使えなくなったら、何も確定せずに取り下げる](0054-withdrawn-candidates.md) | 採用 |
| 0055 | [ユーザー辞書を管理用のスレッドで保存し、置き換わったファイルを上書きしない](0055-dictionary-save.md) | 採用 |
| 0056 | [導入した版のエンジンが応答するまで、準備の成功を伝えない](0056-await-engine.md) | 採用 |
| 0057 | [macOS と Linux でも、同じデータディレクトリを使うエンジンを1つに限る](0057-data-directory-lock.md) | 採用 |
| 0058 | [保存が詰まって捨てた学習を、保存の失敗として伝える](0058-learning-queue.md) | 採用 |
| 0059 | [長文でも打ちかけのローマ字とカーソル以降の文字を残す](0059-long-composition.md) | 採用 |
| 0060 | [基礎辞書にない読みを奏の語彙で補う](0060-kanade-vocabulary.md) | 採用 |
| 0061 | [ローマ字の nn で「ん」を区切る](0061-romaji-nasal.md) | 採用 |
