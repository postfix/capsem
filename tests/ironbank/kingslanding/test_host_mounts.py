"""Host folders shared with a VM, seen from the workload, the guest and the host.

The workload sees each folder at its target and starts in the requested folder,
also after a stop and resume; a fork or a copy does not take the folders along.
From the guest's root, which can mount each share by its tag, a writable share
takes every ordinary change, a read-only share takes none, and a mode change
reaches only the folder of the share it was made in.
"""

import contextlib
import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import time
from pathlib import Path

import pytest
from helpers.constants import DEFAULT_CPUS, DEFAULT_RAM_MB
from helpers.service import make_capsem_tmp_dir, vm_name, vm_session_db_path

from tests.fixtures.oci.registry import grant_image, registry
from tests.ironbank.kingslanding.test_run import cli, environment, service, wait_for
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


#: The pinned image's own configuration, run as a user that is not root.
IMAGE_CONFIG = json.loads((Path(__file__).parents[2] / "fixtures/oci/redis-config.json").read_text())
IMAGE_CONFIG.update(User="1000:1000", Env=[*IMAGE_CONFIG["Env"], "HOME=/home/app"])


def checksum(folder):
    """Every name, mode and content below `folder`."""
    found = []
    for path in sorted(folder.rglob("*")):
        content = hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() and not path.is_symlink() else ""
        found.append((str(path.relative_to(folder)), path.lstat().st_mode, content))
    return found


def settled(client, vm):
    """The workload's state once it is running, or has stopped trying."""
    status = {}

    def done():
        status.update(client.get(f"/vms/{vm}/container"))
        return status.get("state") in ("running", "failed", "exited")

    wait_for(done, f"container of {vm}", timeout=180)
    return status


def running(client, vm):
    status = settled(client, vm)
    assert status["state"] == "running", status


class Vms:
    """VMs from one image, all deleted when the test ends."""

    def __init__(self, service, reference, certificate):
        self.client, self.reference, self.certificate = service.client(), reference, certificate
        self.made = []

    def keep(self, response):
        assert "id" in response, response
        self.made.append(response["id"])
        return response["id"]

    def create(self, name, mounts=(), **request):
        return self.keep(self.request(name, mounts, **request))

    def request(self, name, mounts=(), **request):
        image = {
            "image": self.reference,
            "env": {},
            "registry": {"ca_pem": self.certificate},
        }
        if workdir := request.pop("workdir", None):
            image["workdir"] = workdir
        body = {"name": name, "ram_mb": DEFAULT_RAM_MB, "cpus": DEFAULT_CPUS, "persistent": True,
                "mounts": list(mounts), **request}
        if "from" not in body:
            body["container"] = image
        return self.client.post("/vms/create", body, timeout=240)

    def stop(self, vm):
        assert "error" not in self.client.post(f"/vms/{vm}/stop", {}, timeout=60)

    def resume(self, vm):
        return self.client.post(f"/vms/{vm}/resume", {}, timeout=120)

    def delete(self, vm):
        self.client.delete(f"/vms/{vm}/delete")
        self.made.remove(vm)

    def refused(self, name, mounts, target, **request):
        """A create whose workload must not start, for the reason given."""
        response = self.request(name, mounts, **request)
        assert f"startup mount {target}: " in response.get("error", ""), response
        for row in self.client.get("/vms/list")["sandboxes"]:
            if row.get("name") == name:
                self.client.delete(f"/vms/{row['id']}/delete")


@contextlib.contextmanager
def vms(service, tmp_path):
    with registry(tmp_path, image_config=IMAGE_CONFIG) as (reference, certificate, _):
        grant_image(service.home_dir, reference)
        made = Vms(service, reference, certificate.read_text())
        try:
            yield made
        finally:
            for vm in list(made.made):
                with contextlib.suppress(Exception):
                    made.delete(vm)


def mount(source, target, read_only=False):
    return {"source": str(source), "target": target, "read_only": read_only}


def within(seconds, read, expected):
    deadline = time.monotonic() + seconds
    while (seen := read()) != expected and time.monotonic() < deadline:
        time.sleep(0.2)
    assert seen == expected


def test_the_workload_sees_each_mount_and_starts_in_the_workdir(service, folders, tmp_path):
    first, second, read_only = folders
    with vms(service, tmp_path) as made:
        client = made.client
        vm = made.create(
            "workload-mounts",
            [
                mount(first, "/workspace/first"),
                mount(second, "/home/second"),
                mount(read_only, "/opt/reference", read_only=True),
            ],
            workdir="/workspace/first",
        )
        running(client, vm)
        started = run(client, vm, "pwd; id -u; stat -c %u . from-host.txt")
        assert started == "/workspace/first\n1000\n1000\n1000\n", started
        seen = run(client, vm, "cat /home/first/from-host.txt /workspace/second/from-host.txt "
                               "/home/second/from-host.txt /opt/reference/from-host.txt")
        assert seen == "host first\nhost second\nhost second\nhost read only\n"

        run(client, vm, "set -e; mkdir made; echo workload > made/new; mv made/new made/kept; "
                        "printf '#!/bin/sh\\necho ran\\n' > tool; chmod 4755 tool; test \"$(./tool)\" = ran; "
                        "echo more >> /home/second/from-host.txt; rm -r /home/first/made; mkdir made; "
                        "echo again > made/kept")
        assert (first / "made/kept").read_text() == "again\n"
        assert (first / "made/kept").stat().st_uid == os.getuid()
        assert mode(first / "tool") == 0o755, "no set-user-ID bit reaches the host"
        assert (second / "from-host.txt").read_text() == "host second\nmore\n"

        # Same size, then another file renamed over the old one.
        (first / "from-host.txt").write_text("HOST FIRST\n")
        within(5, lambda: run(client, vm, "cat from-host.txt"), "HOST FIRST\n")
        (first / "next").write_text("renamed over it\n")
        (first / "next").rename(first / "from-host.txt")
        within(5, lambda: run(client, vm, "cat from-host.txt"), "renamed over it\n")

        refused = run(client, vm, "(echo x > /opt/reference/planted) 2>/dev/null || echo REFUSED")
        assert refused == "REFUSED\n"
        assert [path.name for path in read_only.iterdir()] == ["from-host.txt"]

        for path in ("/workspace/first/from-host.txt", "/workspace/first/new"):
            refusal = client.post(f"/vms/{vm}/files/content?path={path}", {})
            assert str(first) in refusal.get("error", ""), refusal
        assert not (first / "new").exists()
        listing = client.get(f"/vms/{vm}/files/list?depth=3")["entries"]
        point = next(entry for entry in listing if entry["name"] == "first")
        assert point["mount"] is True and "children" not in point, point

        kept = [checksum(folder) for folder in folders]
        made.stop(vm)
        assert "error" not in made.resume(vm)
        running(client, vm)
        after = run(client, vm, "pwd; id -u; stat -c %u made/kept; cat made/kept /home/second/from-host.txt")
        assert after == "/workspace/first\n1000\n1000\nagain\nhost second\nmore\n", after
        made.delete(vm)
        assert [checksum(folder) for folder in folders] == kept


def test_a_fork_and_a_copy_start_without_the_sources_mounts(service, folders, tmp_path):
    first, second, _ = folders
    kept = [checksum(folder) for folder in folders]
    with vms(service, tmp_path) as made:
        client = made.client
        source = made.create("mount-source", [mount(first, "/workspace/first")], workdir="/home/first")
        running(client, source)
        assert run(client, source, "pwd") == "/home/first\n"
        # A second VM on the same folder.
        other = made.create("mount-neighbor", [mount(first, "/workspace/first")])
        running(client, other)
        assert run(client, other, "cat /workspace/first/from-host.txt") == "host first\n"
        made.delete(other)
        assert run(client, source, "cat from-host.txt") == "host first\n"
        made.stop(source)

        fork = made.keep(client.post(f"/vms/{source}/fork", {"name": "mount-fork"}, timeout=240))
        assert "error" not in made.resume(fork)
        running(client, fork)
        # The image's own start directory, and only the empty mount point.
        assert run(client, fork, "pwd; ls -A /workspace/first") == "/data\n"

        copy = made.create("mount-copy", [mount(second, "/workspace/second")], **{"from": "mount-source"})
        running(client, copy)
        seen = run(client, copy, "pwd; ls -A /workspace/first; cat /home/second/from-host.txt")
        assert seen == "/data\nhost second\n", seen
        for vm in (fork, copy, source):
            made.delete(vm)
    assert [checksum(folder) for folder in folders] == kept


def test_a_mount_or_start_directory_that_cannot_be_used_stops_the_workload(service, folders, tmp_path):
    first, second, _ = folders
    with vms(service, tmp_path) as made:
        client = made.client
        for number, (target, workdir, named) in enumerate(
            [
                ("/workspace/first", "/workspace/first/missing", "/workspace/first/missing"),
                ("/home/app", None, "/home/app"),
                ("/data", None, "/data"),
                ("/var/run/x", None, "/var/run/x"),
            ]
        ):
            kept = checksum(first)
            request = {"workdir": workdir} if workdir else {}
            made.refused(f"refused-{number}", [mount(first, target)], named, **request)
            assert checksum(first) == kept

        # The agent leaves a link where the parent of the target was.
        vm = made.create("linked-parent", [mount(second, "/workspace/nested/project")])
        running(client, vm)
        run(client, vm, "cd /workspace && mv nested aside && ln -s aside nested")
        kept = checksum(second)
        made.stop(vm)
        refusal = made.resume(vm)
        assert "startup mount /workspace/nested/project: " in refusal.get("error", ""), refusal

        # The folder itself becomes a link to another one: no start at all.
        made.stop(vm)
        aside = second.with_name("moved aside")
        second.rename(aside)
        second.symlink_to(first)
        refusal = made.resume(vm)
        assert str(second) in refusal.get("error", ""), refusal
        second.unlink()
        aside.rename(second)
        assert checksum(second) == kept


def file_rows(service, client, vm):
    """The ledger's file rows as `(path, action, credential)`."""
    database = vm_session_db_path(service.tmp_dir, client, vm)
    with contextlib.closing(sqlite3.connect(f"file:{database}?mode=ro", uri=True)) as ledger:
        return ledger.execute("SELECT path, action, credential_ref FROM fs_events ORDER BY id").fetchall()


def recorded(service, client, vm, paths):
    """The rows of `paths`, once each of them has one."""
    wanted = {}

    def done():
        wanted.clear()
        for path, action, credential in file_rows(service, client, vm):
            if path in paths:
                wanted.setdefault(path, []).append((action, credential))
        return set(wanted) == set(paths)

    wait_for(done, f"ledger rows of {sorted(paths)}", timeout=60)
    return wanted


def test_the_ledger_records_a_change_in_a_mount_once_with_its_path(service, folders, tmp_path):
    first, second, _ = folders
    changed = {"first/once.txt", "first/.env", "/srv/second/once.txt", "/srv/second/from-the-host.txt"}
    with vms(service, tmp_path) as made:
        client = made.client
        vm = made.create(
            "ledger-mounts",
            [mount(first, "/workspace/first"), mount(second, "/srv/second")],
            workdir="/workspace/first",
        )
        running(client, vm)
        run(
            client,
            vm,
            "echo x > once.txt && echo OPENAI_API_KEY=sk-mounted > .env && echo y > /srv/second/once.txt",
        )
        (second / "from-the-host.txt").write_text("host\n")

        rows = recorded(service, client, vm, changed)
        made.stop(vm)
        assert "error" not in made.resume(vm)
        running(client, vm)
        made.stop(vm)

        everything = file_rows(service, client, vm)
        for path in changed:
            seen = [(action, credential) for name, action, credential in everything if name == path]
            assert len(seen) == 1 and seen == rows[path], (path, seen)
            assert seen[0][0] in ("created", "modified") and seen[0][1] is None, (path, seen)
        # One spelling for each file, and nothing for what was there before.
        names = [name for name, _, _ in everything]
        assert sorted(name for name in names if name.endswith("once.txt")) == ["/srv/second/once.txt", "first/once.txt"]
        assert not [name for name in names if name.endswith("from-host.txt")], everything
        assert not [name for name, action, _ in everything if action == "overflow"], everything


def test_a_large_mount_delays_neither_the_workload_nor_its_record(service, folders, tmp_path):
    first = folders[0]
    for number in range(100):
        folder = first / f"d{number:02}"
        folder.mkdir()
        for name in range(1000):
            (folder / f"f{name}").touch()
    with vms(service, tmp_path) as made:
        client = made.client
        vm = made.create("large-mount", [mount(first, "/workspace/first")])
        running(client, vm)
        run(client, vm, "echo now > /workspace/first/d50/f500")

        assert recorded(service, client, vm, {"first/d50/f500"})["first/d50/f500"] == [("modified", None)]
        made.stop(vm)
        rows = file_rows(service, client, vm)
        assert not [row for row in rows if row[1] in ("deleted", "overflow")], rows[:20]


def test_the_cli_mounts_exactly_the_named_folders_and_keeps_them_over_a_stop(service, tmp_path):
    """Names that a shell or an option parser could split or trim reach the VM
    whole: the sibling without the trailing space is never the one mounted."""
    root = make_capsem_tmp_dir("capsem-host-mounts-")
    named = {"project ": "space", "a,b": "comma", "a:b": "colon", "caf\u00e9": "letters"}
    for name in [*named, "project"]:
        (root / name).mkdir()
        (root / name / "name.txt").write_text(f"[{name}]")
    sibling = checksum(root / "project")

    def capsem(*arguments):
        ran = subprocess.run(cli(service, *arguments), env=environment(service), capture_output=True,
                             timeout=240, check=False)
        assert ran.returncode == 0, (arguments, ran.stdout, ran.stderr)
        return ran.stdout.decode()

    options = ["--workdir", "/workspace/space"]
    for name, target in named.items():
        options += ["--mount", f"{root / name}:/workspace/{target}" + (":ro" if target == "letters" else "")]
    try:
        with registry(tmp_path, image_config=IMAGE_CONFIG) as (reference, certificate, _):
            grant_image(service.home_dir, reference)
            name = vm_name("cli-mounts")
            vm = capsem("create", "-n", name, "--ram", str(DEFAULT_RAM_MB // 1024), "--cpu", str(DEFAULT_CPUS),
                        *options, "--registry-ca", str(certificate), "--image", reference).split()[0]
            client = service.client()
            try:
                running(client, vm)
                assert capsem("exec", name, "pwd") == "/workspace/space\n"
                seen = capsem("exec", name, "cd /workspace && cat space/name.txt comma/name.txt "
                                            "colon/name.txt letters/name.txt")
                assert seen == "".join(f"[{name}]" for name in named), seen
                capsem("exec", name, "echo from-the-vm > made.txt")
                assert (root / "project " / "made.txt").read_text() == "from-the-vm\n"
                information = capsem("info", name)
                assert f"{root / 'a:b'} -> /workspace/colon (read-write)" in information, information
                assert f"{root / list(named)[-1]} -> /workspace/letters (read-only)" in information, information

                assert "error" not in client.post(f"/vms/{vm}/stop", {}, timeout=60)
                (root / "project " / "made.txt").write_text("edited while stopped\n")
                capsem("resume", name)
                running(client, vm)
                assert capsem("exec", name, "pwd; cat made.txt") == "/workspace/space\nedited while stopped\n"
                capsem("exec", name, "echo again > made.txt")
                assert (root / "project " / "made.txt").read_text() == "again\n"
            finally:
                client.delete(f"/vms/{vm}/delete")
        assert checksum(root / "project") == sibling
        assert (root / "project " / "made.txt").read_text() == "again\n"
    finally:
        shutil.rmtree(root, ignore_errors=True)
