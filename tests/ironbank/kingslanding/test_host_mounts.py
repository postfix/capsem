"""Host folders shared with a VM, seen from the guest and from the host.

The launcher does not place mounts in the workload yet, so the guest's root
mounts each share by its tag. A writable share takes every ordinary change, a
read-only share takes none, and a mode change reaches only the folder of the
share it was made in.
"""

import shutil

import pytest
from helpers.constants import DEFAULT_CPUS, DEFAULT_RAM_MB
from helpers.service import make_capsem_tmp_dir

from tests.fixtures.oci.registry import grant_image, registry
from tests.ironbank.kingslanding.test_run import service
from tests.ironbank.kingslanding.test_workload_exec import run

__all__ = ["service"]

pytestmark = pytest.mark.integration

GUEST = "/run/host-mounts"


@pytest.fixture
def folders():
    """Three host folders with the same files: two shared writable, one not."""
    root = make_capsem_tmp_dir("capsem-host-mounts-")
    shared = [root / name for name in ("first", "second", "read only")]
    for folder in shared:
        folder.mkdir()
        (folder / "from-host.txt").write_text(f"host {folder.name}\n")
        (folder / "from-host.txt").chmod(0o644)
    try:
        yield shared
    finally:
        shutil.rmtree(root, ignore_errors=True)


def mounted(command):
    """Run `command` in the guest with the three shares mounted at 0, 1 and 2.
    The read-only one is mounted without `ro`: the host has to refuse writes."""
    mounts = "".join(
        f"mkdir -p {GUEST}/{index} && (mountpoint -q {GUEST}/{index} || "
        f"mount -t virtiofs capsem-mount-{index} {GUEST}/{index}) && "
        for index in range(3)
    )
    return f"{mounts}cd {GUEST} && {command}"


def mode(path):
    return path.stat().st_mode & 0o7777


def test_a_guest_changes_a_writable_share_and_nothing_in_a_read_only_one(service, folders, tmp_path):
    first, second, read_only = folders
    client = service.client()
    with registry(tmp_path) as (reference, certificate, _):
        grant_image(service.home_dir, reference)
        created = client.post(
            "/vms/create",
            {
                "name": "host-mounts",
                "ram_mb": DEFAULT_RAM_MB,
                "cpus": DEFAULT_CPUS,
                "persistent": True,
                "container": {"image": reference, "env": {}, "registry": {"ca_pem": certificate.read_text()}},
                "mounts": [
                    {"source": str(first), "target": "/workspace/first"},
                    {"source": str(second), "target": "/workspace/second"},
                    {"source": str(read_only), "target": "/workspace/reference", "read_only": True},
                ],
            },
            timeout=240,
        )
        assert "id" in created, created
        vm = created["id"]
        try:
            output = run(client, vm, mounted("cat 0/from-host.txt 1/from-host.txt 2/from-host.txt"), target="vm")
            assert output == "host first\nhost second\nhost read only\n"

            # Create, edit, chmod, rename and delete files and folders.
            run(
                client,
                vm,
                mounted(
                    "set -e; cd 0; mkdir made made/inner; echo guest > made/inner/new.txt; "
                    "echo more >> from-host.txt; chmod 750 made; chmod 600 made/inner/new.txt; "
                    "mv made/inner/new.txt made/renamed.txt; rmdir made/inner; "
                    "echo gone > doomed; rm doomed; mkdir empty; mv empty moved; rmdir moved"
                ),
                target="vm",
            )
            assert (first / "from-host.txt").read_text() == "host first\nmore\n"
            assert (first / "made" / "renamed.txt").read_text() == "guest\n"
            assert mode(first / "made") == 0o750
            assert mode(first / "made" / "renamed.txt") == 0o600
            assert sorted(path.name for path in first.iterdir()) == ["from-host.txt", "made"]
            assert sorted(path.name for path in (first / "made").iterdir()) == ["renamed.txt"]

            # A host edit reaches the guest.
            (first / "from-host.txt").write_text("edited on the host, and longer\n")
            assert run(client, vm, mounted("cat 0/from-host.txt"), target="vm") == "edited on the host, and longer\n"

            # The change stays in the share it was made in, and a mount never
            # gives a file the set-user-ID bit.
            run(client, vm, mounted("chmod 4700 0/from-host.txt"), target="vm")
            assert mode(first / "from-host.txt") == 0o700
            assert mode(second / "from-host.txt") == 0o644
            assert mode(read_only / "from-host.txt") == 0o644
            run(client, vm, mounted("chmod 755 1/from-host.txt"), target="vm")
            assert mode(second / "from-host.txt") == 0o755
            assert mode(first / "from-host.txt") == 0o700

            writes = " ".join(
                f"({attempt}) 2>/dev/null && echo WROTE:{kind};"
                for kind, attempt in [
                    ("create", "touch 2/planted"),
                    ("append", "echo x >> 2/from-host.txt"),
                    ("truncate", "truncate -s 0 2/from-host.txt"),
                    ("chmod", "chmod 666 2/from-host.txt"),
                    ("times", "touch -c -d 2001-01-01 2/from-host.txt"),
                    ("rename", "mv 2/from-host.txt 2/moved"),
                    ("link", "ln 2/from-host.txt 2/hardlink"),
                    ("symlink", "ln -s /etc/shadow 2/symlink"),
                    ("mkdir", "mkdir 2/directory"),
                    ("mknod", "mknod 2/fifo p"),
                    ("unlink", "rm -f 2/from-host.txt && test ! -e 2/from-host.txt"),
                ]
            )
            before = (read_only / "from-host.txt").stat()
            refused = run(
                client,
                vm,
                mounted(f"{writes} mount -o remount,rw {GUEST}/2 2>/dev/null; {writes} echo DONE"),
                target="vm",
            )
            assert refused == "DONE\n", refused
            after = (read_only / "from-host.txt").stat()
            assert (after.st_mode, after.st_mtime_ns, after.st_size) == (
                before.st_mode,
                before.st_mtime_ns,
                before.st_size,
            )
            assert [path.name for path in read_only.iterdir()] == ["from-host.txt"]
            assert (read_only / "from-host.txt").read_text() == "host read only\n"

            # A moved folder refuses the resume; putting it back allows it.
            assert "error" not in client.post(f"/vms/{vm}/stop", {}, timeout=60)
            aside = first.with_name("aside")
            first.rename(aside)
            refusal = client.post(f"/vms/{vm}/resume", {}, timeout=120)
            assert str(first) in refusal.get("error", ""), refusal
            aside.rename(first)
            assert "error" not in client.post(f"/vms/{vm}/resume", {}, timeout=120)
            assert run(client, vm, mounted("cat 0/made/renamed.txt"), target="vm") == "guest\n"
        finally:
            client.delete(f"/vms/{vm}/delete")
