# Repeated-context patch benchmark

From a Jujutsu checkout, run `sh contrib/patch-bench/run.sh`. Pass a revision as the
first argument to change the baseline (default `8df669ceea89`). The script builds the
baseline and working-copy patch modules with the same optimized `rustc`; no Cargo build
or external dependencies are needed. Set `RUSTC` to select a compiler.

The fixture applies a hunk with 1,024 old lines to a 4,096-line in-memory file. Every
old line is identical. Both versions must return the same ambiguity diagnostic. Timing
is the median of 21 calls per version, alternating order, including patch parsing and
matching but excluding fixture creation and I/O. The separate allocator run measures
peak requested live bytes above the pre-call level, not RSS.

On a Ryzen 9 5950X, pinned to one logical CPU (`taskset -c 6`), Rust 1.100.1:
**12.90 ms → 0.115 ms** and **227,905 → 131,617 bytes**. This is an adversarial matcher
workload; it does not measure ordinary edit latency or the WASI host/guest boundary.
