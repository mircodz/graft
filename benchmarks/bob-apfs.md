# Before Graft: copying the Cargo cache

We started with a question: how much faster would a plain Git worktree be if it came with a warm `target/` directory?

To find out, we [tried it in Python](bob_apfs.py) using APFS `clonefile`. Copying the cache added about 5 ms to workspace creation, but the first edit passed `cargo check` in under a second instead of just over four. By the second edit, every setup was rebuilding just one artifact.

This was a prototype. For the Rust CLI numbers, see [Graft's benchmarks](README.md).

## Results

| Backend | Create 1 | Create 2 | Create 10 | Create 50 (4 at once) | First verified | Incremental | Cycle |
|---|---:|---:|---:|---:|---:|---:|---:|
| Git | 72.5 | 98.8 | 450.2 | 1785.2 | 4137.8 | 229.4 | 4476.9 |
| Rift filtered | 83.7 | 116.1 | 1009.0 | 1885.4 | 4154.3 | 222.9 | 4572.2 |
| Rift --copy-all | 13.9 | 21.4 | 107.6 | 439.7 | 901.0 | 237.7 | 1337.3 |
| Git + clonefile | 77.6 | 101.1 | 459.9 | 1781.8 | 967.6 | 233.6 | 1314.8 |

All times are in milliseconds. Each number is the median of five rounds in randomized order. Creation covers the whole batch. Only the single-workspace test ran Cargo:

- **First verified** includes creation, an edit to `MAX_FRAME_BYTES` and `cargo check --frozen -p bob-rpc --lib`.
- **Incremental** is the second edit and check.
- **Cycle** includes both checks, applying the patch to a temporary Git index and removing the workspace. We checked that every setup produced the same Git tree.

## Why stop at four concurrent creates?

We initially tried starting all 50 at once. Git took about 11 seconds in the two rounds that finished. In the third, `git worktree add --detach` failed while reading another worktree's `commondir`. We kept the [partial run](bob-apfs.jsonl) and [reran the 50-workspace test](bob-apfs-capped.jsonl) with four creates at a time. Git finished in about 1.8 seconds. The table uses that second run for the 50-workspace column.

## Reproduce the prototype

We used an Apple M4 Pro running macOS on APFS, Apple Git 2.50.1, Cargo 1.99.0 and Python 3.14.5. The script clones Bob at the checked-out commit (`1a44d04` here, 516 files) and warms a 63.6 MiB `target/` before timing anything. Cache the Cargo dependencies first.

```sh
python3 benchmarks/bob_apfs.py /path/to/bob-rs /path/to/rift --sizes 1 2 10
python3 benchmarks/bob_apfs.py /path/to/bob-rs /path/to/rift --sizes 50 --jobs 4
```

Rift v0.0.13, macOS arm64 release archive SHA-256: `4e5f6d8b5c8d8d0d91482b084d05587cd30c2e6b89a48c6bcb9bebf852a9d85a`.
