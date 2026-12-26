"""Host folders inside the workload: where the launcher puts them and what it
refuses, exercised without mounting anything on the host."""

import contextlib
import json
import stat
import subprocess
from pathlib import Path

import pytest

from tests.fixtures.oci.test_launch_config import SECURITY, image, launcher, unpacked

__all__ = ["launcher"]

TARGETS = json.loads(Path(__file__).with_name("mount_targets.json").read_text())
ANTIGRAVITY = {"config": {"Labels": {"org.capsem.workspace.policy": "antigravity-scratch-v1"},
                          "Volumes": {"/home/capsem": {}}}}
SCRATCH = "/home/capsem/.gemini/antigravity/scratch"


class Guest:
    """The launcher with every guest folder it reads below `tmp_path`."""

    def __init__(self, launcher, tmp_path, monkeypatch):
        self.launcher = launcher
        self.module = launcher._mounts
        self.MountError = self.module["MountError"]
        self.globals = self.module["bind"].__globals__
        self.merged, self.view = tmp_path / "merged", tmp_path / "view"
        self.volumes, self.shares, self.views = tmp_path / "volumes", tmp_path / "shares", tmp_path / "views"
        for folder in (self.merged, self.view, self.volumes):
            folder.mkdir()
        monkeypatch.setattr(launcher, "MERGED", self.merged)
        monkeypatch.setattr(launcher, "WORKSPACE_VIEW", self.view)
        monkeypatch.setattr(launcher, "VOLUMES", self.volumes)
        for name, value in (("WORKSPACE_VIEW", self.view), ("SHARES", self.shares), ("VIEWS", self.views)):
            monkeypatch.setitem(self.globals, name, value)

    def mounts(self, *targets, read_only=()):
        return self.module["checked"]({"mounts": [
            {"index": index, "target": target, "read_only": target in read_only}
            for index, target in enumerate(targets)
        ]})

    def config(self, metadata=None, workspace="/workspace", env=None):
        options = {**SECURITY, "args": [], "env": env or {}}
        if workspace is not None:
            options["workspace"] = workspace
        return self.launcher.configure(unpacked(), metadata or image(), options)

    def bound(self, *targets, metadata=None, read_only=(), **kwargs):
        config = self.config(metadata, **kwargs)
        before = len(config["mounts"])
        self.module["bind"](config, self.mounts(*targets, read_only=read_only), metadata or image())
        # The workspace, /home and Antigravity binds stay as they were.
        assert config["mounts"][:before] == self.config(metadata, **kwargs)["mounts"]
        return [(m["destination"], m["source"], m["options"]) for m in config["mounts"][before:]]

    def refused(self, target, **kwargs):
        with pytest.raises(self.MountError) as error:
            self.bound(target, **kwargs)
        assert error.value.target == target
        return error.value.reason

    def start(self, workdir, *targets, **kwargs):
        config = self.config(**kwargs)
        self.module["bind"](config, self.mounts(*targets), image())
        self.module["start_directory"](config, {"workdir": workdir})
        return config["process"]["cwd"]


@pytest.fixture
def guest(launcher, tmp_path, monkeypatch):
    return Guest(launcher, tmp_path, monkeypatch)


@pytest.mark.parametrize("targets", TARGETS["accepted"])
def test_the_launcher_accepts_every_target_the_service_accepts(guest, targets):
    assert [mount.target for mount in guest.mounts(*targets)] == targets


@pytest.mark.parametrize("targets", TARGETS["refused"])
def test_the_launcher_refuses_every_target_the_service_refuses(guest, targets):
    with pytest.raises(guest.MountError) as error:
        guest.mounts(*targets)
    assert error.value.target in [*targets, "0"]


ENTRY = {"index": 0, "target": "/opt/a", "read_only": False}


@pytest.mark.parametrize("entries,named", [
    ([{**ENTRY, "source": "/h"}], "/opt/a"),
    ([{"index": 0, "target": "/opt/a"}], "/opt/a"),
    ([{**ENTRY, "index": 4}], "/opt/a"),
    ([{**ENTRY, "index": -1}], "/opt/a"),
    ([{**ENTRY, "index": True}], "/opt/a"),
    ([{**ENTRY, "index": "0"}], "/opt/a"),
    ([{**ENTRY, "read_only": 1}], "/opt/a"),
    ([ENTRY, {**ENTRY, "target": "/opt/b"}], "/opt/b"),
    ([ENTRY, {**ENTRY, "index": 1}], "/opt/a"),
    (["/opt/a"], "0"),
    ([{**ENTRY, "target": 7}], "0"),
    ([{**ENTRY, "index": n, "target": f"/opt/{n}"} for n in range(5)], "mounts"),
    ({"0": ENTRY}, "mounts"),
])
def test_an_entry_the_service_would_not_write_is_refused(guest, entries, named):
    with pytest.raises(guest.MountError) as error:
        guest.module["checked"]({"mounts": entries})
    assert error.value.target == named


def test_options_without_mounts_add_nothing_to_the_workload(guest):
    assert guest.module["checked"]({}) == []
    plain, config = guest.config(), guest.config()
    guest.module["bind"](config, [], image())
    guest.module["start_directory"](config, {})
    assert config == plain


def test_each_mount_is_bound_last_in_every_view_of_the_workspace(guest):
    bound = guest.bound("/workspace/my-app", "/home/tools/bin", "/opt/reference", read_only=("/opt/reference",))
    writable, read_only = (["bind", mode, "nosuid", "nodev"] for mode in ("rw", "ro"))
    project, tools, reference = (str(guest.views / str(index)) for index in range(3))
    assert bound == [
        ("/workspace/my-app", project, writable),
        ("/home/my-app", project, writable),
        ("/workspace/tools/bin", tools, writable),
        ("/home/tools/bin", tools, writable),
        ("/opt/reference", reference, read_only),
    ]


def test_an_antigravity_image_shows_a_workspace_mount_in_its_scratch_folder_too(guest):
    bound = guest.bound("/workspace/my-app", metadata=ANTIGRAVITY)
    assert [destination for destination, _, _ in bound] == [
        "/workspace/my-app", "/home/my-app", f"{SCRATCH}/my-app",
    ]


@pytest.mark.parametrize("target", [
    "/workspace/capsem/.gemini", f"{SCRATCH}/project", "/workspace/capsem/.Gemini/antigravity/scratch/x",
])
def test_a_mount_may_not_overlap_the_antigravity_folder(guest, target):
    assert "Antigravity" in guest.refused(target, metadata=ANTIGRAVITY)


@pytest.mark.parametrize("volume,target", [
    ("/data", "/data"),
    ("/opt/app/state", "/opt/app"),
    ("/home/capsem/.cache", "/home/capsem/.cache"),
    ("/home/capsem/.cache", "/workspace/capsem/.Cache"),
    ("/home/capsem/cache/deep", "/workspace/capsem/cache"),
])
def test_a_mount_may_not_hide_an_image_volume(guest, volume, target):
    assert "volume" in guest.refused(target, metadata={"config": {"Volumes": {volume: {}}}})


def test_a_mount_inside_an_image_volume_is_allowed(guest):
    assert guest.bound("/data/imports")[0][0] == "/data/imports"


@pytest.mark.parametrize("target", ["/srv/user", "/srv"])
def test_a_mount_may_not_hide_the_home_named_by_the_environment(guest, target):
    assert "home" in guest.refused(target, env={"HOME": "/srv/user"})
    assert guest.bound("/srv/user/project", env={"HOME": "/srv/user"})


def passwd(guest, text):
    (guest.merged / "etc").mkdir()
    (guest.merged / "etc/passwd").write_text(text)


@pytest.mark.parametrize("target", ["/opt/app", "/opt"])
def test_without_home_the_password_entry_of_the_workload_user_names_it(guest, target):
    passwd(guest, "daemon:x:1:1::/srv/daemon:/bin/sh\nbroken\nroot:x:0:0:root:/opt/app:/bin/sh\n")
    assert "home" in guest.refused(target)
    assert guest.bound("/srv/daemon")


@pytest.mark.parametrize("link", ["etc", "etc/passwd"])
def test_a_linked_password_file_is_not_followed(guest, tmp_path, link):
    outside = tmp_path / "outside"
    (outside / "etc").mkdir(parents=True)
    (outside / "etc/passwd").write_text("root:x:0:0:root:/opt/app:/bin/sh\n")
    if link == "etc":
        (guest.merged / "etc").symlink_to(outside / "etc")
    else:
        (guest.merged / "etc").mkdir()
        (guest.merged / "etc/passwd").symlink_to(outside / "etc/passwd")
    assert guest.bound("/opt/app")


@pytest.mark.parametrize("folder,target", [
    ("merged", "/opt/link"),
    ("merged", "/opt/link/below"),
    ("view", "/workspace/link"),
    ("view", "/home/link/below"),
    ("data", "/data/link"),
])
def test_a_link_on_the_way_to_a_target_is_refused(guest, tmp_path, folder, target):
    roots = {"merged": guest.merged / "opt", "view": guest.view, "data": guest.launcher.volume_dir("/data")}
    roots[folder].mkdir(parents=True, exist_ok=True)
    (roots[folder] / "link").symlink_to(tmp_path)
    assert "link" in guest.refused(target)


def test_a_file_on_the_way_to_a_target_is_refused(guest):
    (guest.view / "notes").write_text("x")
    assert "directory" in guest.refused("/workspace/notes")


def test_a_link_hidden_by_a_temporary_folder_does_not_matter(guest, tmp_path):
    (guest.merged / "tmp").mkdir()
    (guest.merged / "tmp" / "project").symlink_to(tmp_path)
    assert guest.bound("/tmp/project")


@pytest.mark.parametrize("workdir,folder", [
    ("/opt/app/src", "merged/opt/app/src"),
    ("/workspace/kept", "view/kept"),
    ("/home/kept", "view/kept"),
    ("/workspace/my-app/src", "views/0/src"),
    ("/home/my-app/src", "views/0/src"),
    ("/workspace/my-app", "views/0"),
    ("/data/sub", "data/sub"),
])
def test_the_start_directory_is_looked_up_where_the_workload_will_see_it(guest, tmp_path, workdir, folder):
    if folder.startswith("data/"):
        (guest.launcher.volume_dir("/data") / folder.removeprefix("data/")).mkdir(parents=True)
    else:
        (tmp_path / folder).mkdir(parents=True)
    assert guest.start(workdir, "/workspace/my-app") == workdir


def test_a_temporary_folder_is_a_start_directory_and_nothing_below_it_is(guest):
    assert guest.start("/tmp") == "/tmp"
    with pytest.raises(guest.MountError) as error:
        guest.start("/tmp/x")
    assert error.value.target == "/tmp/x" and "temporary" in error.value.reason
    (guest.views / "0").mkdir(parents=True)
    assert guest.start("/tmp/app", "/tmp/app") == "/tmp/app"


@pytest.mark.parametrize("workdir", [
    "/opt/missing", "/workspace/missing", "relative", "/opt/../opt", "/opt/a\nb", 7,
])
def test_a_start_directory_that_is_not_there_is_refused_and_not_created(guest, workdir):
    with pytest.raises(guest.MountError) as error:
        guest.start(workdir)
    assert error.value.target == str(workdir)
    assert not (guest.merged / "opt").exists() and not (guest.view / "missing").exists()


@pytest.mark.parametrize("folder,workdir", [("view", "/workspace/link"), ("merged", "/link/sub")])
def test_a_linked_start_directory_is_refused_with_a_request_for_the_real_path(guest, tmp_path, folder, workdir):
    (tmp_path / "real/sub").mkdir(parents=True)
    ({"view": guest.view, "merged": guest.merged}[folder] / "link").symlink_to(tmp_path / "real")
    with pytest.raises(guest.MountError) as error:
        guest.start(workdir)
    assert "real path" in error.value.reason


def test_both_mount_folders_are_outside_the_folder_the_launcher_deletes(launcher):
    names = launcher._mounts["bind"].__globals__
    assert names["SHARES"] == Path("/run/capsem-mounts")
    assert names["VIEWS"] == Path("/var/tmp/capsem-mounts")
    assert names["WORKSPACE_VIEW"] == launcher.WORKSPACE_VIEW
    for folder in (names["SHARES"], names["VIEWS"]):
        assert not folder.is_relative_to(launcher.RUNTIME)


class Kernel:
    """Records the mounts instead of making them."""

    def __init__(self, guest, monkeypatch, fail=None):
        self.events, self.fail = [], fail
        monkeypatch.setitem(guest.globals, "command", self.command)

    def command(self, *argv, check=True):
        self.events.append(argv)
        if argv[0] == "mount":
            if argv[-2] == self.fail:
                raise subprocess.CalledProcessError(32, argv, stderr="no such tag\n")
            (Path(argv[-1]) / "host-file").write_text("host")
        elif self.fail and check:
            raise subprocess.CalledProcessError(32, argv)

    def idmap(self, id_map, target, user=None, source=None):
        self.events.append(("idmap", source, str(target), user))


def test_shares_are_mounted_mapped_and_unmounted_without_deleting_anything(guest, monkeypatch):
    kernel = Kernel(guest, monkeypatch)
    mounts = guest.mounts("/workspace/a", "/opt/b", read_only=("/opt/b",))
    with guest.module["attached"](mounts, SECURITY["id_map"], {"uid": 7, "gid": 7}, kernel.idmap):
        kernel.events.append("run")
    s0, s1, v0, v1 = (str(root / index) for root in (guest.shares, guest.views) for index in "01")
    user = {"uid": 7, "gid": 7}
    assert kernel.events == [
        ("mount", "-t", "virtiofs", "-o", "nosuid,nodev", "capsem-mount-0", s0),
        ("idmap", s0, v0, user),
        ("mount", "-t", "virtiofs", "-o", "nosuid,nodev,ro", "capsem-mount-1", s1),
        ("idmap", s1, v1, user),
        "run",
        ("umount", v1), ("umount", s1), ("umount", v0), ("umount", s0),
    ]
    assert stat.S_IMODE(guest.shares.stat().st_mode) == stat.S_IMODE(guest.views.stat().st_mode) == 0o711
    assert stat.S_IMODE(Path(v0).stat().st_mode) == stat.S_IMODE(Path(s1).stat().st_mode) == 0o700
    assert (Path(s0) / "host-file").read_text() == "host"


def test_a_share_that_cannot_be_mounted_names_its_target_and_releases_the_others(guest, monkeypatch):
    kernel = Kernel(guest, monkeypatch, fail="capsem-mount-1")
    mounts = guest.mounts("/workspace/a", "/opt/b")
    with pytest.raises(guest.MountError) as error, guest.module["attached"](
        mounts, SECURITY["id_map"], None, kernel.idmap
    ):
        pytest.fail("the workload must not be prepared")
    assert (error.value.target, error.value.reason) == ("/opt/b", "no such tag")
    assert [event for event in kernel.events if event[0] == "umount"] == [
        ("umount", str(guest.views / "0")), ("umount", str(guest.shares / "0")),
    ]


def test_a_mount_folder_that_is_a_link_is_refused(guest, monkeypatch, tmp_path):
    kernel = Kernel(guest, monkeypatch)
    guest.shares.mkdir()
    (guest.shares / "0").symlink_to(tmp_path)
    with pytest.raises(guest.MountError), guest.module["attached"](
        guest.mounts("/opt/a"), SECURITY["id_map"], None, kernel.idmap
    ):
        pytest.fail("the workload must not be prepared")
    assert kernel.events == []


def test_the_workspace_map_can_be_applied_to_another_folder(launcher):
    import inspect

    assert inspect.signature(launcher.idmap_workspace).parameters["source"].default == launcher.VM_WORKSPACE


@pytest.mark.parametrize("failure", [None, "mount", "workdir"])
def test_a_launch_runs_with_its_mounts_or_not_at_all(guest, tmp_path, monkeypatch, failure):
    launcher = guest.launcher
    runtime, stage, share = tmp_path / "runtime", tmp_path / "stage", tmp_path / "image"
    stage.mkdir()
    share.mkdir()
    monkeypatch.setattr(launcher, "RUNTIME", runtime)
    monkeypatch.setattr(launcher, "IMAGE_SHARE", share)
    options = {
        **SECURITY, "manifest": "sha256:" + "a" * 64, "args": [], "env": {}, "rootfs": {},
        "mounts": [{"index": 0, "target": "/opt/project", "read_only": False}],
        "workdir": "/opt/missing" if failure == "workdir" else "/opt/project",
    }
    (share / "options.json").write_text(json.dumps(options))
    kernel = Kernel(guest, monkeypatch, fail="capsem-mount-0" if failure == "mount" else None)
    ran = []

    @contextlib.contextmanager
    def lower(_options, _id_map):
        bundle = runtime / "bundle"
        (bundle / "rootfs").mkdir(parents=True)
        yield bundle, {"config": {}}, unpacked()

    class Workload:
        def __init__(self, _argv):
            config = json.loads((runtime / "bundle/config.json").read_text())
            ran.append((config["process"]["cwd"], config["mounts"][-1]["destination"]))
            launcher.workload_started(stage)

        def wait(self, timeout=None):
            return 0

        def poll(self):
            return 0

    monkeypatch.setattr(launcher, "published_root", lower)
    monkeypatch.setattr(launcher, "mount_layer", lambda _lower: None)
    monkeypatch.setattr(launcher, "idmap_workspace", kernel.idmap)
    monkeypatch.setattr(launcher, "subprocess", type("Subprocess", (), {"Popen": Workload}))
    published = []
    replace = launcher.os.replace

    def observe(source, target, **kwargs):
        if target == launcher.FAILED:
            directory = Path(launcher.os.readlink(f"/proc/self/fd/{kwargs['dst_dir_fd']}"))
            temporary = directory / source
            assert source == f"{launcher.FAILED}.new" and not (directory / target).exists()
            published.append((temporary.read_text(), stat.S_IMODE(temporary.stat().st_mode)))
        return replace(source, target, **kwargs)

    monkeypatch.setattr(launcher.os, "replace", observe)
    if failure is None:
        assert launcher.run(stage) == 0
        assert ran == [("/opt/project", "/opt/project")]
        assert not (stage / "failed").exists()
        assert published == []
    else:
        with pytest.raises(guest.MountError):
            launcher.run(stage)
        target = {"mount": "/opt/project: no such tag", "workdir": "/opt/missing: "}[failure]
        marker = stage / "failed"
        assert marker.read_text().startswith(f"startup mount {target}")
        assert published == [(marker.read_text(), 0o644)]
        assert ran == [] and not (stage / "ready").exists()
    assert not runtime.exists()
    if failure != "mount":
        assert kernel.events[-2:] == [("umount", str(guest.views / "0")), ("umount", str(guest.shares / "0"))]
        assert (guest.shares / "0/host-file").read_text() == "host"
