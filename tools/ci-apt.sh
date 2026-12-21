#!/usr/bin/env bash
# Installs Ubuntu packages on one of GitHub's computers, whatever its mirror of Ubuntu does
# that day. Usage: tools/ci-apt.sh <package>...
#
# GitHub's image takes Ubuntu's packages from the mirrors listed in /etc/apt/apt-mirrors.txt,
# the first one first. When that one does not answer (its name not resolving, or resolving
# to nothing that answers), or answers and then gives a few packages a minute, apt neither
# gives up nor goes on to the next in good time: one job sat there for two hours, and on
# another evening every job ran into its 20 minutes with two thirds of the packages
# fetched. So the fetching has a time of its own here (two minutes for the lists, four for
# the packages, about ten times what they take), and when it runs out the same is asked of
# another mirror, alone in the list: what was fetched already is kept, so each try has less
# left to fetch. The packages are installed once all of them are there.
#
# CI_APT_ARCHIVES=<folder>, when set, is where the packages' archives (.deb) are fetched and
# kept instead of apt's own /var/cache/apt/archives, which is root's: a workflow keeps that
# folder between runs (actions/cache, run as the runner's user), so that a run fetches only
# what is new since and a slow mirror costs little. The folder is made if missing, with the
# partial/ apt fetches into (apt hands that one to its own unprivileged user, _apt). apt takes
# an archive it finds there by its size alone, without its hashes (pkgAcqArchive), so before
# anything is fetched every archive already there is checked against the lists just fetched,
# which Ubuntu signs: a file is kept only when it is a plain file and the lists give its
# SHA-256 for its own name (<package>_<version, ':' written %3a>_<architecture>.deb, as apt
# names it); anything else is deleted, and apt fetches what is missing. That deletes the
# versions the lists no longer give too; a release's own version stays in the lists beside
# its update, so at most one more version of a package may be kept. Without it, nothing
# changes.
#
# CI_APT_SNAPSHOT=<YYYYMMDDTHHMMSSZ>, when set, fetches Ubuntu as it was at that moment, from
# Ubuntu's own archive of every moment (snapshot.ubuntu.com) in place of the mirrors: the
# same versions of the packages and of all they pull in, on any day, so that an update of
# Ubuntu changes nothing here until a workflow names a later moment, in a change of its own
# with a run of its own. The moment a workflow names is that of its last run that passed.
# GitHub's image takes Ubuntu from the list of mirrors only, so the list becomes that one
# address (apt's own APT::Snapshot leaves a list of mirrors as it is); without such a list,
# APT::Snapshot asks it of whatever the sources name.
#
# CI_APT_PINNED=1, with CI_APT_SNAPSHOT, asks for that moment and nothing else: with
# snapshot.ubuntu.com not answering, the run fails after its tries instead of going on with
# today's Ubuntu. A release is built so: what it is made with is what was tested.
#
# CI_APT_LISTS=<folder>, with CI_APT_SNAPSHOT, is where the lists an update fetched are kept,
# with the moment they are of in <folder>/snapshot: a workflow keeps it between runs beside
# CI_APT_ARCHIVES. Ubuntu's archive at a moment never changes, so lists kept for the moment
# asked are the ones an update would fetch again: they are put back and no update is asked,
# and with every archive kept too nothing is fetched from snapshot.ubuntu.com, which has held
# runs for 45 minutes while it answered a request in 8 s. Lists of another moment, or none,
# are fetched as before and then kept. The archives are still checked against these lists,
# which a run of this repository fetched and Ubuntu signed; a kept file is only as good as
# the workflow's cache, which only this repository's runs write. A retry fetches them anew.
set -uo pipefail

list=/etc/apt/apt-mirrors.txt
others=(http://archive.ubuntu.com/ubuntu/ http://azure.archive.ubuntu.com/ubuntu/
  http://us.archive.ubuntu.com/ubuntu/ http://archive.ubuntu.com/ubuntu/)
apt=(apt-get -o Acquire::Retries=3 -o Acquire::http::Timeout=30 -o Acquire::https::Timeout=30)
archives=${CI_APT_ARCHIVES:-}

[[ $# -gt 0 ]] || { echo "usage: $0 <package>..." >&2; exit 2; }
if [[ -n $archives ]]; then
  mkdir -p "$archives/partial" || exit 1
  apt+=(-o "Dir::Cache::Archives=$archives/")
fi

# Deletes everything in $archives named *.deb but the plain files whose name and SHA-256 the
# lists give together. Only names that are package names are asked of apt-cache.
check_archives() {
  local debs file name names=() known='' sum kept=0 deleted=0
  shopt -s nullglob dotglob
  debs=("$archives"/*.deb)
  shopt -u nullglob dotglob
  for file in "${debs[@]}"; do
    name=${file##*/}
    name=${name%%_*}
    [[ $name =~ ^[a-z0-9][a-z0-9+.-]*$ ]] && names+=("$name")
  done
  if (( ${#names[@]} > 0 )); then
    # "<file name apt gives the archive> <sha256>" for each version the lists give.
    known=$(apt-cache show -- "${names[@]}" 2> /dev/null | awk '
      function out() {
        if (p != "" && v != "" && a != "" && s != "") { gsub(/:/, "%3a", v); print p "_" v "_" a ".deb " s }
        p = v = a = s = ""
      }
      /^Package: / { p = $2 } /^Version: / { v = $2 } /^Architecture: / { a = $2 } /^SHA256: / { s = $2 }
      /^$/ { out() } END { out() }')
  fi
  for file in "${debs[@]}"; do
    if [[ -f $file && ! -L $file ]] && sum=$(sha256sum < "$file" 2> /dev/null) &&
      grep -qxF -- "${file##*/} ${sum%% *}" <<< "$known"; then
      kept=$((kept + 1))
    else
      sudo rm -rf -- "$file"
      deleted=$((deleted + 1))
    fi
  done
  echo "archives kept from before: $kept as the lists give them, $deleted deleted"
}

snapshot=${CI_APT_SNAPSHOT:-}
pinned=${CI_APT_PINNED:-}
[[ -z $pinned || -n $snapshot ]] ||
  { echo "::error::CI_APT_PINNED without a CI_APT_SNAPSHOT to keep to"; exit 2; }
lists=${CI_APT_LISTS:-}
[[ -n $snapshot ]] || lists=
if [[ -n $snapshot ]]; then
  [[ $snapshot =~ ^[0-9]{8}T[0-9]{6}Z$ ]] ||
    { echo "::error::CI_APT_SNAPSHOT is no moment (YYYYMMDDTHHMMSSZ): $snapshot"; exit 2; }
  echo "Ubuntu as it was at $snapshot (snapshot.ubuntu.com)"
  if [[ -f $list ]]; then
    url=https://snapshot.ubuntu.com/ubuntu/$snapshot/
    printf '%s\tpriority:1\n' "$url" | sudo tee "$list" > /dev/null
    others=("$url" "$url" "$url" "$url")
  else
    apt+=(-o "APT::Snapshot=$snapshot")
  fi
fi
[[ -f $list ]] && echo "mirrors: $(tr -s '\t\n' ' ' < "$list")"

# The lists of $snapshot kept in $lists put back in apt's place; fails when none are kept.
lists_back() {
  [[ -n $lists && -f $lists/snapshot && $(< "$lists/snapshot") == "$snapshot" ]] || return 1
  compgen -G "$lists/*Release" > /dev/null || return 1
  sudo find "$lists" -maxdepth 1 -type f ! -name snapshot -exec cp -t /var/lib/apt/lists/ {} + ||
    return 1
  echo "lists of $snapshot kept from before: no update asked"
}

# The lists of the snapshot apt just fetched kept in $lists, named by $snapshot. Only those of
# the sources the snapshot answers for (the image's list of mirrors made that one address, or
# snapshot.ubuntu.com itself): the other sources of the image (packages.microsoft.com and the
# like) are not pinned to the moment, so theirs are not kept, and with an update skipped apt
# simply does not know them, as nothing here is installed from them.
lists_keep() {
  [[ -n $lists ]] || return 0
  local prefixes file prefix n=0
  # Each list's file name up to its "_dists_": the same for a source's Release and indexes.
  # shellcheck disable=SC2016 # apt's own fields, not the shell's
  prefixes=$("${apt[@]}" indextargets --format '$(FILENAME) $(REPO_URI)' 2> /dev/null |
    awk '$2 ~ /snapshot\.ubuntu\.com|apt-mirrors\.txt/ { sub(/_dists_.*/, "_dists_", $1); print $1 }' |
    sort -u)
  if ! { mkdir -p "$lists" && find "$lists" -maxdepth 1 -type f -delete; }; then
    echo "::warning::the lists could not be kept"
    return 0
  fi
  if [[ -n $prefixes ]]; then
    for file in /var/lib/apt/lists/*; do
      [[ -f $file && ${file##*/} != lock ]] || continue
      while read -r prefix; do
        if [[ $file == "$prefix"* ]]; then
          cp -- "$file" "$lists/" || { n=-1; break 2; }
          n=$((n + 1))
          break
        fi
      done <<< "$prefixes"
    done
  fi
  if (( n > 0 )) && compgen -G "$lists/*Release" > /dev/null; then
    echo "$snapshot" > "$lists/snapshot"
    echo "kept $n lists of $snapshot"
  else
    echo "::warning::no lists of the snapshot could be kept"
    find "$lists" -maxdepth 1 -type f -delete
  fi
}

# Ubuntu's own archive of today in place of the snapshot, for the last two tries: when
# snapshot.ubuntu.com itself does not answer (500 and 503 on every package for hours, 4 Dec),
# the run goes on with today's versions instead of failing, and says so. Lists of today are
# never kept as the snapshot's.
live=
go_live() {
  local kept=() i
  live=1
  echo "::warning::snapshot.ubuntu.com gave nothing: today's Ubuntu instead of $snapshot"
  for ((i = 0; i < ${#apt[@]}; i++)); do  # the pair "-o APT::Snapshot=<moment>" left out
    if [[ ${apt[i]} == -o && ${apt[i + 1]:-} == APT::Snapshot=* ]]; then i=$((i + 1)); continue; fi
    kept+=("${apt[i]}")
  done
  apt=("${kept[@]}")
}

fetched=
checked=
kept_lists=
lists_back && kept_lists=1
for try in 0 1 2 3 4; do
  if (( try > 0 )); then
    mirror=${others[try - 1]}
    if [[ -n $snapshot && -z $pinned ]] && (( try >= 3 )); then
      [[ -n $live ]] || go_live
      mirror=$( ((try == 3)) && echo http://azure.archive.ubuntu.com/ubuntu/ || echo http://archive.ubuntu.com/ubuntu/)
    fi
    echo "::warning::Ubuntu's packages did not come in time (try $try); asking $mirror"
    [[ ! -f $list || ( -n $snapshot && -z $live ) ]] ||
      printf '%s\tpriority:1\n' "$mirror" | sudo tee "$list" > /dev/null
  fi
  if [[ -z $kept_lists ]] || (( try > 0 )); then
    sudo timeout 120 "${apt[@]}" update || continue
    [[ -n $live ]] || lists_keep
  fi
  if [[ -n $archives && -z $checked ]]; then
    check_archives
    checked=1
  fi
  if sudo timeout 240 "${apt[@]}" install -y --no-install-recommends --download-only "$@"; then
    fetched=1
    break
  fi
done
[[ -n $fetched ]] || { echo "::error::no mirror of Ubuntu gave the packages${pinned:+ of $snapshot, and no others may be used here}"; exit 1; }
sudo "${apt[@]}" install -y --no-install-recommends "$@"
