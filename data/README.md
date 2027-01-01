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
