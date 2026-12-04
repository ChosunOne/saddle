#!/usr/bin/env python3
"""Benchmark the production compact serializer snapshots without a Cargo build."""

import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
SOURCE = "crates/saddle/src/compact.rs"


def extract(source):
    imports = re.findall(r"^use std::(?:borrow::Cow|fmt::Write as _);$", source, re.M)
    constants = re.findall(r"^const TOOL_(?:RESULT|INPUT)_CHARS: usize = \d+;$", source, re.M)
    if len(constants) != 2 or "use std::fmt::Write as _;" not in imports:
        raise SystemExit("serializer imports or constants changed; check extraction")
    start = source.index("\nfn clip(")
    end = source.index("\npub const SYSTEM:", start)
    return "\n".join([*imports, "use crate::provider::{Item, Part};", *constants, source[start:end]])


def jj(*args):
    return subprocess.check_output(["jj", "--ignore-working-copy", "--no-pager", *args], cwd=ROOT)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="@-", help="baseline jj revision (default: @-)")
    parser.add_argument("--current", type=Path, default=ROOT / SOURCE, help="candidate compact.rs")
    parser.add_argument("--serde-json", type=Path, required=True, help="precompiled host serde_json rlib")
    parser.add_argument("--deps", type=Path, help="host profile directory containing dependency artifacts")
    parser.add_argument("--samples", type=int, default=15, help="number of timing samples per case")
    parser.add_argument("--batch", type=int, default=5, help="calls per timing sample")
    opts = parser.parse_args()
    if opts.samples < 1 or opts.batch < 1:
        parser.error("--samples and --batch must be positive")

    baseline = jj("log", "-r", opts.base, "--no-graph", "-T", 'commit_id ++ "\\n"').decode().splitlines()
    if len(baseline) != 1:
        parser.error("--base must resolve to one commit")
    baseline = baseline[0]
    serde = opts.serde_json.resolve(strict=True)
    profile = opts.deps
    if profile is None:
        profile = next((p.parent for p in serde.parents if p.name in {"deps", "build"}), serde.parent)
    libpaths = sorted({f.parent for f in profile.rglob("*.rlib")} | {serde.parent})
    rustc = os.environ.get("RUSTC", "rustc")

    with tempfile.TemporaryDirectory(prefix="compact-serialize-bench-") as scratch:
        work = Path(scratch)
        for label, origin, source in [
            ("baseline", baseline, jj("file", "show", "-r", baseline, SOURCE)),
            ("current", str(opts.current), opts.current.read_bytes()),
        ]:
            print(f"{label}: {origin} sha256={hashlib.sha256(source).hexdigest()}", flush=True)
            (work / f"{label}.rs").write_text(extract(source.decode()), encoding="utf-8")
        print(f"serde_json: {serde} sha256={hashlib.sha256(serde.read_bytes()).hexdigest()}", flush=True)
        subprocess.run([rustc, "--version"], check=True)
        (work / "harness.rs").write_bytes((HERE / "harness.rs").read_bytes())
        for mode in ("time", "heap"):
            binary = work / mode
            command = [rustc, "--edition=2024", "-O", "--extern", f"serde_json={serde}"]
            for path in libpaths:
                command += ["-L", f"dependency={path}"]
            if mode == "heap":
                command += ["--cfg", "count_heap"]
            subprocess.run([*command, str(work / "harness.rs"), "-o", str(binary)], check=True)
            subprocess.run([str(binary), str(opts.samples), str(opts.batch)], check=True)


if __name__ == "__main__":
    main()
