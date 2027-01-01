# Kanade IME の開発

[設計判断の記録](adr/README.md)

かな漢字変換は、ワークスペースの Rust クレートがエンジンの中で処理します。[変換の仕組みと評価方法](rust-conversion.md)

## 開発環境

Git と mise を用意します。Rust、Python、Make、CMake、Ninja、プロジェクト解析器の版は [mise.toml](../mise.toml) で固定しています。[依存の更新](usage.md#依存の更新)には、別途 PATH に用意した depup を使います。

ツールを更新したら `mise lock --check` で [mise.lock](../mise.lock) を検証します。ロックの対象は Linux x64、macOS の Apple Silicon と Intel、Windows x64 です。[対象を選んだ理由](adr/0006-mise-lock-platforms.md)

- macOS では Xcode が必要です。
- Windows では Visual Studio の C++ ビルドツール、Windows SDK、LLVM を用意します。推論ワーカーの llama.cpp は Visual Studio の版にかかわらず clang-cl でビルドします。[ビルド方法と測定結果](llm.md#building-the-worker-on-windows)

```bash
git clone https://github.com/owayo/kanade-ime.git
cd kanade-ime
```

### 依存の確認

Rust の最低対応版は 1.100.1 です。CI は `mise exec -- python .github/scripts/check_msrv.py` で、`Cargo.toml` の `rust-version`、`mise.toml` の固定版、実際のコンパイラの版が一致することを確認し、`cargo check --locked --workspace` を実行します。Rust を更新するときは両ファイルの版をそろえてください。

CI と毎週月曜の検査で、全機能を有効にした依存を [deny.toml](../deny.toml) と照合します。Linux と Windows では `mise run check-dependencies` で同じ検査を実行できます。取得元は crates.io と指定した Git リポジトリに限り、Git の依存はタグかコミットを指定して `Cargo.lock` に固定します。

ライセンスの例外はクレート名と版を指定し、更新のたびに見直します。公開済みのセキュリティ情報を確認して一時的に対応を保留する場合は、`[advisories]` の `ignore` に ID と理由を記載します。理由には見直す条件も含めてください。

## 開発コマンド

<!-- standard:dev:start -->
[mise](https://mise.jdx.dev/) が必要です。ツールの版は `mise.toml` で固定しています。

```bash
make setup   # ツールチェーン (mise) と依存を取得する
make ci      # CI と同じ検査 (書き換えない)
```

| コマンド | 説明 |
|---|---|
| `make setup` | ツールチェーン (mise) と依存を取得する |
| `make build` | デバッグ版をビルドする |
| `make release` | リリース版をビルドする |
| `make bundle` | リリース版をアプリにまとめる |
| `make dev` | デバッグ版のアプリを起動する |
| `make run` | リリース版のアプリをインストールして起動する |
| `make test` | テストを実行する |
| `make lint` | clippy を警告ゼロで通す |
| `make fmt` | コードを整形する (書き換える) |
| `make fmt-check` | 整形済みかを確かめる (書き換えない) |
| `make check` | 整形と静的検査 (書き換えない) |
| `make ci` | CI と同じ検査 (書き換えない) |
| `make install` | リリース版のアプリを INSTALL_DIR に入れる |
| `make uninstall` | INSTALL_DIR からアプリを取り除く |
| `make clean` | ビルド成果物を消す |

`make` でターゲットの一覧を表示します。リリースは GitHub Actions で行います (**Actions → Release → Run workflow**)。
<!-- standard:dev:end -->

アプリのバンドル、署名、`make install` と `make run` は macOS 用です。Windows では [セットアップ EXE を作成](#windows)します。

## ビルドとテスト

入力と候補表示は macOS の InputMethodKit と Windows の TSF で処理し、設定画面には GPUI を使います。かな漢字変換は、エンジン（`kanade-engine`）の `RustBackend` が次のクレートを直接呼び出して処理します。変換用の別プロセスはありません。

| クレート | 役割 |
|---|---|
| `kanade-composer` | ローマ字の入力と読みの編集 |
| `kanade-converter` | 変換用の辞書の読み込みと候補の探索 |
| `kanade-session` | エンジンと変換で共有する型と設定、ユーザー辞書の保存形式 |

変換用の辞書は、圧縮した `data/kanade.knd.gz` をリポジトリに入れています。`cargo xtask prepare` が SHA-256 を照合し、`artifacts/dict/kanade.knd` に展開します。辞書を使う `make` のターゲットは、先にこの手順を実行します。

エンジンを Cargo から起動すると、展開した辞書を使います。展開していなければ、圧縮した辞書を読み込みます。別の辞書を試すときは `KANADE_RUST_DICTIONARY` にファイルのパスを指定します。この指定では固定した SHA-256 とは照合せず、ファイルの破損と形式だけを検査します。macOS のアプリと、実行ファイルの隣に `dict/kanade.knd` がある配布物では、指定しても同梱の辞書を使います。[辞書の出典と再生成の手順](../data/README.md)

`mise exec -- cargo xtask check` は整形、Clippy、ワークスペースのテストと生成物の整合性を確認します。

`cargo xtask verify` と `cargo xtask check` は、Windows x64 と macOS arm64 の配布用機能を有効にした依存を `cargo tree` で調べます。[検出対象](../tools/xtask/src/privacy.rs)の通信ライブラリが入ると失敗します。HTTP の型とインターフェースだけを提供する依存は使えます。依存の追加時には、一覧にない通信手段や OS の API の利用も確認してください。

`make lint` は TCP・UDP のソケット型を検出します。入力を扱うクレートでは、テストを除いて標準出力・標準エラー出力への印字マクロと `dbg!` も禁止しています。診断は入力を含まない定義済みの出来事で記録します。インストーラーの検査結果などの例外には、対象を絞って理由を書きます。

通常の CI では、Linux のジョブの最初に `.github/scripts/check_rust_only.py` を実行します。以前の変換エンジンのソース、Bazel の定義、Git のサブモジュールのどれかが戻っていると失敗します。Windows と macOS では、設定画面と推論ワーカーの単体テストも実行します。推論モデルは不要です。macOS では変換用の辞書と訂正学習用の辞書を用意し、訂正学習が編集の成功後にだけ残ることも確認します。対象のテストが 0 件なら検査は失敗します。

エンジンの結合テスト（`make contract`）と変換精度の照合は、Linux、Windows、macOS の各ジョブで実行します。macOS のジョブは最後に始まり、次の push で取り消されることが多いためです。プロジェクト辞書の索引は Windows と macOS で、ファイルの変更通知は macOS で検証します。同梱モデルを使うテストは、Windows のジョブと、macOS でインストーラーを作った後に実行します。[すべてのジョブで実行する理由](adr/0045-contracts-in-ci.md)

`#[ignore]` を付けたテストは、指定したときだけ動きます。CI のどのステップも選ばないテストがあると、`cargo xtask check` は失敗します。[判定する処理](../tools/xtask/src/contract.rs)は、`ci.yml` と、そこから呼ぶ `Makefile` と `feature_tests.py` のコマンドを読みます。手で実行する計測は、名前を `benchmark_` で始めてください。導入済みの製品が必要なテストなどは、同じファイルの `MANUAL` に名前を加えます。`kanade-tip` と `kanade-ipc` は判定の対象外です。

`main` 宛てのプルリクエストで、ルートの README と `docs/` だけを変更した場合は通常の CI を省きます。ただし、配布物に使う `docs/distribution.md`、`docs/third-party.md`、`docs/tsumugi-license.md` のどれかが変われば実行します。`main` への push では文書だけの変更でも実行します。[正式版とプレビュー版の公開](distribution.md#インストーラーの公開)には、公開元のコミットで push 時の CI が成功している必要があります。

| 手元で実行するコマンド | 初回 | 再実行 |
|---|---:|---:|
| `mise exec -- python .github/scripts/feature_tests.py settings` | 353 秒 | 5.5 秒 |
| `mise exec -- python .github/scripts/feature_tests.py inference` | 142 秒 | 1.3 秒 |
| `make learning-contract` の辞書準備後のテスト | 63 秒 | 2.4 秒 |

設定画面のボタンや文字の欄は、ウインドウを出さない GPUI の試験用プラットフォームで動かして試します。これらのテストをビルドするのは、`kanade-ui` の機能 `window-tests` を付けたときだけです。上の `settings` はこの機能を付けて実行します。`kanade-ui` のライブラリの単体テストは、エンジンに接続せず、既定の入力方式を変える Windows PowerShell も起動しません。

Windows x64 で訂正学習、推論、設定画面の順に各 1 回測りました。初回はビルドも含み、後のテストはコンパイル済みの依存を再利用します。設定画面には Windows のアイコンの検査を含めています。各 CI ジョブでの所要時間はログの `took` で確認できます。

配布するものと同じ辞書で変換・確定・復旧を試すには、次のコマンドを実行します。

```bash
mise exec -- cargo xtask prepare
mise exec -- cargo run -p kanade-eval -- contract
```

`make contract` は上の検証に加えて、辞書を使う評価ツールとエンジンの結合テストを実行します。`make project-contract` はプロジェクト辞書の索引と通知を検証します。

`kanade-eval` には次のコマンドがあります。どれも `mise exec -- cargo run --locked -p kanade-eval --` に続けて指定します。

| コマンド | 内容 |
|---|---|
| `contract` | ローマ字の入力、候補の選択と確定、文節、読みの復元、学習しない欄とパスワード欄の扱いを確かめる |
| `convert ROMAJI` | ローマ字を変換し、第一候補と上位 9 件を JSON で表示する |
| `evaluate [FILE] [--baseline FILE]` | 評価例を変換し、第一候補と上位 9 件の正解を数える |
| `bench` | キー入力と変換の処理時間を、エンジンとの通信を含めずに測る |
| `candidates` | [各文節の候補を JSON Lines で返す](usage.md#学習評価用の変換候補) |
| `convert-core`、`compare-core`、`bench-core` | [変換コアだけを使って変換・採点・測定する](rust-conversion.md) |
| `core-session` | 隣にあるエンジンを起動し、通信を含めて入力から確定までを確かめる（macOS のみ。署名済みのアプリでは `make bundle-check` で実行）。`--bench` を付けると打鍵・変換・確定の時間を、`--bench-selection` を付けると[候補を選んで確定するまでの時間](rust-conversion.md#候補を選んで確定するまでの時間)を測る |

### macOS で入力を確かめる

修正版を導入したら、作業者がテキストエディットなどで空の書類を開きます。元の入力ソースを控え、奏に切り替えて `saikidou` を一打ずつ入力します。「さいきどう」まで続けて入力できることと、「再起動」に変換して Enter で一度だけ確定できることを確認します。ライブ変換が有効なら、打っている途中に漢字が表示されることがあります。

続いて英字に切り替えて `abc` を打ち、奏に戻して `saikai` を打ちます。先に確定した文字を残して「さいかい」まで入力できるか、途中で一文字消して打ち直せるかを確かめます。Chromium 系で起きた問題は、同じ種類の入力欄でも空欄と文字がある場合の両方を試します。別の欄に移った後は、前の欄の文字が変わらないことも確認します。

長文の途中確定は、別の空欄で `a` を 255 回、続けて `k`、`a` の順に打って確かめます。最後の「か」の前に「あ」が 255 文字あり、Enter で確定した後も全文が一致することを確認します。`make bundle-check` でも[長文の入力を照合](rust-conversion.md#長文の途中確定で文字が消えないか確かめる)します。

自動操作では、英字が直接挿入されることがあります。未確定文字の下線や変換中の表示を確認し、貼り付けだけで入力成功と判定しないでください。検証用の書類は送信も保存もせずに閉じ、入力ソースを元に戻します。

### ライブ変換の AI 評価を確認する

`make prepare` で辞書を用意した後、`KANADE_LLM_MODEL` に登録済みの GGUF、`KANADE_LLM_WORKER` に同じ版の推論ワーカーのパスを指定して実行します。

```bash
mise exec -- cargo test --locked -p kanade-engine --test live_model -- --ignored
```

一時プロファイルで「くるまにのります」「ざっしにのります」を入力し、Space を押さずに「車に乗ります」「雑誌に載ります」と表示されるかを確認します。最初の仮表示が正しくても、採点の呼び出しがなかった場合や時間切れになった場合は失敗します。テストでは入力を確定しません。

### 変換精度の低下を検出する

`make input-regression` は CI と同じく、[合成入力 152 件](../eval/input-regression.jsonl)を学習しない入力欄として変換し、[基準](../eval/input-regression-baseline.json)と照合します。件数が異なるか、基準で正解だった行が第 1 候補または上位 9 件で外れると失敗します。別の行で正解が増えても、悪化した行の番号を指標ごとに表示します。変換した直後は全文が 1 つの文節なので、上位 9 件には全文の候補が並びます。

CI のログには、評価の所要時間がミリ秒で残ります。Mozc を使っていた版の記録では、Windows x64 とデバッグ版の `kanade-eval` で、ワーカー起動から照合までが 1.53 秒と 1.80 秒でした（2 回の測定。ビルド時間は含みません）。

意図した変更で基準を更新するときは、次の手順を使います。

1. `make prepare` で変換用の辞書を用意します。行番号は 1 から始まるので、合成入力に空行を入れず、新しいケースは末尾に追加します。
2. `mise exec -- cargo run --locked -p kanade-eval -- evaluate eval/input-regression.jsonl` で集計します。`--baseline` を省くと照合は行いません。各分野の `missed_cases` と `not_in_top9_cases` を基準と比べ、変更した行を確認します。
3. 基準の `domains` を集計結果で置き換えます。各分野の `cases`、`correct`、`top9_correct` の合計をそれぞれ基準の `cases`、`top1_correct`、`top9_correct` に記入します。`worker` には、その結果を出した変換器と版を書きます。
4. `make input-regression` が通ることを確認し、変更と基準を同じコミットに含めます。

## ソースからのインストール

### macOS

Apple Silicon Mac で開発版を試す場合は、手元のコード署名用証明書を使ってソースからインストールできます。Kanadeを選んだまま更新して、入力ソースの切り替えを確認できずに止まったときは、入力メニューでABCを選んでからやり直します。[macOS の開発用インストール](usage.md#macos-の開発用バンドル)

```bash
make install
```

`make install` は `INSTALL_DIR` にアプリを入れます。既定の配置先は `~/Library/Input Methods/Kanade.app` です。場所を変えるときは `INSTALL_DIR` を指定します。

### Windows

WiX の実行には .NET SDK が必要です。チェックアウトで `install.bat` を実行すると、現在の HEAD からインストーラーを作って起動します。同じコミットで作成済みの EXE は SHA-256 を照合して再利用します。配布 EXE を使う場合は、チェックアウトの外でバッチと EXE を同じフォルダーに置いてください。 [Windows のパッケージ作成](../packaging/windows/README.md)

### 検証用のデータ

開発や検証では `KANADE_DATA_DIR` でデータディレクトリを指定できます。既存の個人データを使わない検証には、別のディレクトリを指定してください。

署名済みアプリの管理には、同じアプリに同梱した CLI を使います。開発用に別途ビルドした CLI からの管理要求は、接続先の認証で拒否される場合があります。

## 候補の生成時間を測る

候補の生成時間は、次のコマンドで変換を含めずに測れます。通常候補の重複を除き、絵文字辞書を引いて候補をまとめるまでの時間を、1 回あたりのナノ秒で表示します。変換を含むキー入力の処理時間は `make bench` で別に測れます。

```bash
mise exec -- cargo test --locked --release -p kanade-engine --lib benchmark_emoji_choices -- --ignored --nocapture --test-threads 1
```

表示済みの候補順を復元する処理は、次のコマンドで測れます。候補が9件と128件の場合について、表示順と一致する場合（`same`）と、先頭の1件を末尾に移してから復元する場合（`rotated`）を比べます。`rotated` には移動の時間も含みます。各条件で500回の予備実行後、2,000回の平均を7回出力します。

```bash
mise exec -- cargo test --locked --release -p kanade-engine --lib benchmark_frozen_order -- --ignored --nocapture --test-threads 1
```

ライブ変換では、候補が 9 件と 128 件の合成応答で、仮表示まで（`preview`）、続けて 1 文字入力するまで（`edit`）、Space で一覧を開くまで（`open`）を測れます。いずれも文書反映の ACK を含み、タイマーの待機と実際の変換は含みません。各条件を 500 回ずつ 8 組実行し、最初の組を除いた 7 組の平均時間の中央値をナノ秒で表示します。

```bash
mise exec -- cargo test --locked --release -p kanade-engine --lib benchmark_live_preview -- --ignored --nocapture --test-threads 1
```

### 全文の探索と採点にかかる時間を測る

合成応答で 2 範囲を採点し、文書反映の ACK から探索開始、探索完了から採点開始、最終採点完了から表示、ACK から表示までの時間を単位付きで出力します。1 範囲の採点時間は 0、85、240、360 ms です。探索時間は採点が即時の場合だけ 0 ms、それ以外は 20 ms です。

探索スレッドは採点の完了通知を受けて次の範囲へ進みます。フロントエンド役が 30 ms ごとに最大 24 回照会し、仮表示を受信した時点を表示とします。照会回数（`polls`）、推論サービスに結果を確認した回数（`takes`）、期限内に採点を終えた範囲数（`windows`）も確認できます。実際のモデルの推論や画面描画は含みません。

照会が遅れて有効期限を過ぎた場合は、表示時間を出さずに `expired=true` と記録します。最後に有効期限より 1 ms 長い採点時間でも測り、期限切れの結果が表示されないことを確認します。

```bash
mise exec -- cargo test --locked --release -p kanade-engine --lib benchmark_sentence_pipeline -- --ignored --nocapture --test-threads 1
```

`make contract` と `mise run contract` は `cargo xtask contract` で同じ試験を選びます。手動計測には `benchmark_` を付け、契約試験から外します。手動計測には、上の文の評価のほかに `benchmark_key_suggestions`、`benchmark_long_reading_suggestions`、`benchmark_navigation`、`benchmark_enter_latency`、`benchmark_dictionary_pages` があります。

## バージョンの管理

`make version` で版の整合性を確認し、`make bump-version` で日本時間の年月とカウンターに基づいて一括更新します。通常のビルドでは版を変更しません。

## 関連文書

| 文書 | 内容 |
|---|---|
| [アーキテクチャ](architecture.md) | 入力処理、文書への反映、学習、別プロセスとの境界 |
| [Rust の変換コア](rust-conversion.md) | 変換の評価方法、品質の目標、測定結果 |
| [旧ワーカープロトコル](worker-protocol.md) | v26.12.109 まで使っていた Mozc ワーカーとの通信の記録 |
| [実装状況](status.md) | 測定結果と未検証の項目 |
| [操作ガイド](usage.md) | 個別の操作例と開発用コマンド |
| [ローカル AI](llm.md) | モデルのビルドと検証 |
| [変換精度と応答時間](accuracy.md) | Mozc 版の Windows での採点結果と測定条件 |
| [入力と常駐負荷](input-performance.md) | Mozc 版の予測、学習、候補窓、辞書の計測結果と再現手順 |
| [配布とインストール](distribution.md) | 対象OS、署名、インストーラーの検証 |
