#!/usr/bin/env python3
"""Canonical tenant access fixture for the integration drills.

A tenant row alone is not a credential any more:

* the tenant MANAGEMENT API (``/tenant/{id}/api/v1/...``) authenticates with a
  minted tenant access token (``ht_...``, ``POST /api/v1/tenants/{id}/access-tokens``);
* the DATA plane authenticates with an api-key minted through the hierarchy
  ``tenant token -> user-group -> user -> api-key`` (``hk_...``).

This module owns that sequence once so a drill does not hand-roll it.  Callers
keep ownership of the node, its ports, the tenant/provider/model rows and any
``/reload`` — this module only makes HTTP calls and raises on a non-2xx answer.

Import it from a drill run as ``python3 integration/test_x.py`` (the script
directory is on ``sys.path``)::

    from _tenant_fixture import seed_tenant_access

    access = seed_tenant_access(admin, call, data_url=DATA, tenant_id="t1",
                                domain="tenant.local")
    CLIENT_KEY = access["client_key"]
"""

from __future__ import annotations

import json


def _status_body(result):
    """Accept a 2- or 3-tuple HTTP helper result and return ``(status, body)``.

    The drills return either ``(status, body)`` or ``(status, headers, body)``;
    the fixture must not force every caller to normalise its own helper.
    """
    if len(result) == 3:
        status, middle, last = result
        # Most helpers return (status, headers, body); a few return
        # (status, body, elapsed_seconds). Pick whichever side is the body.
        body = middle if isinstance(middle, (str, bytes)) else last
    else:
        status, body = result
    return status, body


def _checked(label, result):
    status, body = _status_body(result)
    if status not in (200, 201):
        raise RuntimeError(f"tenant fixture: {label} -> HTTP {status}: {str(body)[:500]}")
    return json.loads(body)


def seed_tenant_access(admin, call, *, data_url, tenant_id, domain, tenant_token=None,
                       label="integration"):
    """Mint/reuse a tenant token and create group -> user -> api-key through it.

    ``admin(method, path, body)`` addresses the admin API (``path`` is relative
    to ``/api/v1``).  ``call(method, url, token=, body=, host=)`` addresses a
    node directly.  Both may return ``(status, body)`` or
    ``(status, headers, body)``.

    ``tenant_token`` may be supplied when the caller already minted one;
    otherwise this mints one via the admin API.  The tenant row itself (with
    ``enabled: true``) and any provider/model links remain the caller's job.

    Returns a dict with ``tenant_token``, ``client_key``, ``user_group_id``
    and ``user_id``.  Raises ``RuntimeError`` naming the status and body on any
    non-200/201 answer.
    """
    if tenant_token is None:
        created = _checked(
            "minting tenant access token",
            admin("POST", f"/tenants/{tenant_id}/access-tokens", {"name": label}),
        )
        tenant_token = created["token"]

    base = f"http://127.0.0.1:{data_url}/tenant/{tenant_id}/api/v1"

    group = _checked(
        "creating user-group",
        call("PUT", f"{base}/user-groups", token=tenant_token, host=domain,
             body={"name": f"{tenant_id}-{label}-group"}),
    )
    group_id = group["user_group"]["id"]

    user = _checked(
        "creating user",
        call("PUT", f"{base}/users", token=tenant_token, host=domain,
             body={"user_group_id": group_id, "name": f"{tenant_id}-{label}-user"}),
    )
    user_id = user["user"]["id"]

    key = _checked(
        "creating api-key",
        call("POST", f"{base}/users/{user_id}/api-keys", token=tenant_token, host=domain,
             body={"name": f"{tenant_id}-{label}-key"}),
    )

    return {
        "tenant_token": tenant_token,
        "client_key": key["key"],
        "user_group_id": group_id,
        "user_id": user_id,
    }

