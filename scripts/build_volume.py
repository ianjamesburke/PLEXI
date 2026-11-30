#!/usr/bin/env python3
"""Where Cargo's intermediate output goes, and proof that it is not the Data volume.

A build volume is configured when Cargo's resolved `build_directory` is under
/Volumes and outside the checkout (`build.build-dir` in ~/.cargo/config.toml). With none configured,
nothing here refuses, records or removes anything.

With one configured, every check must pass before anything compiles: the mount
point is a real directory, a separate device, an APFS volume in the same
container as the home directory, and the build directory stays on it. A leftover
folder at the mount point is an ordinary directory on the Data volume; building
there would put output back into Time Machine's local snapshots, so it refuses.

  build_volume.py check             verify for the current Cargo project; log and record its build dir
  build_volume.py path <tree>       print that worktree's own build dir on the volume, if any
  build_volume.py remove <tree>     delete it
  build_volume.py discard <dir> <tree>  delete what `path` printed, once <tree> itself is gone
  build_volume.py sweep [delete]    list (or delete) this repo's build dirs whose worktree is gone
"""
from collections import namedtuple
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys

VOLUMES = Path("/Volumes")
REPO = Path(__file__).resolve().parents[1]
# One JSON file per build dir a lease wrapper built into: Cargo names the dirs by
# hash and does not record which workspace a hash belongs to.
RECORDS = "plexi-build-dirs"
# The end of a `{workspace-path-hash}` build dir. Only such a dir belongs to one
# workspace; anything else may be shared and is never removed.
WORKSPACE_HASH = re.compile(r"/[0-9a-f]{2}/[0-9a-f]{14}$")
# Set by a slot run or a caller's shell; they say nothing about another tree.
OVERRIDES = ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR")

Build = namedtuple("Build", "workspace target build volume")


class VolumeError(OSError):
    """The configured build volume cannot be used."""


def refuse(mount, why, fix=None):
    raise VolumeError(
        f"refusing to use build volume {mount}: {why}. Nothing falls back to the Data volume. "
        f"Fix: {fix or f'`diskutil mount {mount.name}`'}; to stop using it, remove `build-dir` from ~/.cargo/config.toml.")


def existing(path):
    """The deepest ancestor of `path` (or `path`) that exists."""
    path = Path(path)
    while not os.path.lexists(path):
        path = path.parent
    return path


def mount_point(path):
    """The /Volumes/<name> that `path` is on by name, directly or through a symlink."""
    for candidate in (os.path.normpath(path), os.path.realpath(path)):
        for root in (VOLUMES, Path(os.path.realpath(VOLUMES))):
            if Path(candidate) != root and Path(candidate).is_relative_to(root):
                return root / Path(candidate).relative_to(root).parts[0]
    return None


def device(path):
    return os.stat(path).st_dev


def apfs_container(path):
    """`disk3` for a path on /dev/disk3s5 (APFS), else None."""
    result = subprocess.run(["/bin/df", "-P", "-T", "apfs", str(path)], capture_output=True, text=True, check=False)
    match = re.search(r"^/dev/(disk\d+)s\d+", result.stdout, re.MULTILINE)
    return match.group(1) if result.returncode == 0 and match else None


def verify(path):
    """Return the mount point `path` needs, refusing unless it is a usable build volume.
    None when `path` is not on a volume at all."""
    mount = mount_point(path)
    if mount is None:
        return None
    try:
        info = os.lstat(mount)
    except FileNotFoundError:
        refuse(mount, "it is not mounted")
    if not stat.S_ISDIR(info.st_mode):
        refuse(mount, "the mount point is a symlink or a file, not a mounted volume", f"remove {mount}, then `diskutil mount {mount.name}`")
    if device(mount) == device(VOLUMES):
        refuse(mount, "it is an ordinary folder on the Data volume, not a mounted volume",
               f"`sudo rmdir {mount}` (look inside first), then `diskutil mount {mount.name}`")
    if device(mount) == device(Path.home()):
        refuse(mount, "it is the wrong device: the one holding the home directory")
    container, home = apfs_container(mount), apfs_container(Path.home())
    if container is None or container != home:
        refuse(mount, f"it is the wrong device: APFS container {container}, expected {home} (the home directory's)",
               f"eject it, then `diskutil mount {mount.name}`")
    parent = existing(path)
    if not parent.exists() or device(parent) != device(mount):
        refuse(mount, f"it is the wrong device: {parent} leads off the volume", f"remove {parent}")
    if not os.access(parent, os.W_OK):
        refuse(mount, f"{parent} is not writable", f"`sudo chown $(id -un) {parent}`")
    return mount


def locate(tree, env=None):
    """Cargo's directories for the project at `tree`; None when there is no Cargo
    project or no Cargo. Refuses when its build volume is unusable."""
    tree = Path(tree).resolve()
    if not any((parent / "Cargo.toml").is_file() for parent in (tree, *tree.parents)):
        return None
    try:
        result = subprocess.run(["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"], cwd=tree,
                                env=env, capture_output=True, text=True, check=False)
    except FileNotFoundError:
        return None
    if result.returncode:
        raise VolumeError(f"cargo metadata failed in {tree}: {result.stderr.strip()}")
    data = json.loads(result.stdout)
    build = Path(data.get("build_directory") or data["target_directory"])
    workspace = Path(data["workspace_root"])
    volume = None if in_checkout(build, workspace) else verify(build)
    return Build(workspace, Path(data["target_directory"]), build, volume)


def in_checkout(build, workspace):
    """A checkout may itself be on a disk under /Volumes; its own target/ is not a build
    volume. Resolved paths, so a `target` symlink that leads elsewhere still counts."""
    if mount_point(build) is None:
        return False
    top = subprocess.run(["git", "-C", str(workspace), "rev-parse", "--show-toplevel"],
                         capture_output=True, text=True, check=False)
    roots = [workspace] + ([Path(top.stdout.strip())] if top.returncode == 0 else [])
    return any(build.resolve().is_relative_to(root.resolve()) for root in roots)


def machine_volume():
    """The build volume this machine's Cargo configuration names for this repo, verified."""
    here = locate(REPO, own_environment())
    return here.volume if here else None


def own_environment():
    return {name: value for name, value in os.environ.items() if name not in OVERRIDES}


def locate_own(tree):
    """`locate` for `tree` as its own workspace: never a parent checkout's, never the
    caller's environment."""
    if not (Path(tree) / "Cargo.toml").is_file():
        return None
    here = locate(tree, own_environment())
    return here if here and here.workspace.resolve() == Path(tree).resolve() else None


def removable(build, mount):
    """Refuse unless `build` is one workspace's hash dir, on `mount`."""
    build = Path(build)
    if not WORKSPACE_HASH.search(str(build)) or mount_point(build) != mount:
        raise VolumeError(f"{build} is not a per-workspace build dir (build-dir must end in {{workspace-path-hash}}); kept")
    if build.is_symlink() or build.resolve() != mount.resolve() / build.relative_to(mount):
        raise VolumeError(f"{build} is reached through a symlink; kept")
    return build


def own_build_dir(tree):
    """The existing build dir on the volume that belongs to `tree` alone, or None."""
    here = locate_own(tree)
    if here is None or here.volume is None or not os.path.lexists(here.build):
        return None
    return removable(here.build, here.volume)


def tree_bytes(path):
    """Bytes in regular files under `path`. Another lane's cargo may be writing
    there: a file or directory that vanishes mid-walk counts as nothing."""
    total = 0
    for directory, _dirs, files in os.walk(path):
        for name in files:
            try:
                info = os.lstat(os.path.join(directory, name))
            except FileNotFoundError:
                continue
            if stat.S_ISREG(info.st_mode):
                total += info.st_size
    return total


def record_path(mount, build):
    return mount / RECORDS / (hashlib.sha256(str(build).encode()).hexdigest() + ".json")


def git_common(tree):
    result = subprocess.run(["git", "-C", str(tree), "rev-parse", "--path-format=absolute", "--git-common-dir"],
                            capture_output=True, text=True, check=False)
    return result.stdout.strip() if result.returncode == 0 else None


def record(here):
    """Remember which workspace owns this build dir, so `sweep` can tell when it is gone."""
    common = git_common(here.workspace)
    if common is None or not WORKSPACE_HASH.search(str(here.build)):
        return
    path = record_path(here.volume, here.build)
    path.parent.mkdir(exist_ok=True)
    temporary = path.with_suffix(f".{os.getpid()}.tmp")
    temporary.write_text(json.dumps({"repository": common, "workspace": str(here.workspace), "build": str(here.build)}))
    os.replace(temporary, path)


def check():
    # A command run from outside any Cargo project may still build this repo
    # (--manifest-path, a nested just recipe), so check that project instead.
    here = locate(Path.cwd()) or locate(REPO)
    if here is None:
        return
    print(f"build-volume: target={here.target} build={here.build} volume={here.volume or 'none'}", file=sys.stderr, flush=True)
    if here.volume is not None and not os.environ.get("PLEXI_BUILD_CACHE_SLOT"):
        record(here)


def remove(tree):
    build = own_build_dir(tree)
    if build is not None:
        delete_build_dir(build, tree)


def discard(build, tree):
    """Delete the dir `path` printed for `tree`. Cargo cannot name it once the worktree is
    gone, and the deletion must not delay removing a worktree already checked as safe."""
    if os.path.lexists(tree):
        raise VolumeError(f"{tree} still exists; its build dir {build} is kept")
    mount = verify(build)
    if mount is None:
        raise VolumeError(f"{build} is not on a build volume; kept")
    if os.path.lexists(build):
        delete_build_dir(removable(build, mount), tree)


def delete_build_dir(build, tree):
    size = tree_bytes(build)
    shutil.rmtree(build)
    record_path(mount_point(build), build).unlink(missing_ok=True)
    print(f"build-volume: removed build dir={build} worktree={tree} bytes={size}", flush=True)


def sweep(delete):
    mount = machine_volume()
    if mount is None:
        print("build-volume: no build volume configured; nothing to sweep")
        return
    common = git_common(REPO)
    if common is None:
        raise VolumeError(f"sweep: {REPO} is not a git checkout; cannot tell which build dirs are its own")
    listed = subprocess.run(["git", "-C", str(REPO), "worktree", "list", "--porcelain", "-z"],
                            capture_output=True, text=True, check=True).stdout
    registered = [Path(field[len("worktree "):]) for field in listed.split("\0") if field.startswith("worktree ")]
    removed = kept = 0
    for path in sorted((mount / RECORDS).glob("*.json")):
        try:
            entry = json.loads(path.read_text())
            repository, workspace, build = entry["repository"], Path(entry["workspace"]), Path(entry["build"])
            if record_path(mount, build) != path:
                raise ValueError("record name does not match its build dir")
        except (OSError, ValueError, KeyError, TypeError) as error:
            print(f"build-volume: keep unreadable record={path}: {error}", file=sys.stderr)
            kept += 1
            continue
        if repository != common:
            continue
        away = mount_point(workspace)
        # Git may still register a worktree whose directory is missing (an unmounted
        # disk, a locked worktree); registered[0] is the main checkout, under which
        # every lane's path lies.
        if (os.path.lexists(workspace) or (away is not None and not os.path.ismount(away))
                or any(workspace.is_relative_to(tree) for tree in registered[1:])):
            kept += 1
            continue
        try:
            removable(build, mount)
        except VolumeError as error:
            print(f"build-volume: {error}", file=sys.stderr)
            kept += 1
            continue
        size = tree_bytes(build)
        print(f"build-volume: {'removed' if delete else 'would remove'} build dir={build} worktree={workspace} (gone) bytes={size}")
        if delete:
            if os.path.lexists(build):
                shutil.rmtree(build)
            path.unlink()
        removed += 1
    print(f"build-volume: sweep {'removed' if delete else 'would remove'}={removed} kept={kept} volume={mount}")


def main(args):
    if args == ["check"]:
        check()
    elif len(args) == 2 and args[0] == "path":
        build = own_build_dir(args[1])
        if build is not None:
            print(build)
    elif len(args) == 2 and args[0] == "remove":
        remove(args[1])
    elif len(args) == 3 and args[0] == "discard":
        discard(Path(args[1]), args[2])
    elif args in (["sweep"], ["sweep", "delete"]):
        sweep(delete=len(args) == 2)
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"build-volume: {error}", file=sys.stderr)
        sys.exit(1)
