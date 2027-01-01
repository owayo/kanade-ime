<p align="center">
  <img src="docs/images/app.png" width="128" alt="Kanade IME">
</p>

<h1 align="center">Kanade IME</h1>

<p align="center">
  A Japanese input method that learns your choices and ranks conversions on your device
</p>

<!-- standard:badges:start -->
<h3 align="center">Supported Platforms</h3>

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

Kanade converts Japanese readings to text on Windows and macOS. The optional **Tsumugi** model uses context to choose between words that sound alike. For example, it can choose 乗ります in 車に乗ります (ride in a car) and 載ります in 雑誌に載ります (appear in a magazine).

## Features

| Feature | What it does |
|---|---|
| Conversion | The Rust conversion engine supplies candidates in a native window. |
| Suggestions | See up to nine suggestions while typing a reading of up to 20 characters. Select with `Tab` and confirm with `Enter`, or click a suggestion. |
| Learning | Kanade remembers choices and corrections. |
| Exclusions | You can exclude apps from learning or turn it off for all apps. |
| Additional candidates | Insert emoji, calculated dates and identifiers from approved project directories. |
| Local AI | Tsumugi compares candidates using the reading and up to 40 preceding characters. Scoring runs on your CPU. |
| Input preferences | Choose space width, numeric keypad behavior, punctuation and symbols. |
| Settings | Manage conversion, candidate display, user dictionaries, learning and correction history. |

Kanade keeps ordinary typing on your device. Diagnostic logs omit input, individual keys and document excerpts. Password fields bypass conversion. Kanade disables learning when it cannot identify the input context.

**On macOS, learning is on by default even in private browser windows.** Kanade cannot distinguish them from ordinary windows. [Exclude your browser or disable learning](#learning-and-history) before typing. On Windows, Kanade respects input fields flagged as private by the app.

### Bundled Tsumugi model

Press `Space` to see conversion candidates immediately. With AI conversion enabled, Tsumugi can use the beginning of the sentence to rank the rest, even in an empty field. Try くるまにのります and ざっしにのります as complete sentences. The 文脈 and AI badges mark choices that Tsumugi changed.

Installers built from this source include Tsumugi 26.12.101 (28 million parameters, 66.5 MB). The app and model have independent versions. Check the [release notes](https://github.com/owayo/kanade-ime/releases) for the model in your installer. There is no separate download step. The latest stable model and its checksum are also on [Hugging Face](https://huggingface.co/owayo/Tsumugi).

### First conversion accuracy

On a [Windows development build](https://github.com/owayo/kanade-ime/commit/6c81ff2282e7dfaf27d3e7b82310bdfe628e8100) with Tsumugi 26.12.101 registered, we switched AI conversion off and on. We counted full sentences that matched an accepted spelling after one press of `Space` and the final candidate update.

| Evaluation | AI off | AI on |
|---|---:|---:|
| 338 synthetic conversational examples, 60 with preceding context | 295 (87.28%) | 317 (93.79%) |

AI corrected 24 examples and introduced two errors, a net gain of 22 (6.51 percentage points). The set includes development examples. In a separate test with fixed alternatives, the expected homophone ranked first in 85 of 85 cases, up from 81 with 26.12.100. See [evaluation details](docs/accuracy.md), [model specifications](docs/llm.md#tsumugi-model) and [training sources](docs/third-party.md#tsumugi-training-data).

## Requirements

- Windows x64 requires both x64 and x86 Microsoft Visual C++ Redistributables. The installer includes an input component for 32-bit applications.
- On Windows, AI conversion with Tsumugi also needs a processor with AVX2, FMA, F16C, BMI1, BMI2 and LZCNT. As a guide, 4th-generation Intel Core and later and AMD Ryzen have them, while some Pentium, Celeron and Atom models do not. Regular conversion does not need them.
- Apple Silicon Macs require macOS 14 or later.

There are no installers for Intel Macs, Windows ARM64 or Linux. See [verification status](docs/status.md).

## Installation

<!-- standard:install:start -->
Download the file for your system from **Assets** on the [latest GitHub release](https://github.com/owayo/kanade-ime/releases/latest). Open the installer or extract the archive, then launch the app. Each release also includes `SHA256SUMS-<version>.txt` for checking the downloads.

| Platform | Download |
|---|---|
| macOS (Apple Silicon) | `kanade-ime-<version>-aarch64-apple-darwin.dmg` |
| macOS (Apple Silicon) | `kanade-ime-<version>-aarch64-apple-darwin.pkg` |
| Windows (x86_64) | `kanade-ime-<version>-x86_64-pc-windows-msvc.exe` |
<!-- standard:install:end -->

If filenames omit the version, choose the EXE on Windows or the PKG or DMG on macOS. Before opening the installer, compare its SHA-256 digest with the entry in `SHA256SUMS-<version>.txt` or `SHA256SUMS` from the same release.

### Windows

Install the [required runtimes](docs/distribution.md#windows), open the EXE and choose インストール. Check the release notes for signing status. Press `Win` + `Space` to select Kanade. If it is missing, sign out and back in and add it in Windows language settings.

### macOS

The default PKG is unsigned and unnotarized. Read the [installation guide](docs/distribution.md#macos-のpkg) if macOS shows a warning. If a signed and notarized DMG is available, open the installer inside it. Add Kanade as an input source in System Settings under Keyboard.

### Previews

[Preview tags](https://github.com/owayo/kanade-ime/releases) contain `-preview.`. The Windows EXE is unsigned and the Mac PKG is unsigned and unnotarized.

## Usage

Select Kanade in a text field, type `kurumaninorimasu`, press `Space` and confirm 車に乗ります with `Enter`. On a Mac, use `かな` to return to Japanese and `英数` to switch to ASCII.

| Key or control | Action |
|---|---|
| `半角／全角` on Windows | Toggle Japanese and ASCII input |
| Windows taskbar indicator | Left-click to switch modes or right-click to open settings |
| `Space` after a reading | Show conversion candidates |
| `Space` after a loanword reading | Select English spellings such as Monday for まんでー and coffee for こーひー |
| Digits, arrow keys or a click | Select a candidate |
| `Enter` | Confirm the selection |
| `Esc` during live conversion | Return to the reading |
| `F6` through `F10` | Change the character type |
| Kanade の設定… in the Mac input menu | Open settings |

Live conversion is off by default. Enable it under 入力・変換 → ライブ変換 to see a provisional conversion after three hiragana and a 300 ms pause. Continue typing to extend the reading, or press `Enter` to confirm. You can change both the minimum length and the delay.

With both live conversion and local AI enabled, Tsumugi checks the provisional spelling before you press `Space`. For example, 車に載ります may change to 車に乗ります. `Enter` commits the spelling you see at that moment.

You can choose a candidate while AI 評価中… is visible. AI 評価済み means scoring finished, even if the order stayed the same. If scoring fails or times out, the regular candidates remain available. If you see AI は設定が必要, open 入力・変換 to check what needs attention.

When you choose and confirm a lower-ranked candidate, Kanade prioritizes it next time. Your latest choice comes first, followed by other choices in order of frequency. Accepting the first candidate with `Enter`, cancelling, or failing to commit an edit does not increase the count.

## Configuration

Open Kanade の設定 from the Mac input menu or Windows Start menu. On Windows you can also right-click the taskbar indicator.

### Learning and history

Under 学習設定, add an app to 学習しないアプリ and save. This covers every window of that app. On Windows enter the executable name or path. Turn off 候補・訂正学習 to stop learning in all apps. Use 候補・訂正記録 to review or remove individual records. Existing user dictionaries remain available. Kanade leaves legacy Mozc conversion and prediction history untouched.

### Additional candidates and local AI

| Setting | Source |
|---|---|
| Emoji | Emoji names and short names |
| Calculated dates | Relative dates such as こんげつまつ (end of this month) |
| Project dictionary | Identifiers from approved directories |
| Local AI | Candidate ranking with the bundled Tsumugi model |

You can turn emoji, calculated dates and project vocabulary on or off. Project analysis starts only after you approve the folder and target applications.

AI conversion is off by default. During installation or under 入力・変換 → AI変換, review the license and local processing terms and select 有効にする. After a model update, accept the new model and let verification complete to resume reranking. Live conversion also works with AI off.

### Files and guides

Data lives in `~/Library/Application Support/kanade-ime` on macOS and `%LOCALAPPDATA%\kanade-ime` on Windows.

- [Usage guide](docs/usage.md)
- [Dictionary guide](docs/dictionary-management.md)
- [Development guide](docs/development.md)

## License

<!-- standard:license:start -->
[MIT](LICENSE)
<!-- standard:license:end -->

The settings application also includes code under MIT and Apache-2.0 terms. See [third-party notices](docs/third-party.md) and the separate [Tsumugi license](docs/tsumugi-license.md).
