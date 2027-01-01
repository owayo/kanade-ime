<p align="center">
  <img src="docs/images/app.png" width="128" alt="Kanade IME">
</p>

<h1 align="center">Kanade IME</h1>

<p align="center">
  選んだ言葉を覚える日本語入力IME。ローカルAI「Tsumugi」が文脈に合う変換候補を選びます
</p>

<!-- standard:badges:start -->
<h3 align="center">対応プラットフォーム</h3>

<p align="center">
  <img src="https://img.shields.io/badge/macOS-000000?logo=apple&amp;logoColor=white" alt="macOS">
  <img src="https://img.shields.io/badge/Windows-0078D6" alt="Windows">
</p>

<p align="center">
  <a href="https://github.com/owayo/kanade-ime/actions/workflows/ci.yml"><img src="https://github.com/owayo/kanade-ime/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="https://github.com/owayo/kanade-ime/releases/latest"><img src="https://img.shields.io/github/v/release/owayo/kanade-ime" alt="Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/owayo/kanade-ime" alt="License"></a>
</p>

<p align="center">
  <a href="README.md">日本語</a> |
  <a href="README.en.md">English</a>
</p>
<!-- standard:badges:end -->

---

Kanade は Windows と macOS で使える日本語入力 IME です。自分で選んで確定した言葉や訂正を次の変換に反映します。同梱の言語モデル **Tsumugi（つむぎ）** を有効にすると、同じ「のります」でも、文脈に応じて「車に乗ります」と「雑誌に載ります」を書き分けられます。

## 機能

| 機能 | 動作 |
|---|---|
| かな漢字変換 | Rust 製の変換コアで変換し、OSの候補ウインドウで表示 |
| 入力中のサジェスト | 読みが20文字以内のとき、入力履歴・システム辞書から最大9件を表示。`Tab` で選んで `Enter`、またはクリックで確定 |
| 選択・訂正の学習 | 明示的に選んで確定した候補や訂正を次の変換へ反映 |
| 学習の除外 | 全アプリを既定の対象とし、設定からアプリを除外 |
| 追加候補 | 絵文字、計算した日付、承認済みプロジェクトの識別子。日付候補が有効なときは「にせんきゅうねんのはる」を「2009年の春」に変換 |
| ローカルAI | Tsumugi が読みと文脈から 奏の変換候補を比較し、最初の変換に反映 |
| 入力文字 | スペースの全角・半角、テンキーの入力方法、句読点（`、。` `，．` など）、記号（`「」・` `［］／` など）を設定で選択 |
| 設定画面 | 入力・変換、候補表示、ユーザー辞書、学習設定、候補・訂正記録を管理 |

入力・キー・文書の抜粋を診断ログに記録しません。通常の入力内容をネットワークサービスへ送信しません。パスワード欄では変換を行わず、入力先を判別できない場合は学習しません。

**macOS では、初期設定のままだとブラウザーのプライベートウインドウでも学習します。** Kanade は通常のウインドウと区別できません。学習を防ぐには、入力前に[ブラウザーを除外するか、学習をオフにしてください](#学習と記録)。Windows では、アプリがプライベートと指定した入力欄で学習を止めます。

### 同梱の言語モデル Tsumugi

`Space` を押すと、まず 奏の変換候補が表示されます。ローカル AI を有効にすると、Tsumugi が読みとカーソル直前の最大40文字を手掛かりに、端末の CPU で候補を比較します。空の入力欄でも、「くるまにのります」や「ざっしにのります」と一文ずつ入力すると、文の前半を使って後半の表記を選びます。AI が選び直した候補には「文脈」と「AI」のバッジが付きます。

このソースから作る Windows と Mac のインストーラーには **Tsumugi 26.12.101**（約2,806万パラメータ、66.5 MB）が入ります。Kanade と Tsumugi の版番号は別々に進みます。お使いの版の同梱モデルは [GitHub Releases](https://github.com/owayo/kanade-ime/releases) の本文で確認できます。モデルを別途ダウンロードする必要はありません。正式版に同梱したモデルの重みとチェックサムは [Hugging Face](https://huggingface.co/owayo/Tsumugi) でも入手できます。

### Tsumugi の有効・無効で、一発変換はどれだけ変わるか

[Windows 開発版](https://github.com/owayo/kanade-ime/commit/6c81ff2282e7dfaf27d3e7b82310bdfe628e8100) に Tsumugi 26.12.101 を登録し、AI 変換のオンとオフで同じ口語の合成例338件を比べました。`Space` を1回押し、候補の更新後に全文が許容した表記と一致した件数です。

| 評価対象 | Tsumugi 無効 | Tsumugi 有効 |
|---|---:|---:|
| 口語338件（直前の文脈あり60件、なし278件） | 295件（87.28%） | 317件（93.79%） |

有効にすると24件が新たに正解し、2件が不正解になりました。差し引き **22件増、6.51ポイントの上昇**です。口語の例には開発時に使ったものが含まれます。別の同音語テストでは、候補を固定した85問のうち、26.12.100 は81問、26.12.101 は85問で正しい表記を1位に選びました。[測定条件と比較](docs/accuracy.md#tsumugi-2612101-の実機検証)

[Windows での変換精度と応答時間](docs/accuracy.md)・[モデルの仕様](docs/llm.ja.md#tsumugi-の仕様)・[学習に使った文章の出典](docs/third-party.ja.md#tsumugi-の学習データ)

## 動作環境

- **Windows x64** では、Microsoft Visual C++ 再頒布可能パッケージの x64 版と x86 版が必要です。32 ビットアプリ用の入力 DLL も同梱しています。
- Windows で **AI 変換（Tsumugi）** を使うには、AVX2・FMA・F16C・BMI1・BMI2・LZCNT に対応した CPU が必要です。Intel は第4世代 Core 以降、AMD は Ryzen が目安です。Pentium・Celeron・Atom には対応していないものがあります。対応していない CPU でも、通常の変換は使えます。
- **Apple Silicon 搭載の Mac** では macOS 14 以降が必要です。

Linux、Intel Mac、Windows ARM64 向けの配布物はありません。配布版の実機での確認状況は[実装状況と残作業](docs/status.ja.md)にまとめています。

## インストール

<!-- standard:install:start -->
[GitHub Releases](https://github.com/owayo/kanade-ime/releases/latest) の **Assets** からお使いの環境に合うファイルをダウンロードします。インストーラーを実行するか、アーカイブを展開してアプリを起動します。各リリースには、取得したファイルを確かめるための `SHA256SUMS-<バージョン>.txt` も添付しています。

| プラットフォーム | ファイル |
|---|---|
| macOS (Apple Silicon) | `kanade-ime-<バージョン>-aarch64-apple-darwin.dmg` |
| macOS (Apple Silicon) | `kanade-ime-<バージョン>-aarch64-apple-darwin.pkg` |
| Windows (x86_64) | `kanade-ime-<バージョン>-x86_64-pc-windows-msvc.exe` |
<!-- standard:install:end -->

ファイル名に版番号がない場合は、Windows なら `.exe`、Mac なら `.pkg` または `.dmg` を選びます。開く前に、同じリリースの `SHA256SUMS-<バージョン>.txt` または `SHA256SUMS` でファイルの SHA-256 を照合してください。

### Windows での導入

[必要なランタイム](docs/distribution.md#windows)を入れてから EXE を開き、「インストール」を選びます。署名の有無は各リリースの本文に記載しています。インストール後は `Win` + `Space` で Kanade を選びます。一覧にない場合は、サインインし直して Windows の言語設定から追加してください。

### macOS での導入

通常は未署名・未公証の PKG を開きます。警告が出た場合は[配布ガイドの手順](docs/distribution.md#macos-のpkg)を確認してください。[署名・公証済みの DMG](docs/distribution.md#正式版のdmg) がある場合は、中の「Kanade インストーラー」を開きます。インストール後は「システム設定」→「キーボード」で Kanade を入力ソースに追加します。

### プレビュー版

[プレビュー版](https://github.com/owayo/kanade-ime/releases)のタグには `-preview.` が付きます。Mac 向けの PKG は未署名・未公証、Windows 向けの EXE は未署名です。

## 使い方

本文の入力欄で Kanade を選び、「くるまにのります」と入力します。`Space` で変換し、「車に乗ります」を選んで `Enter` で確定します。Mac では `かな` で日本語入力に戻り、`英数` で ASCII 入力に切り替えます。

ローマ字入力では `nn` で「ん」を打てます。`hanneisite` は「はんえいして」になり、`Space` で「反映して」に変換できます。「ゃ」は `xya` または `lya` です。[「ん」と小書きかなの打ち方](docs/usage.md#ローマ字でんと小書きかなを打つ)

| 操作 | 動作 |
|---|---|
| `半角／全角`（Windows） | 半角英数とひらがなを切り替え、カーソルのそばに「A 半角英数」または「あ ひらがな」を通常2秒間表示 |
| タスクバーの「あ」／「A」（Windows） | 左クリックでひらがなと半角英数を切り替え。右クリックのメニューから設定画面を表示 |
| かなを入力して `Space` | 変換候補を表示 |
| ライブ変換中に `Enter` / `Esc` | 仮表示を確定 / 読みに戻す |
| 外来語の読みを入力して `Space` | 「まんでー」から `Monday`、「こーひー」から `coffee` を選択 |
| 候補の数字、上下キー、クリック | 表示中の候補を選択 |
| `Enter` | 選択した候補を確定 |
| `F6`〜`F10` | ひらがな・カタカナ・英字などの文字種を切り替え |
| 入力メニューの「Kanade の設定…」（Mac） | 設定画面を表示 |

ライブ変換は設定の「入力・変換」→「ライブ変換」でオンにできます。ひらがなを 3 文字以上入力して 300 ミリ秒休むと、変換結果を仮表示します。そのまま打ち続けても途中で確定しません。待ち時間と文字数は[ライブ変換の設定](docs/usage.md#ライブ変換)で変更できます。

ライブ変換と AI 変換を両方オンにすると、`Space` を押さなくても Tsumugi が仮表示を見直します。たとえば「くるまにのります」が「車に載ります」と表示された後、「車に乗ります」に変わることがあります。`Enter` を押すと、その時点の表記で確定します。初期状態ではオフです。

候補欄の下部に「AI 評価中…」と出ている間も、通常どおり候補を選んで確定できます。Tsumugi の採点が終わると、候補の順序が同じでも「AI 評価済み」と表示します。「AI 評価できず」や「AI 時間切れ」が出たときは、そのまま通常候補を使えます。「AI は設定が必要」は、並べ替えを有効にしたままモデルを使えなくなっているときに出ます。設定の「入力・変換」に理由と必要な操作が表示されます。

先頭以外の候補を明示的に選んで確定すると、同じ読みの次の変換で優先します。直近の選び直しを先頭にし、そのほかは選択回数で並べます。先頭を `Enter` でそのまま確定しても選択回数は増やしません。確定が失敗した選択やキャンセルは記録しません。

## 設定

Mac では入力メニューの「Kanade の設定…」を選びます。Windows ではタスクバーの「あ」か「A」を右クリックするか、スタートメニューの「Kanade の設定」を開きます。

### 学習と記録

「学習設定」の「学習しないアプリ」にブラウザーを追加して保存すると、通常のウインドウを含め、そのブラウザー全体で選択や訂正の記録と個人候補の優先表示を止めます。Windows では、実行ファイルのパスかファイル名で指定します。全アプリで学習を止めるには「候補・訂正学習」をオフにします。[除外の手順](docs/usage.md#学習しないアプリ)を参照してください。

「候補・訂正記録」には、候補を選んで確定した回数と、確定後の訂正内容が載ります。記録は50件ずつ表示し、不要なものは削除できます。特定の読みを今後も学習させたくない場合は、[CLI で読みを除外](docs/usage.md#読みを指定して学習を止める)できます。

旧版で登録したユーザー辞書はそのまま使えます。旧版の Mozc の変換履歴と予測履歴は読み書きしません。

### 追加候補とローカル AI

| 設定 | 対象 |
|---|---|
| 絵文字辞書 | 読みや短縮名に一致する絵文字 |
| 計算日付 | 「こんげつまつ」などから求めた日付 |
| プロジェクト辞書 | 明示的に承認したフォルダの識別子 |
| ローカルAI | 同梱の Tsumugi による候補の並べ替え |

プロジェクト辞書はフォルダと対象アプリを確認してから作成します。承認前には解析しません。更新に失敗した場合も既存の辞書を保持します。

ローカル AI は初期状態では無効です。設定の「入力・変換」→「AI変換」で「有効にする」「無効にする」を選べます。初回は Tsumugi のライセンスと端末内処理に同意すると、モデルの検証後に AI 変換が有効になります。インストール時にも同意して有効にできます。

AI 変換を有効にしたまま Kanade を更新すると、モデルを再検証します。同梱モデルが替わった場合は、[新しいモデルを取り込む](docs/usage.md#ローカルaiによる候補の並べ替え)まで候補の並べ替えは止まります。ライブ変換は AI をオフにしていても使えます。AI による候補の生成とモデルの自動取得には対応していません。

### 保存先と関連文書

データの保存先は Mac では `~/Library/Application Support/kanade-ime`、Windows では `%LOCALAPPDATA%\kanade-ime` です。

- [操作ガイド](docs/usage.md)では計算日付、絵文字、プロジェクト辞書の使い方と、CLI の操作例やログの場所を確認できます。
- [辞書の管理](docs/dictionary-management.md)では、ユーザー辞書の編集方法を説明しています。
- [開発ガイド](docs/development.md)にソースからのビルドと検証の手順をまとめています。

## ライセンス

<!-- standard:license:start -->
[MIT](LICENSE)
<!-- standard:license:end -->

設定アプリのコードにはMITとApache-2.0を組み合わせた条件が適用されます。依存コードと辞書の告知は[第三者のライセンス表示](docs/third-party.ja.md)を参照してください。同梱の Tsumugi には別途[モデルの利用条件](docs/tsumugi-license.md)が適用されます。
