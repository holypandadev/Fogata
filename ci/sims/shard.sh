#!/usr/bin/env bash
# One part of a sims run (a job of aec3-sims.yml): ci/sims/shard.sh <measure> <shard>
# with MAIN and CAND, the folders the build job made for main and the candidate
# (apm_build.py's executables, bench/bench, simdump), OUT the folder of this part's results,
# JOBS the simulators run at once. The commands are the PC's (see each tool), with the
# PC's paths given as arguments.
set -euo pipefail
measure=$1 shard=$2
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
: "${MAIN:?}" "${CAND:?}" "${OUT:?}"
jobs=${JOBS:-4}
mkdir -p "$OUT"

# The bench's scenarios in groups of about the same corpus; bx = BENCH_SCENARIOS (the
# workflow's input bench_scenarios, for scenarios of a bench taken from another ref).
bench_scenarios() {
  case $1 in
    b1) echo a1_unmute_silent a2_music_start a2_headset_start a2_far_restart ;;
    b2) echo a6_output_change a10b_headset_to_speakers a7_srcmove a7_srcmove_marked a7_srcmove_same ;;
    b3) echo a8_drop a8_drop_ref a8_jitter a10c_mid a10c_reopen ;;
    b4) echo a6_output_return a10b_loud_echo a10b_loud_echo_ctl ;;
    b5) echo a4_headset_start a4_headset_lab a4_spk_clipped a4_spk_quiet a4_spk_steady a4_spk_33 a4_spk_36 a4_spk_38 \
      a4_spk_33q a4_spk_36q a4_spk_38q a4_band_30 a4_band_36 a4_band_40 a4_band_30q a4_band_36q a4_band_40q ;;
    bx) echo "${BENCH_SCENARIOS:?}" ;;
    *) echo "no bench group $1" >&2; return 1 ;;
  esac
}

case $measure in
  aec3sim | patchsim | jit12)
    # PARTS: only these parts (main's kept ones are left out by the workflow).
    python3 "$here/sims.py" run "$measure" "$shard" ${PARTS:+--parts "$PARTS"} \
      --main "$MAIN" --cand "$CAND" --out "$OUT/$shard" --jobs "$jobs"
    ;;
  bench)
    # Both chains on the same corpus: aec3 (the audio processing, AEC3 at 32 kHz, the
    # product's chain) and ec3 (AEC3 alone at 16 kHz), main with its 2 noise replicas.
    args=()
    for s in $(bench_scenarios "$shard"); do args+=(--scenario "$s"); done
    for chain in aec3 ec3; do
      python3 "$repo/tools/offline-bench/bench.py" --jobs "$jobs" --chain "$chain" "${args[@]}" \
        --corpus "${BENCH_CORPUS:-$RUNNER_TEMP/corpus}" --out "$OUT/$chain/$shard" \
        --variant "main=exe:$MAIN/bench/bench" --variant "cand=exe:$CAND/bench/bench" > "$OUT/$chain-$shard.log" 2>&1 ||
        { tail -n 30 "$OUT/$chain-$shard.log"; exit 1; }
      grep '^VERDICT' "$OUT/$chain/$shard/report.txt"
      # The calls' results are kept in the report folder; only the reports go on.
      rm -rf "$OUT/$chain/$shard/results" "$OUT/$chain/$shard/trees"
    done
    ;;
  simfeed)
    # a10cv/feed/feed.py: aec3sim's MID and SHORT calls (simdump) through the bench driver.
    trees=$OUT/trees
    mkdir -p "$trees/main/build" "$trees/cand/build"
    ln -sf "$MAIN/bench/bench" "$trees/main/build/bench"
    ln -sf "$CAND/bench/bench" "$trees/cand/build/bench"
    FEEDVARS=cand FEEDTREES=$trees FEED_CALLS=$RUNNER_TEMP/feed-calls FEED_SIMDUMP=$MAIN/simdump \
      python3 "$here/simfeed/feed.py" "$jobs" > "$OUT/simfeed.txt"
    cat "$OUT/simfeed.txt"
    rm -rf "$trees"
    ;;
  jpsim)
    # wt3/jpsim: run.py main,cand (words and echo after the jumps, the reference without
    # jumps) and falsej.py main,cand (jumps logged in calls without one).
    jp=$OUT/jp
    mkdir -p "$jp/p/main" "$jp/p/cand"
    cp "$MAIN/jp" "$jp/p/main/jp"
    cp "$CAND/jp" "$jp/p/cand/jp"
    JP_DIR=$jp JOBS=$jobs python3 "$here/jpsim/run.py" main,cand > "$OUT/jpsim.txt"
    JP_DIR=$jp JOBS=$jobs python3 "$here/jpsim/falsej.py" main,cand >> "$OUT/jpsim.txt"
    cat "$OUT/jpsim.txt"
    rm -rf "$jp/p"
    ;;
  *)
    echo "no measure $measure" >&2
    exit 1
    ;;
esac
