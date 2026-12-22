#!/bin/sh
# Builds and runs opened_video/main.swift against OpenedVideo.swift and what it calls of C++
# (StreamSize.cpp), with the integration tests' clip:  run_tests.sh [clip.mp4]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
clip=${1:-"$here/../../../../integration_test/clip.mp4"}
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
target=$(uname -m)-apple-macos12
clang++ -std=c++17 -O1 -Wall -Wextra -Werror -target "$target" -c "$here/../Classes/StreamSize.cpp" \
  -o "$out/stream_size.o"
swiftc -O -target "$target" -import-objc-header "$here/../Classes/StreamSize.h" \
  -o "$out/opened_video_test" "$here/../Classes/OpenedVideo.swift" \
  "$here/opened_video/main.swift" "$out/stream_size.o" -lc++
"$out/opened_video_test" "$clip"
