#!/usr/bin/env python3
"""List ignored lane content that is not an explicitly disposable artifact."""
import os
from pathlib import Path, PurePosixPath
import subprocess
import sys

STINT = '.stint'
GENERATED_DIRS = {('target',), ('assets', 'python')}
# Python caches and environments, rebuilt by `uv sync` or the next run: at the
# lane root or anywhere under these directories.
CACHE_NAMES = {'__pycache__', '.venv', '.pytest_cache', '.mypy_cache'}
CACHE_ROOTS = {'plugins', 'sdk', 'scripts'}
# Lane scratch that dies with the lane: run output (command logs, agent notes),
# the stint CLI's empty lock and the lane's local Codex settings, which agent
# tooling writes. Tasks and a writer journal are not scratch.
SCRATCH_DIRS = {(STINT, 'runs')}
SCRATCH_FILES = {(STINT, 'writer.lock'), ('.codex', 'config.toml')}


def disposable(root: Path, entry: str) -> bool:
    path = PurePosixPath(entry.rstrip('/'))
    parts = path.parts
    is_file = parts in SCRATCH_FILES
    allowed = (
        is_file
        or parts in GENERATED_DIRS | SCRATCH_DIRS
        or (bool(parts) and parts[-1] in CACHE_NAMES and (len(parts) == 1 or parts[0] in CACHE_ROOTS))
    )
    if not allowed or path.is_absolute() or '..' in parts:
        return False
    # Refuse paths redirected through symlinks, including the artifact itself.
    current = root
    for part in parts:
        current = current / part
        if current.is_symlink():
            return False
    return current.is_file() if is_file else current.is_dir()


def expand(root: Path, entry: str) -> list[str]:
    """Git reports a wholly ignored directory as one entry. `.stint/` holds
    scratch beside tasks, so it is judged child by child."""
    store = root / STINT
    if entry != f'{STINT}/' or store.is_symlink():
        return [entry]
    return sorted(f'{STINT}/{child.name}' + ('/' if child.is_dir() and not child.is_symlink() else '')
                  for child in store.iterdir())


def main() -> None:
    root = Path(sys.argv[1])
    result = subprocess.run(
        ['git', '-C', os.fspath(root), 'ls-files', '--others', '--ignored',
         '--exclude-standard', '--directory', '--no-empty-directory', '-z'],
        check=True, stdout=subprocess.PIPE,
    )
    for raw in result.stdout.split(b'\0'):
        if not raw:
            continue
        for path in expand(root, os.fsdecode(raw)):
            if disposable(root, path):
                print(f'cleanup: recognized disposable lane content: {path}', file=sys.stderr)
            else:
                # One visible line per entry: callers read "no output" as "nothing
                # to lose", and a shell strips newlines from captured output.
                print(path if path.isprintable() else ascii(path))


if __name__ == '__main__':
    main()
