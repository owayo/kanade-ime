# 同梱ソフトウェアとデータの出典

Kanade 独自のソースコードは [MIT ライセンス](../LICENSE)です。同梱するコードや辞書の利用条件を確かめるときは、[配布物に収める告知の原文](third-party.md)から各ソフトウェアの版、著作権表示、ライセンスの保存先をたどれます。

## アプリと辞書

| 用途 | 主なソフトウェアとデータ | 告知の確認先 |
|---|---|---|
| かな漢字変換の辞書 | Mozc 3.35.6354 の辞書データ 00〜09、連接表、単漢字の読み | [ライセンス](../data/LICENSE.mozc)、[辞書の告知](../data/NOTICE.dictionary.txt) |
| 分かち書きと文章の確認 | hasami、noslop、IPAdic | ライブラリの告知、[辞書の固定情報](../locks/dictionary.lock.toml)と辞書付属の告知 |
| 読みから英字への変換 | SudachiDict | 配布物の `SudachiDict-LEGAL.txt` と Apache License 2.0 |
| 絵文字の読み | emojibase-data、emoji-ja、emojilib、Unicode、CLDR | [データごとの告知](../crates/kanade-emoji/data/notices) |
| 設定画面 | GPUI と入力欄のサンプルを基にしたコード | [Apache License 2.0](../crates/kanade-ui/LICENSE-APACHE) |
| プロジェクト辞書 | astro-sight | macOS アプリ内の `ANALYZER_LICENSES.md` |
| モデルの実行 | llama.cpp、llama-cpp-sys-2 | 配布物の `CARGO_LICENSES.md` |
| Windows のセットアップ | WiX Burn | [Microsoft Reciprocal License と告知](../packaging/windows/WIX-LICENSE.txt) |

## Tsumugi の学習データ

インストーラーには学習済みモデルを同梱しています。学習に使った文章は収録していません。モデルの利用には[専用のライセンス](tsumugi-license.md)が適用されます。

| 文章の種類 | 出典 |
|---|---|
| 百科事典の記事 | 日本語版 Wikipedia |
| 例文と日常会話 | Tatoeba の日本語例文、RealPersonaChat の発話 |
| 文学作品 | 青空文庫のうち著作権の保護期間が終わった作品 |
| 法令 | e-Gov 法令検索 |
| 合成例 | 学習用に生成した文、人名や敬称などを文型に当てはめた例文 |

hasami と辞書で読みを付け、比較する表記には Mozc の辞書から取り出したものを使いました。Tsumugi 26.12.101 では同音語の合成例を追加して一部の文字の埋め込みを調整しました。

[出典ごとの条件と対象データ](third-party.md#tsumugi-training-data)には、使ったデータの版や件数、評価用に除外した範囲を記載しています。[Tatoeba の投稿者一覧](third-party.md#tatoeba-contributors)も原文に掲載しています。
