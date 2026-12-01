#!/usr/bin/env bash
# The far sides the series play as b's voice and music, the same files the PC's series use
# (music.wav: a2/sounds2/music.wav, 30 s; voice.wav: winaec/sig-voice.wav, 70 s), kept in the
# repository encrypted (ci/sounds.tar.gz.gpg, AES-256 with gpg): the voice's origin is not
# known and the music is made from GPL-licensed samples, so neither is published as is.
# Unpacks them into ci/sounds/ and checks them against ci/sounds.sha256.
#
#   SERIES_SOUNDS_KEY=<passphrase> ci/sounds.sh
#
# On the PC the files can be copied into ci/sounds/ instead.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$HERE/sounds"
if ! (cd "$HERE/sounds" && sha256sum --quiet -c "$HERE/sounds.sha256" > /dev/null 2>&1); then
  [ -n "${SERIES_SOUNDS_KEY:-}" ] || { echo "SERIES_SOUNDS_KEY is not set: the series' sounds cannot be unpacked" >&2; exit 1; }
  gpg --batch --quiet --passphrase-fd 3 --decrypt "$HERE/sounds.tar.gz.gpg" 3<<< "$SERIES_SOUNDS_KEY" |
    tar -xz -C "$HERE/sounds" music.wav voice.wav
  (cd "$HERE/sounds" && sha256sum --quiet -c "$HERE/sounds.sha256")
fi
echo "sounds in $HERE/sounds"
