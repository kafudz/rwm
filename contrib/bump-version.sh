#!/bin/sh
# Bump the patch version, commit, tag, and push — one release per update.
#
# Usage: contrib/bump-version.sh ["commit message"]
#   1. bumps Cargo.toml + PKGBUILDs patch version (0.1.1 -> 0.1.2, ...)
#   2. commits the bump (message argument, or a default)
#   3. tags vX.Y.Z and pushes main + the tag (GitHub Release workflow
#      runs after CI succeeds, builds the Arch package from the tag, and
#      attaches only the .pkg.tar.zst to the Release)
#
# Run this in place of a plain `git commit` for each update. Ensure any
# pending code changes are already committed first; this script only
# stages the version files.
set -eu
cd "$(dirname "$0")/.."

# Refuse to release from a dirty or unsynced tree: this script pushes
# straight to main, so anything uncommitted or unpushed would silently
# diverge from the tagged release.
if [ -n "$(git status --porcelain)" ]; then
    echo "bump-version: working tree is dirty; commit or stash first" >&2
    exit 1
fi
git fetch origin main >/dev/null 2>&1 || true
if [ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]; then
    echo "bump-version: local main differs from origin/main; pull or push first" >&2
    exit 1
fi

major=$(awk -F'"' '/^version = / {print $2}' Cargo.toml | cut -d. -f1)
minor=$(awk -F'"' '/^version = / {print $2}' Cargo.toml | cut -d. -f2)
patch=$(awk -F'"' '/^version = / {print $2}' Cargo.toml | cut -d. -f3)
next_patch=$((patch + 1))
next="$major.$minor.$next_patch"
tag="v$next"
msg=${1:-"release v$next"}

# Every PKGBUILD's pkgver (and the git PKGBUILD's pkgver() fallback) must
# match Cargo.toml. Patches based on older trees have silently reverted
# these fields before; refuse to release until they are fixed by hand.
check_pkgver() {
    want=$1
    for pkgbuild in packaging/git/PKGBUILD packaging/local/PKGBUILD packaging/release/PKGBUILD; do
        if ! grep -qx "pkgver=$want" "$pkgbuild"; then
            echo "bump-version: $pkgbuild pkgver does not match $want; fix it first" >&2
            exit 1
        fi
    done
}
check_pkgver "$major.$minor.$patch"
if ! grep -q "echo \"$major.$minor.$patch\"" packaging/git/PKGBUILD; then
    echo "bump-version: packaging/git/PKGBUILD pkgver() fallback does not match $major.$minor.$patch; fix it first" >&2
    exit 1
fi

if git tag -l "$tag" | grep -q .; then
    echo "bump-version: tag $tag already exists" >&2
    exit 1
fi

# Keep Cargo.toml and all PKGBUILDs in lockstep (pkgver, and the git-describe
# fallback in the git PKGBUILD's pkgver()).
sed -i "s/^version = \".*\"/version = \"$next\"/" Cargo.toml
sed -i "s/^pkgver=.*/pkgver=$next/" packaging/git/PKGBUILD packaging/local/PKGBUILD packaging/release/PKGBUILD
sed -i "s/echo \"$major.$minor.$patch\"/echo \"$next\"/" packaging/git/PKGBUILD
check_pkgver "$next"

# Refresh only this package's lockfile entry (never hand-edit the lockfile:
# sed on it previously matched the wrong package's version lines).
cargo update -w --offline 2>/dev/null || cargo update -w

git add Cargo.toml Cargo.lock packaging/git/PKGBUILD packaging/local/PKGBUILD packaging/release/PKGBUILD
git commit -m "$msg"
git tag "$tag"
git push origin main
git push origin "$tag"
echo "bump-version: released $tag"
