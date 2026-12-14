#!/bin/bash
# Checks that crates/carlink/vectors/ is an exact copy of Sentry Mate's
# vectors at the commit named in crates/carlink/vectors/SOURCE (spec I.8,
# vectors/README.md, question Q99). Needs no credentials: the Sentry Mate
# repository is public.
#
# Usage: tools/check-carlink-vectors.sh [SENTRY_MATE]
#   SENTRY_MATE  a git URL (default: the public GitHub repository) or a local
#                Sentry Mate checkout that has the commit.
#
# Compared: every file in the folder (SHA256SUMS included), except SOURCE and
# pi-extra/ (the Pi's own files) on this side and pi-extra/ on Sentry Mate's
# side. The commit must also be on Sentry Mate's main (Q99: GitHub serves
# commits of forks under the same address). Any difference, missing file,
# extra file or a commit not on main fails (exit 1); a commit that cannot be
# fetched fails with exit 2.
set -euo pipefail

repo=${1:-https://github.com/skittles-fivem/Sentry-Mate.git}
root=$(cd "$(dirname "$0")/.." && pwd)
ours="$root/crates/carlink/vectors"
path=crates/carlink/vectors

sha=$(tr -d '[:space:]' < "$ours/SOURCE")
if ! [[ "$sha" =~ ^[0-9a-f]{40}$ ]]; then
  echo "vectors/SOURCE does not hold a full commit id: '$sha'" >&2
  exit 1
fi

work=$(mktemp -d)
# Fetch starts git's clean-up in the background; it would still write here
# while the folder is removed. The result of the comparison is what counts.
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=gc.auto GIT_CONFIG_VALUE_0=0
export GIT_CONFIG_KEY_1=maintenance.auto GIT_CONFIG_VALUE_1=false
trap 'rm -rf "$work" || true' EXIT
mkdir -p "$work/theirs"

if [ -d "$repo" ]; then
  git -C "$repo" cat-file -e "$sha^{commit}" 2>/dev/null ||
    { echo "$repo has no commit $sha" >&2; exit 1; }
  on_main=
  for ref in refs/remotes/origin/main refs/heads/main; do
    if git -C "$repo" rev-parse -q --verify "$ref" >/dev/null &&
       git -C "$repo" merge-base --is-ancestor "$sha" "$ref"; then
      on_main=1
      break
    fi
  done
  [ -n "$on_main" ] ||
    { echo "Commit $sha is not on main (or origin/main) in $repo; fetch it first" >&2; exit 1; }
  git -C "$repo" archive --format=tar "$sha" -- "$path" | tar -x -C "$work/theirs"
else
  git init -q "$work/git"
  # Three tries, so a brief GitHub hiccup does not fail a build. A commit
  # that stays unreachable (network down, force-pushed away, repository no
  # longer public) still fails, and says so.
  fetched=
  for try in 1 2 3; do
    if git -C "$work/git" fetch -q --depth 1 --no-tags "$repo" "$sha"; then
      fetched=1
      break
    fi
    [ "$try" = 3 ] || sleep $((try * 5))
  done
  if [ -z "$fetched" ]; then
    echo "Could not fetch Sentry Mate commit $sha from $repo (3 tries)." >&2
    echo "The files were not compared. Offline, cargo test still checks them against crates/carlink/tests/vectors.sha256." >&2
    exit 2
  fi
  git -C "$work/git" archive --format=tar FETCH_HEAD -- "$path" | tar -x -C "$work/theirs"
  # Main's commits (no trees or files where the server can filter), in a
  # repository of their own: the shallow copy above cannot take them.
  git init -q "$work/main"
  if ! git -C "$work/main" fetch -q --filter=tree:0 --no-tags "$repo" +refs/heads/main:refs/sm/main 2>"$work/main.err"; then
    cat "$work/main.err" >&2
    echo "Could not fetch Sentry Mate's main from $repo; the commit was not checked." >&2
    exit 2
  fi
  git -C "$work/main" merge-base --is-ancestor "$sha" refs/sm/main ||
    { echo "Sentry Mate commit $sha is not on main" >&2; exit 1; }
fi

theirs="$work/theirs/$path"
[ -d "$theirs" ] || { echo "Sentry Mate commit $sha has no $path" >&2; exit 1; }

# The Pi's copy without its own files.
mkdir -p "$work/ours"
cp -a "$ours/." "$work/ours/"
rm -rf "$work/ours/SOURCE" "$work/ours/pi-extra" "$theirs/pi-extra"

if diff -r "$theirs" "$work/ours" > "$work/diff"; then
  echo "carlink vectors match Sentry Mate $sha ($(find "$theirs" -type f | wc -l) files)"
else
  sed -e "s|$theirs|sentry-mate:$path|g" -e "s|$work/ours|pi:$path|g" "$work/diff" | head -50 >&2
  echo "carlink vectors differ from Sentry Mate $sha: copy them again from that commit, or update SOURCE" >&2
  exit 1
fi
