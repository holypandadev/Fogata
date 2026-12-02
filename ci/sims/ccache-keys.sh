#!/usr/bin/env bash
# The cache keys of ccache's folder for a commit's Linux WebRTC builds (the lib and
# aec3-tests jobs), one entry per patch stack:
#
#     ci/sims/ccache-keys.sh <commit>      (in a clone that has the commit)
#
# prints, for $GITHUB_OUTPUT:
#   ccache_key=ccache-wl-<base>-<stack>       the stack's own entry (the job adds -lib or -tests)
#   ccache_restore=<lines>                    where to start from when it has none: any entry
#                                             of this stack, then of the stacks this one grew
#                                             from (its newest patches of patches/webrtc and
#                                             patches/wrapper left out, one or two of each),
#                                             then the newest entry of any stack on this base
# <base> is what every object depends on whatever the patches: the pinned depot_tools,
# WebRTC and wrapper commits and the GN arguments (common.gn and linux-x64.gn). <stack> is
# the patches' names and contents (git's blob ids), so a candidate one patch past main
# starts from main's entry and compiles only what its patch changed.
set -euo pipefail
c=${1:?usage: ccache-keys.sh <commit>}
short() { sha1sum | cut -c 1-12; }
base=$( {
  git show "$c:tools/webrtc/pins.sh" | grep -E '^(DEPOT_TOOLS|WEBRTC|WRAPPER)_COMMIT='
  git rev-parse "$c:tools/webrtc/args/common.gn" "$c:tools/webrtc/args/linux-x64.gn"
} | short)
web=() wrap=()
while read -r l; do web+=("$l"); done < <(git ls-tree "$c" tools/webrtc/patches/webrtc/ | awk '{print $3, $4}' | sort -k 2)
while read -r l; do wrap+=("$l"); done < <(git ls-tree "$c" tools/webrtc/patches/wrapper/ | awk '{print $3, $4}' | sort -k 2)
# The stack with its newest $1 patches/webrtc and $2 patches/wrapper left out.
stack() {
  local nw=$((${#web[@]} - $1)) nr=$((${#wrap[@]} - $2))
  ((nw >= 0 && nr >= 0)) || return 1
  { printf '%s\n' "${web[@]:0:nw}"; echo '--'; printf '%s\n' "${wrap[@]:0:nr}"; } | short
}
p=ccache-wl-$base
echo "ccache_key=$p-$(stack 0 0)"
# actions/cache takes ten keys at most: the job's own key and these nine.
echo 'ccache_restore<<EOF'
echo "$p-$(stack 0 0)-"
for d in '1 0' '0 1' '2 0' '1 1' '0 2' '2 1' '1 2'; do
  # shellcheck disable=SC2086
  s=$(stack $d) && echo "$p-$s-"
done
echo "$p-"
echo EOF
