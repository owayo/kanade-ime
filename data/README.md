# 変換辞書の出典と再生成

[Google Mozc 3.35.6354 の公開辞書](https://github.com/google/mozc/tree/0136c35782536cb43d710575c311cd4185982738/src/data/dictionary_oss)から、連接費用表と `dictionary00.txt` から `dictionary09.txt` までの 10 ファイルを使った。奏の変換器が読みごとに見出しをまとめ、接続 ID、費用、表記を保存する。収録語数は 1,289,014。利用条件は [配布元のライセンス](LICENSE.mozc)と [IPAdic・沖縄辞書の告知](NOTICE.dictionary.txt)を参照。

通常ビルドは同梱した `kanade.knd.gz` を展開する。`kanade.knd.sha256` は展開後のファイル全体の SHA-256。辞書内の末尾 32 バイトは、その手前までの SHA-256。

## 原資料から再現する

上記の版の `src/data/dictionary_oss` を `SOURCE` に指定する。空の作業ディレクトリへ出力してから現行版と比較する。

```sh
out=$(mktemp -d)
mise exec -- cargo run --locked --release -p kanade-converter --example build_dictionary -- "$SOURCE" "$out/kanade.knd"
gzip -dc data/kanade.knd.gz | cmp - "$out/kanade.knd"
shasum -a 256 "$out/kanade.knd"
```

更新時は出典、告知、語数、回帰試験の結果を確認する。`gzip -n -9 -c` で時刻と名前を省いた圧縮ファイルを作り、展開後のハッシュと一緒に更新する。

[評価例](../eval/upstream/)の 2 ファイルは同じ版の [quality_regression_test](https://github.com/google/mozc/tree/0136c35782536cb43d710575c311cd4185982738/src/data/test/quality_regression_test) から取得した。評価用にのみ使用する。既存の個人辞書を扱う [保存形式](../crates/kanade-session/src/storage.rs) は同じ版の user_dictionary_storage.proto をもとに生成した Rust の型を引き継いでいる。

単漢字の追加候補は同じ版の [single_kanji.tsv](https://github.com/google/mozc/blob/0136c35782536cb43d710575c311cd4185982738/src/data/single_kanji/single_kanji.tsv) を使う。通常の語彙と重複する表記は候補に追加しない。

## 予測索引と連語

同じ生成コマンドで `kanade.idx` も作る。ファイルには辞書の SHA-256、各読みの親、予測候補の上位 9 語を範囲ごとに収める。辞書の再生成時は `cmp "$out/kanade.idx" data/kanade.idx` で比較する。配布物の展開時にも索引を再生成して照合する。索引は実行ファイルに埋め込む。

上記の公開辞書から次の 2 ファイルを変更せずに収録した。`collocation.txt` は連語の表記に使う。`aux_dictionary.tsv` のうち、元の読みと同じで費用の補正値が負の行を優先する。補正値がゼロの行は順位に使わない。

| ファイル | SHA-256 |
|---|---|
| [collocation.txt](collocation.txt) | `45fe60749f79e44bd7255b771522e963fd9d2a54005e4b2cf19d5e8204253812` |
| [aux_dictionary.tsv](aux_dictionary.tsv) | `8103d07c4eb18892282983299cbb20284a0f74bc596dda63831787b69aa7ce6c` |

[phrases.txt](phrases.txt) は奏で作成した連語と複合語の表記集。仕事、家事、天候や体調などについて、同音の動詞や名詞を使い分ける手掛かりとなる語の組み合わせを収めた。活用する語は語幹などの共通部分までを使う。複数の連語の扱いは[設計判断 0033](../docs/adr/0033-disjoint-phrases.md)に従う。用例を増やすときは同音の別表記を誤って優先しないか、両方の文脈で確かめる。

[supplementary-phrases.txt](supplementary-phrases.txt) は交通、暮らし、自然などの話題で使う補助の連語 1,179 件。AI で生成した表記から、既存の連語や補助表の短い表記を含むものを除いた。個人の入力履歴は使っていない。[設計判断 0036](../docs/adr/0036-supplementary-phrases.md) のとおり、候補のどれにも既存の連語がないときだけ使う。
