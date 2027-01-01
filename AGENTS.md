# Development

コミットの件名・本文は日本語で書く。Conventional Commitsの接頭辞は維持する。

Reply in Japanese. Read `docs/architecture.md` and `docs/status.md` before changing boundaries.

- The only conversion backend is Rust. The signed bundle carries the pinned dictionary from `data/`. Regeneration and attribution are described in [data/README.md](data/README.md).
- Keep dictionary I/O and index construction off the key path. Share only immutable system vocabulary with the background search.
- Key processing is synchronous. A request is identified by connection epoch, context epoch and event sequence. Retries return the cached reply without replaying input.
- A frontend acknowledges document edits. Never persist Kanade learning before a successful acknowledgement. Do not replay an uncertain event after reconnecting.
- Password fields bypass the engine. Private and unknown contexts must disable persistent learning before conversion.
- No input text, key logs, prompts or document excerpts in diagnostic output or persistent storage.
- Candidate UI belongs in each native frontend. GPUI and optional analysis workers must not be on the synchronous key path.
- Use astro-sight refs for identifier searches; context while editing and impact/review after changes.
- Public source, examples and metadata must use generic names and paths; never include internal domains, account addresses or workstation paths.
- Validate using `cargo xtask check`; run `cargo xtask prepare` and `cargo xtask contract` for integration tests.
- macOS の入力を修正したら、作業者がエディタの新規書類で奏を選び、[実際に打鍵して変換と確定を確認する](docs/development.md#macos-で入力を確かめる)。実機で確認できた範囲と、模擬した条件を区別して報告する。
- For candidate ordering changes, run `mise exec -- cargo test --locked -p kanade-engine --lib candidates::tests` and `mise exec -- cargo test --locked -p kanade-engine --test refine --test selection_snapshot`. The release benchmarks in [the development guide](docs/development.md#候補の生成時間を測る) measure candidate construction and order restoration separately with synthetic snapshots. Use `make bench` for conversion timings.
- `make setup` and `make ci` are the shared local/CI entry points. Release installers target Windows x64 and Apple Silicon macOS only; see `docs/distribution.md`.
- ツールを更新したら `mise lock --check` と `make setup` でロックと導入を確認する。[ロックの対象環境](docs/adr/0006-mise-lock-platforms.md)を参照。
- Never qualify native installation or signing from compilation alone. The Windows MSI rehearsal runs only on disposable CI runners; macOS archive installers reuse the input-source handoff and preserve personal data.
- Record design decisions in `docs/adr/`. Add the next numbered file and update `docs/adr/README.md` with its title, status and link.
