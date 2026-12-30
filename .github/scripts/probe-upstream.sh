#!/usr/bin/env bash
# Run each probe with its own Mozc checkout, generated code and worker.
set -euo pipefail

case "$1" in
  latest) candidate=$(mise exec -- cargo xtask mozc-latest) ;;
  master) candidate=master ;;
  *) exit 2 ;;
esac

upstream="$RUNNER_TEMP/mozc-probe-$1"
probe="$RUNNER_TEMP/kanade-probe-$1"
git -C third_party/mozc fetch --no-tags origin "$candidate"
revision=$(git -C third_party/mozc rev-parse 'FETCH_HEAD^{commit}')
git -C third_party/mozc worktree add --detach "$upstream" "$revision"

# Still diagnose the native build if the protocol comparison fails.
protocol=0
mise exec -- cargo xtask proto-check "$upstream" || protocol=$?
bazelisk_path="$(mise which bazelisk)"
bazel_version="$(mise exec -- printenv USE_BAZEL_VERSION)"
(
  cd "$upstream/src"
  USE_BAZEL_VERSION="$bazel_version" "$bazelisk_path" build @kanade_worker//:kanade-mozc-worker \
    --inject_repository="kanade_worker=$GITHUB_WORKSPACE/mozc-worker" \
    --check_visibility=false --compilation_mode=opt --jobs=6
)
if (( protocol )); then exit "$protocol"; fi

git worktree add --detach "$probe" HEAD
git clone --shared --no-checkout third_party/mozc "$probe/third_party/mozc"
git -C "$probe/third_party/mozc" checkout --detach "$revision"
cd "$probe"
mise trust
export CARGO_TARGET_DIR="$GITHUB_WORKSPACE/target"
export KANADE_MOZC_WORKER="$probe/artifacts/mozc/kanade-mozc-worker"
mise run prepare
mise exec -- cargo xtask lock
mise run generate
mise exec -- cargo check --locked --workspace --all-targets
mise run build-worker
mise run contract
mise run evaluate
