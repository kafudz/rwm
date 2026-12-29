#!/bin/sh
# Fail unless a release tag on the remote points at exactly the commit CI
# tested. A tag can be moved or re-pushed between the CI run and the release.
# usage: check-release-tag.sh <remote> <tag> <commit>
set -u
remote=$1 tag=$2 tested=$3
refs=$(git ls-remote "$remote" "refs/tags/$tag" "refs/tags/$tag^{}") || {
    echo "release: cannot read tags from $remote" >&2
    exit 1
}
# An annotated tag lists the tag object and then, as ^{}, its commit.
commit=$(printf '%s\n' "$refs" | awk -v t="refs/tags/$tag" '
    $2 == t { plain = $1 }
    $2 == t "^{}" { peeled = $1 }
    END { print (peeled != "" ? peeled : plain) }')
if [ -z "$commit" ]; then
    echo "release: tag $tag does not exist on $remote" >&2
    exit 1
fi
if [ "$commit" != "$tested" ]; then
    echo "release: tag $tag points at $commit, but CI tested $tested" >&2
    exit 1
fi
echo "release: $tag is the tested commit $tested"
