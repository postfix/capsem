"""A stop or a crash of the VM loses what the guest has not written to its disk.

A marker says that content is complete, so the content has to be on disk before
the marker appears, and the marker has to appear whole. These tests record the
order of those steps and interrupt them.
"""

import os
import runpy
from pathlib import Path

import pytest

from tests.fixtures.oci.test_launch_config import SECURITY, _fake_unpack, launcher

__all__ = ["launcher"]

SOURCE = Path(__file__).resolve().parents[3] / "guest/artifacts/container"


def record(launcher, monkeypatch, root):
    """What reaches the disk, in order, as (step, names in `root` at that step)."""
    steps = []
    real_fsync, real_replace = os.fsync, os.replace

    def names():
        return sorted(path.name for path in root.iterdir()) if root.exists() else []

    def fsync(fd):
        steps.append((f"fsync {Path(os.readlink(f'/proc/self/fd/{fd}')).name}", names()))
        real_fsync(fd)

    def replace(source, target, **kwargs):
        steps.append((f"rename {Path(source).name} {Path(target).name}", names()))
        real_replace(source, target, **kwargs)

    monkeypatch.setattr(os, "fsync", fsync)
    monkeypatch.setattr(os, "replace", replace)
    monkeypatch.setattr(launcher, "flush_filesystem", lambda path: steps.append((f"flush {path.name}", names())),
                        raising=False)
    return steps


def test_the_unpacked_root_is_on_disk_before_it_is_marked_ready(launcher, tmp_path, monkeypatch):
    _, _, digest = _fake_unpack(launcher, tmp_path, monkeypatch)
    name = digest.removeprefix("sha256:")
    steps = record(launcher, monkeypatch, launcher.ROOTS / name)

    launcher.unpacked_root(digest, SECURITY["id_map"], launcher.image_share)

    complete = ["bundle", "image.json", "runtime.json"]
    assert steps == [
        (f"flush {name}", complete),
        ("fsync ready.new", sorted([*complete, "ready.new"])),
        ("rename ready.new ready", sorted([*complete, "ready.new"])),
        (f"fsync {name}", ["bundle", "image.json", "ready", "runtime.json"]),
    ]


def test_an_unpack_interrupted_before_the_disk_has_it_is_unpacked_again(launcher, tmp_path, monkeypatch):
    unpacks, _, digest = _fake_unpack(launcher, tmp_path, monkeypatch)
    flush = getattr(launcher, "flush_filesystem", None)

    def stopped(path):
        raise KeyboardInterrupt("the VM stopped")

    monkeypatch.setattr(launcher, "flush_filesystem", stopped, raising=False)
    with pytest.raises(KeyboardInterrupt):
        launcher.unpacked_root(digest, SECURITY["id_map"], launcher.image_share)
    assert not (launcher.ROOTS / digest.removeprefix("sha256:") / "ready").exists()

    monkeypatch.setattr(launcher, "flush_filesystem", flush)
    launcher.unpacked_root(digest, SECURITY["id_map"], launcher.image_share)
    assert len(unpacks) == 2


def test_an_image_volume_is_on_disk_before_it_takes_its_name(launcher, tmp_path, monkeypatch):
    monkeypatch.setattr(launcher, "VOLUMES", tmp_path / "volumes")
    monkeypatch.setattr(launcher.os, "chown", lambda *args: None)
    rootfs = tmp_path / "rootfs"
    rootfs.mkdir()
    target = launcher.volume_dir("/data")
    steps = record(launcher, monkeypatch, launcher.VOLUMES)

    launcher.prepare_volumes({"/data": {}}, rootfs, SECURITY["id_map"])

    staging = f"{target.name}.new"
    assert steps == [(f"flush {staging}", [staging]), ("fsync volumes", [target.name])]


def test_flushing_a_filesystem_reaches_the_kernel_and_reports_a_failure(launcher, tmp_path):
    launcher.flush_filesystem(tmp_path)
    with pytest.raises(FileNotFoundError):
        launcher.flush_filesystem(tmp_path / "missing")


def interrupted_once(monkeypatch, receipt_prefix):
    """The VM stops while the receipt is being written."""
    real = os.fsync

    def fsync(fd):
        if Path(os.readlink(f"/proc/self/fd/{fd}")).name.startswith(receipt_prefix):
            monkeypatch.setattr(os, "fsync", real)
            os.ftruncate(fd, 0)
            raise KeyboardInterrupt("the VM stopped")
        real(fd)

    monkeypatch.setattr(os, "fsync", fsync)


def test_an_interrupted_scratch_import_receipt_does_not_stop_later_starts(tmp_path, monkeypatch):
    workspace = runpy.run_path(str(SOURCE / "runtime_workspace.py"))
    home, shared, receipts = tmp_path / "home", tmp_path / "workspace", tmp_path / "receipts"
    for folder in (home, shared, receipts):
        folder.mkdir()
    interrupted_once(monkeypatch, "antigravity-scratch-v1")
    with pytest.raises(KeyboardInterrupt):
        workspace["import_scratch"](home, shared, receipts)

    workspace["import_scratch"](home, shared, receipts)
    assert (receipts / "antigravity-scratch-v1").read_bytes() == b"v1\n"


def test_an_interrupted_home_import_receipt_does_not_stop_later_starts(tmp_path, monkeypatch):
    home = runpy.run_path(str(SOURCE / "runtime_home.py"))
    seed, shared, receipts = tmp_path / "seed", tmp_path / "workspace", tmp_path / "receipts"
    for folder in (seed, shared, receipts):
        folder.mkdir()
    (seed / "kept").write_text("seed")
    interrupted_once(monkeypatch, "home-share-v1")
    with pytest.raises(KeyboardInterrupt):
        home["prepare"]([((), seed)], shared, receipts, None, None)

    home["prepare"]([((), seed)], shared, receipts, None, None)
    assert (receipts / "home-share-v1").read_bytes() == b"v1\n"
    assert (shared / "kept").read_text() == "seed"
