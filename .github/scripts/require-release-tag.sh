#!/bin/sh
# Refuses to go on unless the workflow was run on a release tag whose commit
# is on main: a deploy started by hand, or a build for a published release.
#
#   REF_TYPE=tag REF_NAME=v1.2.3 .github/scripts/require-release-tag.sh
#
# REF_TYPE and REF_NAME are github.ref_type and github.ref_name. Run it in a
# checkout of that tag with the history of main, which actions/checkout gives
# with fetch-depth: 0. Prints the version without its "v" on success.
set -eu

ref_type=${REF_TYPE:-}
ref_name=${REF_NAME:-}

fail() {
  echo "::error::$1" >&2
  exit 1
}

if [ "$ref_type" != tag ] || ! printf '%s\n' "$ref_name" | grep -Eq '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'; then
  fail "This workflow takes a release tag such as v1.2.3, and was run on the $ref_type \"$ref_name\". Choose the tag under \"Use workflow from\"."
fi

head=$(git rev-parse HEAD)
tagged=$(git rev-parse --verify --quiet "refs/tags/$ref_name^{commit}") ||
  fail "The tag $ref_name is not in this checkout."
[ "$head" = "$tagged" ] || fail "The checkout is $head, not the commit $ref_name names."

git rev-parse --verify --quiet refs/remotes/origin/main >/dev/null ||
  fail "main is not in this checkout. Check out with fetch-depth: 0."
git merge-base --is-ancestor "$head" refs/remotes/origin/main ||
  fail "The tag $ref_name is on a commit that is not on main. Only a release made from main goes out."

printf '%s\n' "${ref_name#v}"
