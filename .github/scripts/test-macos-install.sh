#!/bin/bash
# Run each phase in its own workflow step so a stalled installer or client times out.
set -euo pipefail
test "${RUNNER_ENVIRONMENT:-}" = github-hosted
test "$(id -u)" != 0

pkg="$PWD/artifacts/release/kanade-ime-aarch64-apple-darwin.pkg"
app="$HOME/Library/Input Methods/Kanade.app"
ui="$app/Contents/Helpers/Settings.app/Contents/MacOS/kanade-ui"

case "${1:-}" in
  install)
    test ! -e "$app"
    test ! -e "$HOME/Library/LaunchAgents/dev.kanade.engine.plist"
    /usr/sbin/installer -pkg "$pkg" -target CurrentUserHomeDirectory -verboseR -dumplog
    ;;
  verify)
    version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
    python3 .github/scripts/verify-macos-installer.py "$app" --installed-preview --version "$version"
    ;;
  settings)
    "$ui" settings >/dev/null
    ;;
  consent)
    "$ui" models status | jq -e '.enabled == false and .installed == null'
    "$app/Contents/MacOS/kanade-installer" install-macos --uninstall
    choices="$RUNNER_TEMP/tsumugi-choice.plist"
    python3 -c 'import plistlib, sys; plistlib.dump([dict(choiceIdentifier="tsumugi", choiceAttribute="selected", attributeSetting=1)], open(sys.argv[1], "wb"))' "$choices"
    if ! /usr/sbin/installer -pkg "$pkg" -target CurrentUserHomeDirectory -applyChoiceChangesXML "$choices"; then
      # The installer reports only that a package script failed. What the
      # scripts printed is in the system's install log.
      grep -E 'dev\.kanade\.preview|\./postinstall:' /var/log/install.log | tail -n 35 || true
      tail -n 40 "$HOME/Library/Application Support/kanade-ime/logs/engine-events.log" || true
      "$ui" models status | jq '{enabled, ready, runtime, reason, job, qualification}' || true
      sysctl hw.logicalcpu hw.memsize || true
      # A worker given EOF sends its greeting and exits. Check the actual
      # signed executable separately from the engine's management reply.
      worker="$app/Contents/MacOS/kanade-llm-worker"
      "$worker" </dev/null >"$RUNNER_TEMP/llm-greeting" || echo "LLM worker exit status $?"
      wc -c <"$RUNNER_TEMP/llm-greeting"
      exit 1
    fi
    "$ui" models status | jq -e '.enabled and .ready and .installed.consent_current'
    ;;
  *) echo "Usage: $0 {install|verify|settings|consent}" >&2; exit 2 ;;
esac
