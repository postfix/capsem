"""`vm.mounts.access`: its default, its values and the corporate override.

The service's settings view is the public reading of the setting. No VM starts.
"""

import pytest
from helpers.service import ServiceInstance

pytestmark = pytest.mark.config

SETTING = "vm.mounts.access"
VALUES = ("allowed", "read_only", "forbidden")


@pytest.fixture
def service():
    svc = ServiceInstance(isolated_corp_config=True)
    svc.start()
    yield svc
    svc.stop()


def _write(path, value):
    path.write_text(f'[settings]\n"{SETTING}" = {{ value = "{value}", modified = "2026-01-01T00:00:00Z" }}\n')


def _setting(service):
    nodes = list(service.client().get("/settings/info")["tree"])
    while nodes:
        node = nodes.pop()
        if node.get("id") == SETTING:
            return node
        nodes.extend(node.get("children", []))
    raise AssertionError(f"{SETTING} is not in the settings tree")


def test_mounts_are_allowed_by_default(service):
    node = _setting(service)
    assert node["effective_value"] == "allowed"
    assert node["corp_locked"] is False
    assert node["metadata"]["choices"] == list(VALUES)


@pytest.mark.parametrize("value", VALUES)
def test_each_value_can_be_set_by_the_user(service, value):
    _write(service.home_dir / "settings.toml", value)
    assert _setting(service)["effective_value"] == value


def test_the_corporate_value_overrides_and_locks_the_users(service):
    _write(service.home_dir / "settings.toml", "allowed")
    _write(service.home_dir / "corp.toml", "forbidden")
    node = _setting(service)
    assert node["effective_value"] == "forbidden"
    assert node["corp_locked"] is True
    refused = service.client().patch("/settings/edit", {SETTING: "allowed"})
    assert "corp-locked" in str(refused), refused
