#!/usr/bin/env bash
# The tag of the last release but the one made from <commit> itself (by default the commit
# checked out), by version:
#
#     tools/last-release-tag.sh [<commit>]
#
# Not `git describe`: the commits of past releases need not be ancestors of main's (their
# tags stay where the releases were built), and then it names an older one (audit 21-Dec,
# RT202: beta 11 with beta 14 out). tools/previous-release.sh and the weekly workflow ask it.
set -euo pipefail
commit=$(git rev-parse --verify "${1:-HEAD}^{commit}")
while read -r tag; do
    [[ $(git rev-parse --verify "refs/tags/$tag^{commit}") == "$commit" ]] && continue
    echo "$tag"
    exit 0
done < <(git -c versionsort.suffix=- tag --list 'v[0-9]*' --sort=-v:refname)
echo "last-release-tag: no tag of a release is here (git fetch --tags)" >&2
exit 1
