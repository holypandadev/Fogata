#!/usr/bin/env bash
# Installs CocoaPods `version` (the one of app/macos/Podfile.lock) for this user from the gem
# files tools/cocoapods-gems.sha256 names, each checked against its SHA-256, and from what
# the Ruby here has already: no other gem is fetched. A gem it would lack makes the install
# fail rather than be taken, at whatever version is newest, from rubygems.org while a
# release is built (audit 21-Dec, RT102).
set -euo pipefail
version=${1:?usage: install-cocoapods.sh <version>}
list=$(cd "$(dirname "$0")" && pwd)/cocoapods-gems.sha256
if ! grep -Eq "  cocoapods-${version//./\\.}\.gem$" "$list"; then
    echo "::error::tools/cocoapods-gems.sha256 has no cocoapods-$version.gem"
    exit 1
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
files=()
while read -r sum file; do
    [[ -z $sum || $sum == \#* ]] && continue
    curl -fsSL --retry 3 -o "$work/$file" "https://rubygems.org/downloads/$file"
    printf '%s  %s\n' "$sum" "$file" >> "$work/sums"
    files+=("$file")
done < "$list"
(cd "$work" && shasum -a 256 -c sums)
# --local: dependencies only among these files and the gems already installed.
(cd "$work" && gem install --user-install --no-document --local "${files[@]}")
