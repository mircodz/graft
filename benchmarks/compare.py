"""Compare release binaries on a trusted local Bob checkout (APFS, Python 3.10+).

python3 benchmarks/compare.py /path/to/bob /path/to/rift /path/to/graft > samples.jsonl
Cargo dependencies must be cached. Cold means first Graft use, not a cold disk.
Only successful kind=trial rows belong in warm statistics. A failure stops the run.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
import os
from pathlib import Path
import platform
import random
import shutil
import tempfile
from time import perf_counter_ns

from bob_apfs import ORIGINAL, RPC, check, elapsed, emit, run


BACKENDS = ['git', 'rift', 'rift-all', 'graft']


def cargo(path, workspace):
    if not workspace:
        return check(path)
    return run(path, 'cargo', 'check', '--frozen', '--workspace', '--target-dir',
               path / 'target', '--message-format=json')


def cache_signature(repo):
    target = repo / 'target'
    digest = sha256()
    size = 0
    for file in sorted(target.rglob('*')):
        if file.is_file():
            digest.update(os.fsencode(file.relative_to(target)) + b'\0')
            data = file.read_bytes()
            digest.update(sha256(data).digest())
            size += len(data)
    return size, digest.hexdigest()


def verify_source(path, head, original):
    identity = run(path, 'git', 'rev-parse', '--show-toplevel', 'HEAD').splitlines()
    if identity != [os.fsencode(path), head] or (path / RPC).read_bytes() != original:
        raise ValueError(f'source mismatch: {path}')
    if run(path, 'git', 'status', '--porcelain', GIT_OPTIONAL_LOCKS='0'):
        raise ValueError(f'dirty checkout: {path}')


def create(args, repo, rift, backend, names, jobs, head):
    if backend == 'graft':
        output = run(repo, args.graft, 'create', '--clean', '--cache-target', *names)
        return [Path(os.fsdecode(line)) for line in output.splitlines()]

    def one(name):
        if backend == 'git':
            path = repo.parent / name
            run(repo, 'git', 'worktree', 'add', '-q', '--detach', path, head)
            return path
        extra = ['--copy-all'] if backend == 'rift-all' else []
        output = run(repo, *rift, 'create', '--no-hooks', '--name', name, *extra)
        return Path(os.fsdecode(output.strip()))

    if len(names) == 1:
        return [one(names[0])]
    with ThreadPoolExecutor(max_workers=jobs) as pool:
        return list(pool.map(one, names))


def cleanup(args, repo, rift, backend, names, paths):
    if backend == 'graft':
        run(repo, args.graft, 'remove', '--discard', *names)
    elif backend == 'git':
        for path in paths:
            run(repo, 'git', 'worktree', 'remove', '--force', path)
    else:
        run(repo, *rift, 'remove', '--children', '--no-hooks', repo)
        run(repo, *rift, 'gc')


def exercise(row, repo, worker, edits, expected, workspace):
    for phase, data in zip(('first', 'incremental'), edits):
        start = perf_counter_ns()
        (worker / RPC).write_bytes(data)
        output = cargo(worker, workspace)
        row[phase + '_ms'] = elapsed(start)
        built = [msg['target']['name'] for msg in map(json.loads, output.splitlines())
                 if msg['reason'] == 'compiler-artifact' and not msg['fresh']]
        if 'bob_rpc' not in built:
            raise ValueError(f'{phase} edit was not compiled')
        row[phase + '_rebuilt'] = len(built)
    row['verified_ms'] = round(row['create_ms'] + row['first_ms'], 3)

    index = dict(GIT_INDEX_FILE=str(repo.parent / 'integration-index'))
    start = perf_counter_ns()
    patch = run(worker, 'git', 'diff', '--binary', 'HEAD')
    run(repo, 'git', 'read-tree', 'HEAD', **index)
    run(repo, 'git', 'apply', '--cached', data=patch, **index)
    tree = run(repo, 'git', 'write-tree', **index).strip()
    row['patch_ms'] = elapsed(start)
    if tree != expected:
        raise ValueError(f'integration tree mismatch: {tree!r} != {expected!r}')
    row['tree'] = tree.decode()


def schedule(args):
    if 'graft' in args.backends:
        yield 'cold', 'graft', 1, -1
    rng = random.Random(42)
    for size in args.sizes:
        for trial in range(args.rounds):
            for backend in rng.sample(args.backends, len(args.backends)):
                yield 'trial', backend, size, trial


def benchmark(args, root):
    seed = root / 'seed'
    run(root, 'git', 'clone', '-q', '--no-local', '--single-branch', '--no-tags', args.source, seed)
    head = run(seed, 'git', 'rev-parse', 'HEAD').strip()
    original = (seed / RPC).read_bytes()
    if original.count(ORIGINAL) != 1:
        raise ValueError('unexpected bob-rpc fixture')
    edits = [original.replace(ORIGINAL, ORIGINAL.replace(b'16', n)) for n in (b'15', b'14')]
    cargo(seed, args.workspace)
    signature = cache_signature(seed)
    artifact = next((seed / 'target/debug/deps').glob('libbob_rpc-*.rmeta')).relative_to(seed)
    payload = (seed / artifact).read_bytes()
    for backend in args.backends:
        repo = root / backend / 'bob'
        shutil.copytree(seed, repo, symlinks=True)
        if backend.startswith('rift'):
            run(repo, args.rift, '--database', repo.parent / 'rift.sqlite', 'init')
        verify_source(repo, head, original)
        if cache_signature(repo) != signature:
            raise ValueError(f'{backend}: initial cache mismatch')

    # Build the oracle independently from the worker patches, after copying all fixtures.
    (seed / RPC).write_bytes(edits[-1])
    run(seed, 'git', 'add', '--', RPC)
    expected = run(seed, 'git', 'write-tree').strip()
    emit(kind='fixture', head=head.decode(), expected_tree=expected.decode(),
         target_bytes=signature[0], target_sha256=signature[1], platform=platform.platform(),
         git=run(root, 'git', '--version').decode().strip(), cargo=run(root, 'cargo', '--version').decode().strip(),
         workspace=args.workspace, backends=args.backends, sizes=args.sizes, jobs=args.jobs,
         rounds=args.rounds, checks=args.checks, seed=42)

    completed = 0
    for kind, backend, size, trial in schedule(args):
        repo = root / backend / 'bob'
        rift = [args.rift, '--database', repo.parent / 'rift.sqlite']
        names = ['cold'] if kind == 'cold' else [f'w{trial}-{size}-{i}' for i in range(size)]
        jobs = min(4 if backend == 'graft' else args.jobs, size)
        row = dict(kind=kind, backend=backend, batch=size, jobs=jobs, trial=trial)
        try:
            free = shutil.disk_usage(root).free
            start = perf_counter_ns()
            paths = create(args, repo, rift, backend, names, jobs, head)
            row['create_ms'] = elapsed(start)
            row['volume_delta_bytes'] = free - shutil.disk_usage(root).free
            if len(paths) != size or len(set(paths)) != size:
                raise ValueError('missing or duplicate workers')
            for path in paths:
                if path.resolve() != path or repo.parent not in path.parents or path == repo:
                    raise ValueError(f'unexpected workspace path {path}')
                verify_source(path, head, original)
                if (path / RPC).samefile(repo / RPC):
                    raise ValueError('shared source file')
                if backend in ('rift-all', 'graft'):
                    if (path / artifact).samefile(repo / artifact) or (path / artifact).read_bytes() != payload:
                        raise ValueError('shared or mismatched cache artifact')
                    if size == 1 and cache_signature(path) != signature:
                        raise ValueError('worker cache mismatch')
                elif os.path.lexists(path / 'target'):
                    raise ValueError('unexpected cache')
            if kind == 'trial' and size == 1 and trial < args.checks:
                exercise(row, repo, paths[0], edits, expected, args.workspace)
            start = perf_counter_ns()
            cleanup(args, repo, rift, backend, names, paths)
            row['cleanup_ms'] = elapsed(start)
            if any(os.path.lexists(path) for path in paths):
                raise ValueError('workspace not removed')
            verify_source(repo, head, original)
            if size == 1 and cache_signature(repo) != signature:
                raise ValueError('source cache modified')
            if 'verified_ms' in row:
                row['cycle_ms'] = round(row['verified_ms'] + row['incremental_ms'] +
                                        row['patch_ms'] + row['cleanup_ms'], 3)
        except Exception as error:
            emit(**row, ok=False, error=str(error))
            emit(kind='summary', completed=completed, failures=1)
            raise
        completed += 1
        emit(**row, ok=True)
    emit(kind='summary', completed=completed, failures=0)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ('source', 'rift', 'graft'):
        parser.add_argument(arg, type=lambda p: Path(p).resolve())
    parser.add_argument('--sizes', type=int, nargs='+', default=[1, 2, 10, 50])
    parser.add_argument('--jobs', type=int, default=4, help='Git/Rift external concurrency; Graft batches internally')
    parser.add_argument('--rounds', type=int, default=5)
    parser.add_argument('--checks', type=int, default=5, help='one-worker trials to compile per backend')
    parser.add_argument('--backends', nargs='+', choices=BACKENDS, default=BACKENDS)
    parser.add_argument('--workspace', action='store_true', help='check all of Bob instead of bob-rpc')
    args = parser.parse_args()
    if min(args.jobs, args.rounds, *args.sizes) < 1 or args.checks < 0:
        parser.error('jobs, rounds and sizes must be positive; checks must be nonnegative')
    if len(set(args.backends)) != len(args.backends):
        parser.error('duplicate backend')
    for key in list(os.environ):
        if key.startswith('GIT_'):
            del os.environ[key]
    os.environ.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', GIT_TERMINAL_PROMPT='0')
    with tempfile.TemporaryDirectory(prefix='graft-compare-') as tmp:
        benchmark(args, Path(tmp).resolve())
