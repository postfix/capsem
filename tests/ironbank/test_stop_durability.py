"""A stop keeps what the guest had written, even after the session shell ended.

The guest agent used to reconnect for ever once its terminal shell had exited.
The one `Shutdown` the host sent was lost in that churn, the VM was stopped
without a sync, and files still in the guest's page cache were gone.
"""

import time

import pytest
from helpers.constants import DEFAULT_CPUS, DEFAULT_RAM_MB, EXEC_READY_TIMEOUT
from helpers.service import (
    ServiceInstance,
    exec_output_text,
    vm_session_dir,
    wait_exec_ready,
)

pytestmark = pytest.mark.integration

# Bracketed so the exec's own command line does not match.
SESSION_SHELL = "[b]ash --rcfile /etc/capsem-bashrc"


@pytest.fixture
def service():
    instance = ServiceInstance()
    instance.start()
    try:
        yield instance
    finally:
        instance.stop()


def guest(client, vm, command):
    return client.post(
        f"/vms/{vm}/exec", {"target": "vm", "command": command, "timeout_secs": 30}, timeout=40
    )


def test_stop_after_the_session_shell_exited_keeps_unsynced_files(service):
    client = service.client()
    created = client.post(
        "/vms/create",
        {"name": "stop-durability", "ram_mb": DEFAULT_RAM_MB, "cpus": DEFAULT_CPUS, "persistent": True},
    )
    assert "error" not in created, created
    vm = created["id"]
    assert wait_exec_ready(client, vm, timeout=EXEC_READY_TIMEOUT)
    log = vm_session_dir(service.tmp_dir, client, vm) / "process.log"

    ended = guest(client, vm, f"kill -HUP $(pgrep -f '{SESSION_SHELL}')")
    assert "error" not in ended and ended["exit_code"] == 0, ended
    before = log.read_text(errors="replace").count("control port: connection accepted")
    time.sleep(3)
    reconnects = log.read_text(errors="replace").count("control port: connection accepted") - before

    # Both freeze the guest's disk and refuse if it reconnected meanwhile.
    forked = client.post(f"/vms/{vm}/fork", {"name": "stop-durability-copy"}, timeout=120)
    assert "error" not in forked, forked
    suspended = client.post(f"/vms/{vm}/suspend", {}, timeout=120)
    assert suspended is None or "error" not in suspended, suspended
    assert "coordinated suspend failed" not in log.read_text(errors="replace")
    woken = client.post(f"/vms/{vm}/resume", {}, timeout=120)
    assert "error" not in woken, woken
    assert wait_exec_ready(client, vm, timeout=EXEC_READY_TIMEOUT)

    # Written last and never synced: only the guest's own shutdown can keep it.
    wrote = guest(client, vm, "echo unsynced > /var/lib/probe")
    assert "error" not in wrote and wrote["exit_code"] == 0, wrote
    stopped = client.post(f"/vms/{vm}/stop", {}, timeout=60)
    assert "error" not in stopped, stopped
    unsynced = "guest did not report shutdown complete" in log.read_text(errors="replace")
    resumed = client.post(f"/vms/{vm}/resume", {}, timeout=120)
    assert "error" not in resumed, resumed
    assert wait_exec_ready(client, vm, timeout=EXEC_READY_TIMEOUT)
    probe = guest(client, vm, "cat /var/lib/probe")

    print(f"OBSERVED reconnects_in_3s={reconnects} unsynced_warning={unsynced} stop={stopped} probe={probe}")
    assert reconnects == 0, "the guest reconnects for ever after its shell exits"
    assert not unsynced, "the guest never reported its sync"
    assert exec_output_text(probe) == "unsynced\n", probe
    assert not stopped.get("warnings"), stopped
