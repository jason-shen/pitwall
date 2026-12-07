#!/bin/sh
# Ships the version `make bump` left in Cargo.toml: commits the version as
# "Release vX.Y.Z", tags it and pushes both. The pushed tag starts
# .github/workflows/release.yml, which builds, releases and updates the
# cask, then redeploys the website.
#
# DRY_RUN=1 runs every check and says what it would do, without doing it.
set -eu
cd "$(dirname "$0")/.."

die() { echo "push: $*" >&2; exit 1; }

remote=${REMOTE:-origin}
branch=${BRANCH:-main}
files="Cargo.toml Cargo.lock website/index.html website/zh/index.html"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$version" ] || die "no version in Cargo.toml"
tag="v$version"

here=$(git rev-parse --abbrev-ref HEAD)
[ "$here" = "$branch" ] || die "on $here; releases go out from $branch"
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  die "$tag already exists; make bump for a new version"
fi
git fetch --quiet "$remote" "$branch" --tags
git merge-base --is-ancestor "$remote/$branch" HEAD \
  || die "$branch is behind $remote/$branch; pull first"
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  die "$tag is already on $remote; make bump for a new version"
fi

# What you built and tried has to be what ships: anything uncommitted
# outside the version files would be left out of the release.
# shellcheck disable=SC2086
others=$(git status --porcelain -- . $(for f in $files; do printf ' :(exclude)%s' "$f"; done))
[ -z "$others" ] || die "uncommitted changes that wouldn't be in $tag; commit or stash them first:
$others"

# shellcheck disable=SC2086
bumped=$(git status --porcelain -- $files)
if [ -n "$bumped" ]; then
  echo "Committing $tag:"
  # shellcheck disable=SC2086
  git diff --stat HEAD -- $files
else
  echo "Tagging $tag on what's committed"
fi
if [ "${DRY_RUN:-}" = 1 ]; then
  echo "(dry run: nothing committed, tagged or pushed)"
  exit 0
fi

if [ -n "$bumped" ]; then
  # shellcheck disable=SC2086
  git add $files
  git commit --quiet -m "Release $tag"
fi
git tag -a "$tag" -m "Pitwall $version"
# Atomic, so the tag never lands without the commit that it names.
git push --atomic "$remote" "$branch" "$tag"

echo "Pushed $tag. The release builds at:"
url=$(git remote get-url "$remote" | sed -e 's#^git@github.com:#https://github.com/#' -e 's#\.git$##')
echo "  $url/actions"
