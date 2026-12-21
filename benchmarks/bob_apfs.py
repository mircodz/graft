"""Benchmark a trusted local bob checkout on APFS with Python 3.10+ and Rift 0.0.13.

python3 bob_apfs.py /path/to/bob-rs /path/to/rift > samples.jsonl
Only the committed source is cloned. Run once with Cargo dependencies cached.
"""

import argparse
import ctypes
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from time import perf_counter_ns


BACKENDS = ['git', 'rift', 'rift-all', 'git-clonefile']
RPC = Path('crates/rpc/src/lib.rs')
ORIGINAL = b'pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;'


def run(cwd, *cmd, data=None, **env):
    result = subprocess.run(cmd, cwd=cwd, capture_output=True, input=data,
                            env={**os.environ, **env}, timeout=180)
    if result.returncode:
        raise RuntimeError(f'{cmd}: {result.stderr.decode(errors="replace")}')
    return result.stdout


def emit(**row):
    print(json.dumps(row), flush=True)


def elapsed(start):
    return round((perf_counter_ns() - start) / 1e6, 3)


def check(path):
    return run(path, 'cargo', 'check', '--frozen', '-p', 'bob-rpc', '--lib',
               '--target-dir', path / 'target', '--message-format=json')


def benchmark(args, root):
    repo = root / 'bob'
    run(root, 'git', 'clone', '-q', '--no-local', '--single-branch', '--no-tags', args.source, repo)
    head = run(repo, 'git', 'rev-parse', 'HEAD').decode().strip()
    original = (repo / RPC).read_bytes()
    if original.count(ORIGINAL) != 1:
        raise ValueError('unexpected bob-rpc fixture')
    clonefile = ctypes.CDLL(None, use_errno=True).clonefile
    clonefile.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_int]
    rift = [args.rift, '--database', root / 'rift.sqlite']
    run(repo, *rift, 'init')
    check(repo)
    emit(head=head, target_bytes=sum(p.stat().st_size for p in (repo / 'target').rglob('*') if p.is_file()),
         git=run(repo, 'git', '--version').decode().strip(), cargo=run(repo, 'cargo', '--version').decode().strip())

    def create(i):
        name = f'w{iteration}-{size}-{i}'
        if backend.startswith('rift'):
            extra = ['--copy-all'] if backend == 'rift-all' else []
            path = Path(os.fsdecode(run(repo, *rift, 'create', '--no-hooks', '--name', name, *extra).strip()))
            if path.resolve() != root / '.rifts' / 'bob' / name:
                raise ValueError(f'unexpected snapshot path {path}')
        else:
            path = root / name
            run(repo, 'git', 'worktree', 'add', '-q', '--detach', path, head)
            if backend == 'git-clonefile':
                if clonefile(os.fsencode(repo / 'target'), os.fsencode(path / 'target'), 0):
                    error = ctypes.get_errno()
                    raise OSError(error, os.strerror(error))
        return path

    rng = random.Random(42)
    tree = None
    for size in args.sizes:
        for iteration in range(args.rounds):
            for backend in rng.sample(BACKENDS, len(BACKENDS)):
                workers = min(size, args.jobs) if args.jobs else size
                row = dict(backend=backend, batch=size, trial=iteration, jobs=workers)
                free = shutil.disk_usage(root).free
                start = perf_counter_ns()
                if size == 1:
                    paths = [create(0)]
                else:
                    with ThreadPoolExecutor(max_workers=workers) as pool:
                        paths = list(pool.map(create, range(size)))
                row['create_ms'] = elapsed(start)
                row['volume_delta_bytes'] = free - shutil.disk_usage(root).free
                for path in paths:
                    if (path / 'target').is_dir() != (backend in ('rift-all', 'git-clonefile')):
                        raise ValueError('unexpected cache state')
                    if (path / RPC).read_bytes() != original or run(path, 'git', 'rev-parse', 'HEAD').strip().decode() != head:
                        raise ValueError('source mismatch')
                if size == 1 and iteration < args.checks:
                    worker = paths[0]
                    for phase, value in [('first', b'15'), ('incremental', b'14')]:
                        start = perf_counter_ns()
                        (worker / RPC).write_bytes(original.replace(ORIGINAL, ORIGINAL.replace(b'16', value)))
                        output = check(worker)
                        row[phase + '_ms'] = elapsed(start)
                        built = [msg['target']['name'] for msg in map(json.loads, output.splitlines())
                                 if msg['reason'] == 'compiler-artifact' and not msg['fresh']]
                        if 'bob_rpc' not in built:
                            raise ValueError('edit was not compiled')
                        row[phase + '_rebuilt'] = len(built)
                    # Materialize the patch as a Git tree in a throwaway index, not a commit.
                    start = perf_counter_ns()
                    patch = run(worker, 'git', 'diff', '--binary', 'HEAD')
                    index = dict(GIT_INDEX_FILE=str(root / 'integration-index'))
                    run(repo, 'git', 'read-tree', head, **index)
                    run(repo, 'git', 'apply', '--cached', data=patch, **index)
                    new_tree = run(repo, 'git', 'write-tree', **index)
                    row['patch_ms'] = elapsed(start)
                    if tree is not None and new_tree != tree:
                        raise ValueError('integration tree mismatch')
                    tree = new_tree
                    if run(repo, 'git', 'diff', '--cached', '--name-only', **index).strip().decode() != str(RPC):
                        raise ValueError('unexpected integration diff')
                start = perf_counter_ns()
                if backend.startswith('rift'):
                    run(repo, *rift, 'remove', '--children', '--no-hooks', repo)
                    run(repo, *rift, 'gc')
                else:
                    for path in paths:
                        run(repo, 'git', 'worktree', 'remove', '--force', path)
                row['cleanup_ms'] = elapsed(start)
                if any(p.exists() for p in paths) or run(repo, 'git', 'status', '--porcelain'):
                    raise ValueError('cleanup or source isolation failure')
                emit(**row)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('source', type=lambda p: Path(p).resolve())
    parser.add_argument('rift', type=lambda p: Path(p).resolve())
    parser.add_argument('--jobs', type=int, help='cap concurrent workspace creations')
    parser.add_argument('--rounds', type=int, default=5)
    parser.add_argument('--checks', type=int, default=5)
    parser.add_argument('--sizes', type=int, nargs='+', default=[1, 2, 10])
    args = parser.parse_args()
    os.environ.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', GIT_TERMINAL_PROMPT='0')
    with tempfile.TemporaryDirectory(prefix='graft-bob-') as tmp:
        benchmark(args, Path(tmp).resolve())
