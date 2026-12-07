#!/bin/sh
# Raises the version in Cargo.toml, Cargo.lock and the website, and stops
# there: nothing is committed, tagged or pushed, so the new version can be
# built and tried here first. `make push` ships it.
#
#   scripts/bump.sh [patch|minor|major]   0.1.0 -> 0.1.1 / 0.2.0 / 1.0.0
#   scripts/bump.sh 1.2.0-beta.1          an exact version
#
# DRY_RUN=1 checks and prints the new version without changing anything.
# SKIP_TESTS=1 skips the test run.
set -eu
cd "$(dirname "$0")/.."

die() { echo "bump: $*" >&2; exit 1; }

arg=${1:-patch}

current=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$current" ] || die "no version in Cargo.toml"

case $arg in
  patch|minor|major)
    # A prerelease bumps from its base: 1.2.0-beta.1 patch -> 1.2.1.
    base=${current%%-*}
    IFS=. read -r x y z <<EOF
$base
EOF
    case $arg in
      patch) z=$((z + 1)) ;;
      minor) y=$((y + 1)); z=0 ;;
      major) x=$((x + 1)); y=0; z=0 ;;
    esac
    next="$x.$y.$z"
    ;;
  *) next=${arg#v} ;;
esac
echo "$next" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$' \
  || die "$next isn't a version like 1.2.3 or 1.2.3-beta.1"
tag="v$next"

if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  die "$tag already exists"
fi
if [ "$next" = "$current" ]; then
  echo "Already at $current; nothing to change. make push ships it."
  exit 0
fi
echo "$current -> $next"
[ "${DRY_RUN:-}" = 1 ] && exit 0

if [ "${SKIP_TESTS:-}" != 1 ]; then
  cargo test --workspace --locked --quiet
fi

files="Cargo.toml Cargo.lock website/index.html website/zh/index.html"
# Copies to put back if a step fails. Not git checkout: these files may hold
# your own uncommitted edits too.
saved=$(mktemp -d)
for f in $files; do
  mkdir -p "$saved/$(dirname "$f")"
  cp "$f" "$saved/$f"
done
restore() {
  echo "bump: stopped; putting the files back" >&2
  for f in $files; do cp "$saved/$f" "$f"; done
  rm -rf "$saved"
}
trap restore EXIT

# Only the [workspace.package] line starts a line with `version =`.
sed -i.bak "s/^version = \"$current\"/version = \"$next\"/" Cargo.toml
rm -f Cargo.toml.bak
# Rewrites just the workspace crates' entries in the lock file.
cargo update --workspace --quiet
for page in website/index.html website/zh/index.html; do
  sed -i.bak "s#releases/tag/v[^\"]*\">v[^<]*</a>#releases/tag/$tag\">$tag</a>#g" "$page"
  rm -f "$page.bak"
done
# A build that doesn't take the new version stops here, not in CI.
cargo metadata --format-version 1 --locked >/dev/null

trap - EXIT
rm -rf "$saved"
echo "Now at $next, not committed. Try it (make install), then make push to"
echo "commit, tag and push $tag, which builds and publishes the release."
