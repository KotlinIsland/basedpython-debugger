#!/usr/bin/env bash
# write the notes the tag being released carries to the file named
#
#     scripts/release_notes.sh <tag> <out>
#
# a release's notes are its tag's message, so a release is tagged with
# `git tag -a --cleanup=whitespace`, which keeps the markdown headings git's
# default cleanup strips as comments. a lightweight tag, or an annotated one
# with nothing in it, is refused: a github release that says nothing about what
# changed is a list of files. read through the api rather than out of the checkout, because
# `actions/checkout` fetches a tag's commit and not the tag object holding the
# message
set -euo pipefail

tag=$1
out=$2

ref=$(gh api "repos/$GITHUB_REPOSITORY/git/ref/tags/$tag")
kind=$(jq -r .object.type <<<"$ref")
if [ "$kind" != tag ]; then
    echo "$0: $tag is a lightweight tag, and a release's notes are its tag's message." >&2
    echo "tag it with \`git tag -a --cleanup=whitespace $tag\` and say what the release is" >&2
    exit 1
fi
# a signed tag's message ends in its signature, which is not notes
gh api "repos/$GITHUB_REPOSITORY/git/tags/$(jq -r .object.sha <<<"$ref")" --jq .message |
    awk '/^-----BEGIN (PGP|SSH) SIGNATURE-----$/ { exit } { print }' >"$out"
if ! grep -q '[^[:space:]]' "$out"; then
    echo "$0: $tag is annotated with an empty message, and a release's notes are its" >&2
    echo "tag's message. tag it again with something in it" >&2
    exit 1
fi
