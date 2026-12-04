#!/bin/sh
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
base=${1:-8df669ceea89}
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
source=crates/saddle-tools/src/patch.rs
jj file show -r "$base" "$source" > "$scratch/patch_old.rs"
cp "$source" "$scratch/patch_new.rs"
cp contrib/patch-bench/harness.rs "$scratch/harness.rs"
for mode in time heap; do
    set --
    if [ "$mode" = heap ]; then set -- --cfg heap; fi
    "${RUSTC:-rustc}" --edition 2024 -O -A dead_code "$@" \
        "$scratch/harness.rs" -o "$scratch/$mode"
    "$scratch/$mode"
done
