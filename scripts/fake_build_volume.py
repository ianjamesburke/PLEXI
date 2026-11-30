"""Test-only: a copy of build_volume.py whose /Volumes is a throwaway directory.

Names listed in `mounted` read as mounted volumes on their own device and in the
given APFS container; every other path keeps its real device. Production code has
no switch for this: the fixture replaces two functions in the copied script.
"""
from pathlib import Path

SOURCE = Path(__file__).resolve().parent / 'build_volume.py'
MAIN = 'if __name__ == "__main__":'
FAKE = '''
_FAKE_MOUNTS = {mounted!r}
_real_device = device


def _fake_mount(path):
    real, root = Path(os.path.realpath(path)), Path(os.path.realpath(VOLUMES))
    return real.relative_to(root).parts[0] if real != root and real.is_relative_to(root) else None


def device(path):
    name = _fake_mount(path)
    if name not in _FAKE_MOUNTS:
        return _real_device(path)
    return _FAKE_MOUNTS[name].get("device") or -1 - sorted(_FAKE_MOUNTS).index(name)


def apfs_container(path):
    name = _fake_mount(path)
    return _FAKE_MOUNTS[name]["container"] if name in _FAKE_MOUNTS else "disk3"


'''


def fake_source(volumes, mounted):
    """build_volume.py with VOLUMES at `volumes`; `mounted` is {name: {"container": ..., "device": ...}}."""
    text = SOURCE.read_text()
    for needle in ('VOLUMES = Path("/Volumes")', MAIN):
        assert text.count(needle) == 1, needle
    text = text.replace('VOLUMES = Path("/Volumes")', f'VOLUMES = Path({str(volumes)!r})')
    return text.replace(MAIN, FAKE.format(mounted=mounted) + MAIN)
