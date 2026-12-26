#!/bin/sh
#
# Check that every package builds on its own, and that the meta-crate builds
# with each feature alone.
#
#   ./check-features.sh            everything
#   ./check-features.sh crates     only each crate by itself
#   ./check-features.sh features   only the meta-crate, one feature at a time
#
# **Why this exists.** `rustlavel` has `default = []`, and every other job in CI
# builds with `--all-features`, which turns on everything at once. That is the
# one configuration in which a missing dependency between packages cannot show:
# a feature that quietly relies on another being enabled compiles fine when all
# of them are. It is also the configuration nobody uses. An application turns on
# the three packages it wants, and `cargo build` fails for it on a line the
# workspace has never compiled.
#
# Two passes, because they find different things:
#
#   - each *feature* alone on the meta-crate: `--features oauth` must pull in
#     everything `oauth` needs, because that is what `rustlavel new --with
#     oauth` writes into an application's `Cargo.toml`;
#   - each *crate* alone: `cargo check -p rustlavel-x` resolves features for
#     that crate's own graph, not the workspace's, so it is how a crate that
#     only builds thanks to a sibling's feature is caught.
#
# `cargo check`, not `build`: the question is whether it compiles.
#
# The feature list is read from the meta-crate's manifest rather than written
# here, so adding a package does not silently leave it out.

set -u
cd "$(dirname "$0")/framework" || exit 1

mode="${1:-all}"
failed=""
count=0

run() {
  count=$((count + 1))
  printf '=== cargo check %s\n' "$*"
  # Held in a variable and printed only on failure: seventy-odd successful
  # builds are not something anybody reads.
  out=$(cargo check --quiet "$@" 2>&1)
  if [ $? -ne 0 ]; then
    printf '%s\n' "$out" | tail -n 40
    failed="$failed
  cargo check $*"
  fi
}

features() {
  # Everything under `[features]` up to the next table, minus the two that are
  # not packages. Comments and continuation lines of `full = [...]` are not
  # feature names, so only lines of the form `name = [` or `name = ["...`
  # count, and `full`'s own list is skipped by name.
  awk '
    /^\[features\]/ { in_features = 1; next }
    /^\[/ { in_features = 0 }
    in_features && /^[a-z0-9-]+ *= *\[/ {
      name = $1
      if (name != "default" && name != "full") print name
    }
  ' crates/rustlavel/Cargo.toml
}

if [ "$mode" = all ] || [ "$mode" = features ]; then
  run -p rustlavel --no-default-features
  for feature in $(features); do
    run -p rustlavel --no-default-features --features "$feature"
  done
fi

if [ "$mode" = all ] || [ "$mode" = crates ]; then
  for manifest in crates/*/Cargo.toml; do
    crate=$(basename "$(dirname "$manifest")")
    run -p "$crate"
  done
fi

printf '\n%s configurations checked\n' "$count"
if [ -n "$failed" ]; then
  printf 'FAILED:%s\n' "$failed" >&2
  exit 1
fi
echo "check-features: every configuration builds"
