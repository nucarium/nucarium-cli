#!/bin/sh
# Tests for require-release-tag.sh, in scratch repositories.
#
#   sh .github/scripts/test/require-release-tag.test.sh
set -eu

script=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)/require-release-tag.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

git_() { git -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false -c tag.gpgsign=false "$@"; }

# An upstream with main and a branch that never reached it, each tagged.
git_ init -q -b main "$work/upstream"
(
  cd "$work/upstream"
  git_ commit -q --allow-empty -m one
  git_ tag v1.0.0
  git_ commit -q --allow-empty -m two
  git_ tag v1.1.0
  git_ switch -q -c side
  git_ commit -q --allow-empty -m unreviewed
  git_ tag v9.9.9
  git_ switch -q main
)
git clone -q "$work/upstream" "$work/clone"

# expect <pass|fail> <description> <ref type> <ref name> [commit to check out]
expect() {
  want=$1 what=$2
  (cd "$work/clone" && git checkout -q --detach "${5:-$4}")
  if out=$(cd "$work/clone" && REF_TYPE=$3 REF_NAME=$4 sh "$script" 2>&1); then got=pass; else got=fail; fi
  if [ "$got" = "$want" ]; then
    echo "ok   $what"
  else
    echo "FAIL $what: wanted $want, got $got: $out"
    failures=$((failures + 1))
  fi
}

expect pass "a tag on main" tag v1.1.0
expect pass "an older tag on main" tag v1.0.0
expect fail "a tag on a commit that is not on main" tag v9.9.9
expect fail "a branch" branch main v1.1.0
expect fail "a tag that is not a version" tag v1.1 v1.1.0
expect fail "a checkout that is not the tag's commit" tag v1.1.0 v1.0.0

out=$(cd "$work/clone" && git checkout -q --detach v1.1.0 && REF_TYPE=tag REF_NAME=v1.1.0 sh "$script")
if [ "$out" = 1.1.0 ]; then echo "ok   prints the version"; else echo "FAIL prints \"$out\", not 1.1.0"; failures=$((failures + 1)); fi

# Without main's history the check cannot tell, so it refuses.
git clone -q --single-branch --branch v1.1.0 "$work/upstream" "$work/tagonly" 2>/dev/null
if (cd "$work/tagonly" && REF_TYPE=tag REF_NAME=v1.1.0 sh "$script" >/dev/null 2>&1); then
  echo "FAIL a checkout without main passed"
  failures=$((failures + 1))
else
  echo "ok   a checkout without main is refused"
fi

[ "$failures" -eq 0 ] || { echo "$failures failed"; exit 1; }
