#!/usr/bin/env bash
# The release builds' Flutter and Rust, checked against the commits written in
# .github/workflows/release-build.yml (audit 21-Dec, RT206): a version number alone says
# only what a download calls itself.
#
#     tools/check-toolchain.sh <Flutter's commit> <Rust's commit>
#
# Flutter's is the one its version's tag has in github.com/flutter/flutter, Rust's the one
# of its tag in github.com/rust-lang/rust; both change with the versions. Flutter's own
# files must be as that commit has them, but on Windows, where git may write them with other
# line ends. Xcode and the Windows SDK come signed by their makers with the runner's image:
# their versions are recorded (tools/toolchain.sh).
set -euo pipefail
flutter_commit=${1:?usage: tools/check-toolchain.sh <Flutter commit> <Rust commit>}
rust_commit=${2:?usage: tools/check-toolchain.sh <Flutter commit> <Rust commit>}

fail() { echo "::error::$1"; exit 1; }

machine=$(flutter --version --machine)
framework=$(printf '%s' "$machine" | sed -n 's/.*"frameworkRevision": *"\([^"]*\)".*/\1/p')
[[ $framework == "$flutter_commit" ]] || fail "Flutter is ${framework:-unknown}, not $flutter_commit"
root=$(printf '%s' "$machine" | sed -n 's/.*"flutterRoot": *"\([^"]*\)".*/\1/p')
if [[ ${RUNNER_OS:-} != Windows ]]; then
    [[ -d $root ]] || fail "Flutter's folder is not known"
    [[ $(git -C "$root" rev-parse HEAD) == "$flutter_commit" ]] || fail "Flutter's files are of another commit"
    git -C "$root" diff --quiet HEAD -- || fail "Flutter's files are not those of its commit"
fi
rust=$(rustc -vV | sed -n 's/^commit-hash: \([0-9a-f]*\).*/\1/p')
[[ $rust == "$rust_commit" ]] || fail "Rust is ${rust:-unknown}, not $rust_commit"
echo "Flutter $framework and Rust $rust, as written"
