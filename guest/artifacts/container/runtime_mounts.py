"""Host folders shared with the VM, placed in the workload at their targets.

Runs as root in the VM's launcher namespace, never on the host. The service has
checked every target; this repeats the checks that the guest can make, mounts
each share, and follows no link from the image or the workspace on the way to a
target or to the start directory.
"""

import contextlib
import dataclasses
import functools
import os
import re
import runpy
import stat
import subprocess
import unicodedata
from pathlib import Path

_workspace = runpy.run_path(str(Path(__file__).with_name("runtime_workspace.py")))

# The VM workspace seen through the workload's id map (launch.py mounts it).
WORKSPACE_VIEW = Path("/var/tmp/capsem-workspace")
# Each share as the VM sees it, then as the workload sees it. Both are outside
# the folder the launcher deletes when it ends, so no deletion reaches a share.
SHARES = Path("/run/capsem-mounts")
VIEWS = Path("/var/tmp/capsem-mounts")
TAG = "capsem-mount-"
COMMAND_TIMEOUT = 30
PASSWD_LIMIT = 1024 * 1024

# The rules of capsem-api `mounts.rs`, held to tests/fixtures/oci/mount_targets.json.
MAX_MOUNTS = 4
MAX_PATH_CHARS = 4096
SYSTEM_ROOTS = {"proc", "dev", "sys", "usr", "bin", "sbin", "lib", "lib64", "etc", "run"}
PARENT_ONLY_ROOTS = {"workspace", "home", "tmp", "scratch"}
WORKSPACE_VIEWS = {"workspace", "home"}
STAGE = ".capsem-image"
IMAGE_HOME = "capsem"
PLAIN_NAME = re.compile(r"[A-Za-z0-9._-]+")
ENTRY_KEYS = {"index", "target", "read_only"}


class MountError(Exception):
    """A mount or the start directory cannot be what the VM's record says."""

    def __init__(self, target, reason):
        super().__init__(f"{target}: {reason}")
        self.target, self.reason = target, reason


@dataclasses.dataclass(frozen=True)
class Mount:
    index: int
    target: str
    read_only: bool


def command(*argv, check=True):
    return subprocess.run(argv, check=check, timeout=COMMAND_TIMEOUT, capture_output=True, text=True)


def _reason(error):
    return (getattr(error, "stderr", None) or "").strip() or str(error)


def _converted(function):
    """The launcher handles one kind of failure from this module."""

    @functools.wraps(function)
    def call(*args):
        try:
            return function(*args)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            raise MountError("mounts", _reason(error)) from error

    return call


def _lower(name):
    # ASCII only, as the service compares.
    return name.encode("utf-8", "surrogatepass").lower().decode("utf-8", "surrogatepass")


def _parts(path):
    """The names of an absolute normalized path, or None."""
    if not isinstance(path, str) or not path.startswith("/") or len(path) > MAX_PATH_CHARS:
        return None
    if any(unicodedata.category(c) == "Cc" for c in path):
        return None
    if path == "/":
        return []
    parts = path[1:].split("/")
    return None if any(part in ("", ".", "..") for part in parts) else parts


def _key(parts):
    """Both views of the workspace are one tree, without ASCII case."""
    if parts and parts[0] in WORKSPACE_VIEWS:
        return ["workspace", *map(_lower, parts[1:])]
    return list(parts)


def _within(parts, folder):
    return parts[: len(folder)] == folder


def _overlap(left, right):
    return _within(left, right) or _within(right, left)


def _target_key(target):
    parts = _parts(target)
    if parts is None or ":" in target:
        raise MountError(target, "is not an absolute normalized path without `..`, `:` or control characters")
    if not parts:
        raise MountError(target, "cannot be the root folder")
    root, rest = parts[0], parts[1:]
    if root in SYSTEM_ROOTS:
        raise MountError(target, "is in a system folder")
    if not rest and root in PARENT_ONLY_ROOTS:
        raise MountError(target, "must name a folder below it")
    key = _key(parts)
    if root in WORKSPACE_VIEWS:
        if not all(".." not in part and PLAIN_NAME.fullmatch(part) for part in rest):
            raise MountError(target, "may use only ASCII letters, digits, `.`, `_` and `-` below /workspace and /home")
        if key[1] == STAGE:
            raise MountError(target, "is used by the image launcher")
        if key[1:] == [IMAGE_HOME]:
            raise MountError(target, "would hide the user's home")
    return key


@_converted
def checked(options):
    """The mounts of the launch options, held to the service's rules."""
    entries = options.get("mounts", [])
    if not isinstance(entries, list) or len(entries) > MAX_MOUNTS:
        raise MountError("mounts", f"is not a list of at most {MAX_MOUNTS} entries")
    mounts, keys = [], []
    for position, entry in enumerate(entries):
        target = entry.get("target") if isinstance(entry, dict) else None
        named = target if isinstance(target, str) and target else str(position)
        if not isinstance(entry, dict) or set(entry) != ENTRY_KEYS or not isinstance(target, str):
            raise MountError(named, "is not an entry of index, target and read_only")
        index, read_only = entry["index"], entry["read_only"]
        if type(index) is not int or not 0 <= index < MAX_MOUNTS or type(read_only) is not bool:
            raise MountError(named, "has an index or read_only value out of range")
        if any(mount.index == index for mount in mounts):
            raise MountError(named, f"repeats index {index}")
        key = _target_key(target)
        if any(_overlap(key, other) for other in keys):
            raise MountError(named, "overlaps another mount target")
        mounts.append(Mount(index, target, read_only))
        keys.append(key)
    return mounts


def _own_folder(parent, index):
    """`parent/INDEX` as a real folder to mount on. runc may pass through the
    parent as the workload's mapped root."""
    parent.mkdir(mode=0o711, parents=True, exist_ok=True)
    folder = parent / str(index)
    for path, mode in ((parent, 0o711), (folder, 0o700)):
        with contextlib.suppress(FileExistsError):
            path.mkdir(mode=mode)
        if not stat.S_ISDIR(path.lstat().st_mode):
            raise ValueError(f"{path} is not a folder")
        path.chmod(mode)
    return folder


@contextlib.contextmanager
def attached(mounts, id_map, user, idmap_workspace):
    """Mount each share and map it as the workspace is mapped; unmount both
    folders on the way out. Nothing is ever deleted: a folder that stays
    mounted ends with the launcher's private namespace."""
    made = []
    try:
        for mount in mounts:
            try:
                share, view = _own_folder(SHARES, mount.index), _own_folder(VIEWS, mount.index)
                # Never noexec: a project's programs must run.
                options = "nosuid,nodev,ro" if mount.read_only else "nosuid,nodev"
                command("mount", "-t", "virtiofs", "-o", options, f"{TAG}{mount.index}", str(share))
                made.append(share)
                idmap_workspace(id_map, view, user, source=str(share))
                made.append(view)
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                raise MountError(mount.target, _reason(error)) from error
        yield
    finally:
        for folder in reversed(made):
            with contextlib.suppress(OSError, subprocess.SubprocessError):
                command("umount", str(folder), check=False)


def _covering(mounts, parts):
    """The mount that shows `parts` in the workload, and the rest of the path
    below it. A later mount hides an earlier one."""
    for entry in reversed(mounts):
        destination = _parts(entry["destination"])
        if _within(parts, destination):
            return entry, parts[len(destination):]
    return None, parts


def _walk(root, rest, label, *, required):
    """Follow `rest` below `root` without following any link. A missing folder
    is fine for a mount point, which runc creates."""
    path = Path(root)
    for part in rest:
        path = path / part
        try:
            mode = os.lstat(path).st_mode
        except FileNotFoundError:
            if required:
                raise MountError(label, f"{part!r} does not exist") from None
            return
        if stat.S_ISLNK(mode):
            raise MountError(label, f"{part!r} is a symbolic link; use the real path")
        if not stat.S_ISDIR(mode):
            raise MountError(label, f"{part!r} is not a directory")


def _passwd_home(root, uid):
    """The home of `uid` in the image's /etc/passwd, read without links."""
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC
    try:
        folder = os.open(Path(root) / "etc", flags | os.O_DIRECTORY)
        try:
            descriptor = os.open("passwd", flags | os.O_NONBLOCK, dir_fd=folder)
        finally:
            os.close(folder)
    except OSError:
        return None
    with os.fdopen(descriptor, "rb") as source:
        if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
            return None
        text = source.read(PASSWD_LIMIT).decode("utf-8", "replace")
    for line in text.splitlines():
        fields = line.split(":")
        if len(fields) == 7 and fields[2] == str(uid):
            return fields[5]
    return None


def _home(config):
    environment = dict(entry.split("=", 1) for entry in config["process"]["env"])
    return environment.get("HOME") or _passwd_home(config["root"]["path"], config["process"]["user"]["uid"])


@_converted
def bind(config, mounts, image):
    """Add each mount's binds after every other mount, or refuse the workload."""
    if not mounts:
        return
    existing = config["mounts"]
    views = [
        _parts(entry["destination"])
        for entry in existing
        if entry["type"] == "bind" and entry["source"] == str(WORKSPACE_VIEW)
    ]
    scratch = _parts(f"{_workspace['HOME']}/{_workspace['SCRATCH']}")
    others = [parts for parts in (_parts(entry["destination"]) for entry in existing) if parts not in views]
    volumes = [_parts(path.rstrip("/")) or [] for path in (image.get("config") or {}).get("Volumes") or {}]
    home = _parts((_home(config) or "").rstrip("/"))
    added = []
    for mount in mounts:
        parts, target = _parts(mount.target), mount.target
        key = _key(parts)
        # A /home volume is copied into the workspace tree, not mounted.
        if any(_within(_key(volume) if views else volume, key) for volume in volumes):
            raise MountError(target, "would hide an image volume")
        if scratch in views and _overlap(key, _key(scratch)):
            raise MountError(target, "overlaps the Antigravity folder")
        if home is not None and _within(_key(home), key):
            raise MountError(target, "would hide the user's home")
        if any(_within(other, parts) for other in others):
            raise MountError(target, "would hide a folder of the runtime")
        # A target in one view of the workspace is shown in every view.
        in_view = bool(views) and parts[0] in WORKSPACE_VIEWS
        for destination in [view + parts[1:] for view in views] if in_view else [parts]:
            entry, rest = _covering(existing, destination)
            if entry is None:
                _walk(config["root"]["path"], rest, target, required=False)
            elif entry["type"] == "bind":
                _walk(entry["source"], rest, target, required=False)
            added.append({
                "destination": "/" + "/".join(destination),
                "type": "bind",
                "source": str(VIEWS / str(mount.index)),
                "options": ["bind", "ro" if mount.read_only else "rw", "nosuid", "nodev"],
            })
    existing.extend(added)


@_converted
def start_directory(config, options):
    """Start the workload in the requested folder, which must exist as the
    workload will see it: runc would create a missing one, possibly in the
    user's project."""
    workdir = options.get("workdir")
    if workdir is None:
        return
    parts = _parts(workdir)
    if parts is None:
        raise MountError(str(workdir), "is not an absolute normalized path")
    entry, rest = _covering(config["mounts"], parts)
    if entry is None:
        _walk(config["root"]["path"], rest, workdir, required=True)
    elif entry["type"] == "bind":
        _walk(entry["source"], rest, workdir, required=True)
    elif rest:
        raise MountError(workdir, f"is below the temporary folder {entry['destination']}, which is empty at start")
    config["process"]["cwd"] = workdir
