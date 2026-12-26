"""Generated from Capsem OpenAPI. Do not edit."""

from __future__ import annotations

from pydantic import ConfigDict, StrictBool, StrictStr

from .model_base import Model


class HostMount(Model):
    nonnullable_optional = frozenset(['read_only'])
    model_config = ConfigDict(strict=True, populate_by_name=True, extra="forbid")
    read_only: StrictBool | None = None
    source: StrictStr
    target: StrictStr
