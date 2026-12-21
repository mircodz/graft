# Workspace benchmarks

## Creating and removing workspaces

Rift created 50 workspaces about 18 ms sooner. Graft got that time back during cleanup, finishing about a second ahead overall. We saw the biggest improvement when we started removing independent worktrees in parallel: Graft's cleanup time dropped from [1.99 seconds](release-apfs.jsonl) to [1.01 seconds](release-apfs-final.jsonl).

| Workspaces | Graft: create | Rift: create | Graft: create + remove | Rift: create + remove |
|---:|---:|---:|---:|---:|
| 1 | 16.6 ms | 15.1 ms | 62.3 ms | 64.9 ms |
| 2 | 21.7 ms | 19.5 ms | 77.7 ms | 110.1 ms |
| 10 | 96.8 ms | 92.7 ms | 314.8 ms | 503.4 ms |
| 50 | 434.4 ms | 416.9 ms | 1,444.4 ms | 2,449.5 ms |

These are warm times for the whole batch, with Rift using `--copy-all`. Graft also has to prepare a checkout the first time it sees a commit. That first creation took 93 ms in one run and 349 ms in the other. We didn't measure a comparable cold start for Rift.

## Disk space

After creating 50 workspaces, free space on the APFS volume dropped by about 18.5 MiB for Graft and 17.5 MiB for Rift `--copy-all`. Plain Git worktrees used about 489 MiB by the same measure in the earlier run. These readings cover the whole volume and exclude Graft's initial template. We wouldn't read much into the 1 MiB gap.

## Run it yourself

We used an Apple M4 Pro with APFS, Git 2.50.1, Cargo 1.99.0, Bob at `1a44d04` and [Rift v0.0.13](bob-apfs.md). With Bob's Cargo dependencies cached and the Rift binary unpacked, run these commands from the Graft checkout:

```sh
export RUSTUP_TOOLCHAIN=1.99.0
cargo build --release --locked
python3 -B benchmarks/compare.py /path/to/bob-rs /path/to/rift target/release/graft --jobs 4
python3 -B benchmarks/compare.py /path/to/bob-rs /path/to/rift target/release/graft --jobs 4 --backends graft rift-all
```

The [script](compare.py) makes disposable copies of Bob with the same 63.6 MiB Cargo cache. The original runs predate automatic inheritance and template eviction. The script now passes `--clean --cache-target` to match that workload. `--jobs 4` limits Git and Rift to four concurrent commands. Graft handles its own batches.

We ran each case five times in randomized order. The table shows medians. For combined times we added the steps within each trial first. Cleanup includes Rift's garbage collection, Graft's `remove --discard` on disposable copies, or sequential Git worktree removal. Both release runs finished without failures.
