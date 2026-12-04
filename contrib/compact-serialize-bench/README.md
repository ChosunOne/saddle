# `compact::serialize` microbenchmark

From the repository root, with `jj`, Python 3 and a `rustc` that matches an existing native `serde_json` rlib:

```sh
serde_json=$(find target/release -name 'libserde_json-*.rlib' -print | sort | head -n 1)
test -n "$serde_json" && taskset -c 6 python3 contrib/compact-serialize-bench/run.py \
  --base 983f540eedff --serde-json "$serde_json"
```

Choose a different rlib if the first one is stale or incompatible. Change `6` to an available logical CPU, or omit `taskset -c 6` to run without pinning. The driver finds other rlibs in the same build profile; pass `--deps` to specify a different dependency tree or set `RUSTC` to select the matching compiler. Nothing invokes Cargo or downloads dependencies. The driver reads the baseline via `jj file show` and the current working-tree source directly. The example pins the original baseline because the driver's default, `@-`, moves after a commit. Use `--current` with a source snapshot to pin the candidate as well. The driver prints the full source hashes and builds two optimized executables in a temporary directory. It extracts the serializer, its helpers, imports and clipping constants verbatim from each source. Both versions share the same minimal provider stand-ins and real `serde_json::Value`, including `Value` formatting. If the source moves or gains new dependencies, review the extraction before adapting it.

The deterministic fixture has 12,000 items: summaries, contributions, user and assistant text, image metadata, raw and JSON tool call inputs, and tool results. It includes whitespace and Unicode near clipping limits. Both scenarios use the same history; a 250,000-byte budget omits most of it, and the all-fit budget is the exact full output length plus the serializer's two-byte accounting allowance. Byte equality is asserted before either scenario is measured. A separate boundary check compares short slices with empty renderings, whitespace and a range of small budgets.

Wall time is the median (with min/max) of 15 five-call batches per version and scenario, after three warmup batches. The order alternates; timing uses the normal allocator, excludes setup and verification, and includes dropping each returned `String`. Heap is measured separately with a counting wrapper around `System`: peak live requested allocation bytes minus live bytes immediately before one call, including the returned string. This excludes fixture storage, allocator overhead, and any temporary allocator-internal bytes during `realloc`; it is not RSS. Neither measure includes `cut_point`, cloning history, request creation, model/provider work, or I/O.

## Recorded results

AMD Ryzen 9 5950X, Linux x86-64, pinned with `taskset -c 6` as above; `rustc 1.100.1 -O`, release `serde_json` 1.0.154. Baseline: `983f540eedff761f8d74960ab898de39f22fb197`. Candidate `compact.rs` SHA-256: `c265d89d240a5ed0343a5ff72015e83efc9c9f837147aabb33c2c78a83d4fd0d`.

| Scenario | Items kept | Identical output (bytes) | Baseline ms/call | Candidate ms/call | Baseline peak heap (bytes) | Candidate peak heap (bytes) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Mostly dropped | 169 | 246,554 | 8.977 | 0.091 | 18,314,509 | 644,664 |
| All fit | 12,000 | 17,452,228 | 17.130 | 11.636 | 52,725,902 | 45,543,674 |
