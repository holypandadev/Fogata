#!/usr/bin/env bash
# AEC3's unit tests for the checked-out commit's patch stack, as the PC's wt2/ut.sh runs them:
#     ci/sims/aec3-tests.sh <work> <out>
# Run from a checkout of the commit measured (its tools/webrtc), with <work> fetched by its
# fetch.sh. Applies its patches (prepare.sh), builds audio_processing_unittests with the
# commit's arguments (ccache in front), runs FILTER (default: aec3-gtest-filter.txt beside
# this script, AEC3's suites) and, with REVERT=true, the same again with the newest patch of
# tools/webrtc/patches/webrtc reverted (a new test must fail there). Writes
# <out>/aec3-tests/aec3-tests.txt. Failing tests are the result; a build error or a test
# binary that dies without gtest's summary fails the script.
set -euo pipefail
work=$1 out=$2/aec3-tests
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
src=$work/webrtc/src
o=$work/out/tests
filter=${FILTER:-$(cat "$here/aec3-gtest-filter.txt")}
txt=$out/aec3-tests.txt
export PATH=$work/depot_tools:$PATH DEPOT_TOOLS_UPDATE=0

tools/webrtc/prepare.sh "$work" > /dev/null
mkdir -p "$o"
{
  cat tools/webrtc/args/common.gn tools/webrtc/args/linux-x64.gn
  echo 'cc_wrapper = "ccache"'
} > "$o/args.gn"
(cd "$src" && gn gen "$o" > /dev/null)

# A filter naming the audio state's suites runs audio_engine_tests instead.
target=modules/audio_processing:audio_processing_unittests binary=audio_processing_unittests
[[ $filter == AudioState* ]] && target=audio:audio_engine_tests binary=audio_engine_tests

build_and_run() { # label
  local label=$1 start=$SECONDS log=$out/$1
  (cd "$src" && ninja -C "$o" -j "$(($(nproc) + 2))" "$target") > "$log-build.log" 2>&1 ||
    { grep -m 10 -A 3 'error:' "$log-build.log"; echo "$label: the tests do not build" >&2; return 1; }
  local built=$((SECONDS - start)) rc=0
  "$o/$binary" --gtest_filter="$filter" > "$log-run.log" 2>&1 || rc=$?
  if ! grep -qE '^\[  PASSED  \]|^\[  FAILED  \]' "$log-run.log"; then
    tail -n 30 "$log-run.log"
    echo "$label: the test binary ended ($rc) without gtest's summary" >&2
    return 1
  fi
  {
    echo "-- $label (built in $built s on $(nproc) processors, exit $rc)"
    grep -E '^\[  (PASSED|FAILED)  \]|^\[==========\] [0-9]+ tests' "$log-run.log"
    grep -E '^\[  FAILED  \] [A-Za-z]' "$log-run.log" | sort -u || true
  } | tee -a "$txt"
}

patches=$(ls tools/webrtc/patches/webrtc/*.patch | wc -l)
{
  echo "aec3-tests: $(git rev-parse HEAD) ($patches patches/webrtc)"
  echo "filter: ${FILTER:+given: }$(echo "$filter" | cut -c 1-300)$( (( ${#filter} > 300 )) && echo ...)"
} | tee "$txt"
build_and_run stack
if [[ ${REVERT:-false} == true ]]; then
  newest=$(ls tools/webrtc/patches/webrtc/*.patch | sort | tail -n 1)
  git -C "$src" apply -R --whitespace=nowarn "$PWD/$newest"
  echo "newest patch reverted: $(basename "$newest")" | tee -a "$txt"
  build_and_run without-newest
fi
