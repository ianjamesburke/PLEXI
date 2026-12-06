from __future__ import annotations

import plexi_sdk as sdk
import pytest
from plexi_sdk import _v3_state
from plexi_sdk.effects import PermissionDecision, ReadPermissionDecisions, SetState
from plexi_sdk.events import KeyEvent, PermissionInventory, UiAction, UiValueChange

import main as permissions


def _rendered_action(label: str) -> str:
    from plexi_sdk._adapter import _encode_uitree

    tree = _encode_uitree(permissions.view())
    return next(node["data"]["on_click"] for node in tree["nodes"]
                if node["data"].get("label") == label)


def test_in_use_once_renders_revoke_for_original_grant() -> None:
    state = {**permissions.DEFAULT_STATE, "mode": "detail", "entries": [
        {"id": "original-once", "kind": "in use", "duration": "once", "tool": "probe.run"},
    ]}
    _set_state(state)
    assert any("in use" in line for line in _texts(permissions.view()))
    effects = permissions.update(UiAction(_rendered_action("Revoke")))
    decision = next(effect for effect in effects if isinstance(effect, PermissionDecision))
    assert (decision.id, decision.action) == ("original-once", "revoke")


@pytest.mark.parametrize("label,action,kind", [
    ("Allow", "allow", "deny"),
    ("Revoke", "revoke", "allow"),
    ("Ask again", "reset", "deny"),
])
@pytest.mark.parametrize("change", ["removed", "empty", "reordered"])
def test_rendered_decision_binds_entry_across_poll(label, action, kind, change) -> None:
    clicked = {"id": "clicked:entry", "kind": kind, "tool": "clicked.tool"}
    other = {"id": "other", "kind": kind, "tool": "other.tool"}
    _set_state({**permissions.DEFAULT_STATE, "mode": "detail", "entries": [clicked, other]})
    handler = _rendered_action(label)
    entries = {"removed": [other], "empty": [], "reordered": [other, clicked]}[change]
    _set_state(_state_effect(permissions.update(PermissionInventory(entries=entries))))
    effects = permissions.update(UiAction(handler))
    decisions = [effect for effect in effects if isinstance(effect, PermissionDecision)]
    if change == "reordered":
        assert len(decisions) == 1
        assert (decisions[0].id, decisions[0].action) == (clicked["id"], action)
    else:
        assert decisions == []
        data = _state_effect(effects)
        assert data["notice"]
        _set_state(data)
        assert data["notice"] in _texts(permissions.view())


def test_missing_ids_are_rejected_in_inventory_and_saved_state() -> None:
    rows = [{"kind": "deny"}, {"kind": "pending"}, {"id": "", "kind": "allow"},
            {"id": None}, {"id": " "}, {"id": 123}]
    _set_state(dict(permissions.DEFAULT_STATE))
    data = _state_effect(permissions.update(PermissionInventory(entries=rows)))
    assert data["entries"] == []
    _set_state({**permissions.DEFAULT_STATE, "entries": rows})
    assert permissions._state()["entries"] == []


@pytest.mark.parametrize("action", ["allow", "revoke", "reset"])
def test_button_without_target_never_falls_back_to_selection(action) -> None:
    _set_state(_sample_state())
    effects = permissions.update(UiAction(f"permissions:{action}"))
    assert not any(isinstance(effect, PermissionDecision) for effect in effects)
    assert _state_effect(effects)["notice"]


def _entry_action(handler: str, key: str) -> UiAction:
    return UiAction(handler, node_key=permissions.ENTRY_LIST, action_id=handler, item_key=key)


def test_keyboard_revoke_uses_host_target() -> None:
    _set_state(_sample_state())
    assert permissions.update(KeyEvent("x")) == []
    effects = permissions.update(_entry_action(permissions.REVOKE_SELECTED, "grant-deny"))
    decision = next(effect for effect in effects if isinstance(effect, PermissionDecision))
    assert (decision.id, decision.action) == ("grant-deny", "revoke")


def test_inline_open_uses_host_selection_before_guest_tree_refresh() -> None:
    _set_state(_sample_state())
    # Host selection moved to B while the guest still has its original seed.
    event = _entry_action(permissions.OPEN_ENTRY, "grant-deny")
    _set_state(_state_effect(permissions.update(event)))
    assert "Id: grant-deny" in _texts(permissions.view())


def test_back_node_survives_inventory_rebuild_after_revoke() -> None:
    from plexi_sdk._adapter import _encode_uitree
    from plexi_sdk._v3_runtime import PluginRuntime
    from plexi_sdk.events import TimerFired

    runtime = PluginRuntime.__new__(PluginRuntime)
    runtime._last_tree = None
    runtime._next_tree_node_id = 0
    pending = {"id": "ask", "kind": "pending", "tool": "probe.pending"}
    timer = {"id": "timer", "kind": "allow", "tool": "timer"}
    _set_state({**permissions.DEFAULT_STATE, "mode": "detail", "entries": [pending, timer]})
    before = runtime._stabilize_tree_ids(_encode_uitree(permissions.view()))
    runtime._last_tree = before
    back = next(node for node in before["nodes"] if node["data"].get("label") == "Back")

    # Force the poll's response between resolving Back and dispatching its id.
    assert isinstance(permissions.update(TimerFired(id=permissions.POLL_TIMER))[0], ReadPermissionDecisions)
    _set_state(_state_effect(permissions.update(PermissionInventory(entries=[timer]))))
    after = runtime._stabilize_tree_ids(_encode_uitree(permissions.view()))
    current = next(node for node in after["nodes"] if node["data"].get("label") == "Back")
    assert back["id"] == current["id"]
    assert permissions._state()["selected_id"] is None
    assert permissions._state()["opened_id"] is None
    old_actions = {node["id"] for node in before["nodes"]
                   if node["data"].get("on_click", "").startswith(("permissions:allow:", "permissions:revoke:"))}
    assert old_actions
    assert old_actions.isdisjoint(node["id"] for node in after["nodes"])

    # Choose the remaining grant explicitly. A later poll can add a denial
    # before it. Back still denotes
    # navigation, while none of the prior decision's actions may be retargeted.
    for key in ("down", "enter"):
        effects = permissions.update(KeyEvent(key))
        if effects:
            _set_state(_state_effect(effects))
    assert "Id: timer" in _texts(permissions.view())
    after = runtime._stabilize_tree_ids(_encode_uitree(permissions.view()))
    back = next(node for node in after["nodes"] if node["data"].get("label") == "Back")
    runtime._last_tree = after
    denial = {"id": "denial", "kind": "deny", "tool": "probe.denied"}
    _set_state(_state_effect(permissions.update(PermissionInventory(entries=[denial, timer]))))
    rebuilt = runtime._stabilize_tree_ids(_encode_uitree(permissions.view()))
    assert next(node for node in rebuilt["nodes"] if node["id"] == back["id"])["data"]["on_click"] == "permissions:back"


def _set_state(values: dict) -> None:
    raw = {key: b"" for key in values}
    _v3_state._state = sdk.StateSnapshot(values, raw)
    _v3_state._in_view = False


def _state_effect(effects: list) -> dict:
    effect = next(effect for effect in effects if isinstance(effect, SetState))
    return effect.data


def _sample_state() -> dict:
    return {
        **permissions.DEFAULT_STATE,
        "entries": [
            {
                "id": "grant-allow",
                "kind": "allow",
                "duration": "until",
                "actor_id": "pane:1",
                "tool": "chess.state",
                "resource_id": "game-1",
                "when": "2026-10-06 00:00:00 UTC",
                "source": "user",
                "workspace": "/workspace",
            },
            {
                "id": "grant-deny",
                "kind": "deny",
                "duration": "always",
                "actor_id": "agent:assistant:2",
                "tool": "chess.legal_moves",
                "resource_id": "game-1",
                "when": "2026-10-06 00:01:00 UTC",
                "source": "user",
                "workspace": "/workspace",
            },
        ],
    }


def test_inventory_replaces_entries() -> None:
    _set_state(dict(permissions.DEFAULT_STATE))

    effects = permissions.update(
        PermissionInventory(
            entries=[
                {
                    "id": "grant-deny",
                    "kind": "deny",
                    "actor_id": "pane:4",
                    "tool": "chess.state",
                    "when": "2026-10-06 01:00:00 UTC",
                }
            ],
            notice="",
            status="list",
        )
    )
    data = _state_effect(effects)
    assert data["entries"][0]["id"] == "grant-deny"
    assert data["entries"][0]["kind"] == "deny"
    assert data["entries"][0]["tool"] == "chess.state"


def test_revoke_reset_and_allow_ask_the_host() -> None:
    _set_state(_sample_state())

    assert permissions.update(UiValueChange("permissions:selection", "grant-deny")) == []
    effects = permissions.update(UiAction("permissions:reset:grant-deny"))
    decision = next(effect for effect in effects if isinstance(effect, PermissionDecision))
    assert decision.action == "reset"
    assert decision.id == "grant-deny"

    _set_state(_sample_state())
    effects = permissions.update(UiAction("permissions:revoke:grant-allow"))
    decision = next(effect for effect in effects if isinstance(effect, PermissionDecision))
    assert decision.action == "revoke"
    assert decision.id == "grant-allow"

    effects = permissions.update(UiAction("permissions:allow:grant-deny"))
    decision = next(effect for effect in effects if isinstance(effect, PermissionDecision))
    assert decision.action == "allow"
    assert decision.id == "grant-deny"


def test_init_reads_the_monitor() -> None:
    _set_state(_sample_state())
    effects = permissions.init((800, 600), [])
    assert any(isinstance(effect, ReadPermissionDecisions) for effect in effects)


def _texts(node) -> list[str]:
    raw = node.to_node() if hasattr(node, "to_node") else node
    found: list[str] = []

    def walk(value) -> None:
        if isinstance(value, dict):
            if value.get("type") == "text" and isinstance(value.get("text"), str):
                found.append(value["text"])
            for child in value.values():
                walk(child)
        elif isinstance(value, list):
            for child in value:
                walk(child)

    walk(raw)
    return found


def test_unchanged_inventory_does_not_repaint() -> None:
    _set_state(dict(permissions.DEFAULT_STATE))
    event = PermissionInventory(entries=[], notice="", status="list")
    first = permissions.update(event)
    assert any(isinstance(effect, SetState) for effect in first)
    _set_state(_state_effect(first))
    second = permissions.update(PermissionInventory(entries=[], notice="", status="list"))
    assert second == []


def test_empty_inventory_is_honest() -> None:
    _set_state(dict(permissions.DEFAULT_STATE))
    waiting = _texts(permissions.view())
    assert "Waiting for permission decisions…" in waiting
    assert "No permission decisions." not in waiting

    effects = permissions.update(PermissionInventory(entries=[], notice="", status="list"))
    _set_state(_state_effect(effects))
    empty = _texts(permissions.view())
    assert "No permission decisions." in empty
    assert "Waiting for permission decisions…" not in empty


def test_seeded_entries_show_before_inventory() -> None:
    _set_state(_sample_state())
    texts = _texts(permissions.view())
    assert "Waiting for permission decisions…" not in texts
    assert "No permission decisions." not in texts


def test_list_and_detail_views_use_app_bar_and_actions() -> None:
    from plexi_sdk.ui import Actions, SurfaceHeader

    _set_state(_sample_state())
    list_view = permissions.view()
    assert isinstance(list_view.children[0], SurfaceHeader)
    assert any(isinstance(getattr(child, "child", child), Actions) for child in list_view.children)
    list_node = list_view.to_node()
    header = list_node["children"][0]
    assert header["type"] == "surface_header"
    assert header["title"] == "Permissions"

    _set_state({**_sample_state(), "mode": "detail"})
    detail_view = permissions.view()
    assert isinstance(detail_view.children[0], SurfaceHeader)
    assert any(isinstance(getattr(child, "child", child), Actions) for child in detail_view.children)
    detail_node = detail_view.to_node()
    detail_header = detail_node["children"][0]
    assert detail_header["type"] == "surface_header"
    assert detail_header["title"] == "Permissions"



@pytest.mark.parametrize("mode", ["list", "detail"])
def test_selection_follows_id_after_reorder(mode) -> None:
    data = {**_sample_state(), "mode": mode}
    _set_state(data)
    _set_state(_state_effect(permissions.update(PermissionInventory(entries=data["entries"][::-1]))))
    revoke = KeyEvent("x") if mode == "detail" else _entry_action(permissions.REVOKE_SELECTED, "grant-allow")
    decision = next(e for e in permissions.update(revoke) if isinstance(e, PermissionDecision))
    assert decision.id == "grant-allow"
    if mode == "list":
        _set_state(_state_effect(permissions.update(_entry_action(permissions.OPEN_ENTRY, "grant-allow"))))
    assert "Id: grant-allow" in _texts(permissions.view())


def test_selection_clears_when_entry_disappears() -> None:
    data = {**_sample_state(), "mode": "detail"}
    _set_state(data)
    _set_state(_state_effect(permissions.update(PermissionInventory(entries=data["entries"][1:]))))
    effects = permissions.update(KeyEvent("x"))
    assert not any(isinstance(e, PermissionDecision) for e in effects)
    assert _state_effect(effects)["notice"]
    assert "Id: grant-deny" not in _texts(permissions.view())


def test_duplicate_ids_are_rejected_with_notice() -> None:
    rows = [{"id": "duplicate", "kind": "deny"}, {"id": "duplicate", "kind": "pending"},
            {"id": "unique", "kind": "allow"}]
    _set_state(dict(permissions.DEFAULT_STATE))
    data = _state_effect(permissions.update(PermissionInventory(entries=rows)))
    assert [row["id"] for row in data["entries"]] == ["unique"]
    assert "duplicate" in data["notice"].lower()
    _set_state({**permissions.DEFAULT_STATE, "entries": rows})
    assert [row["id"] for row in permissions._state()["entries"]] == ["unique"]
    assert permissions._state()["notice"]


@pytest.mark.parametrize("kind", ["allow", "", "unknown"])
def test_allow_refuses_wrong_kind(kind) -> None:
    _set_state({**permissions.DEFAULT_STATE, "entries": [{"id": "wrong", "kind": kind}]})
    effects = permissions.update(UiAction("permissions:allow:wrong"))
    assert not any(isinstance(e, PermissionDecision) for e in effects)
    assert _state_effect(effects)["notice"]


@pytest.mark.parametrize("removed", [False, True])
def test_rendered_open_and_row_selection_bind_entry_across_poll(removed) -> None:
    from plexi_sdk._adapter import _encode_uitree

    data = _sample_state()
    _set_state(data)
    tree = _encode_uitree(permissions.view())
    assert not any(n["data"].get("label") == "Open" for n in tree["nodes"])
    select_list = next(n["data"] for n in tree["nodes"] if n["data"]["type"] == "select_list")
    item = select_list["items"][0]
    assert item["key"] == "grant-allow"
    assert [(a["id"], a["label"], a["selected_only"]) for a in item["actions"]] == [
        (permissions.OPEN_ENTRY, "Open", True),
    ]
    assert select_list["shortcuts"] == [("x", permissions.REVOKE_SELECTED)]
    entries = data["entries"][1:] if removed else data["entries"][::-1]
    polled = _state_effect(permissions.update(PermissionInventory(entries=entries)))
    _set_state(polled)
    result = _state_effect(permissions.update(_entry_action(permissions.OPEN_ENTRY, item["key"])))
    if removed:
        assert result["opened_id"] is None
        assert result["notice"]
    else:
        assert result["opened_id"] == "grant-allow"
        assert result["mode"] == "detail"


@pytest.mark.parametrize("kind", ["deny", "pending"])
def test_allow_accepts_eligible_kind(kind) -> None:
    _set_state({**permissions.DEFAULT_STATE, "entries": [{"id": "eligible", "kind": kind}]})
    effects = permissions.update(UiAction("permissions:allow:eligible"))
    assert any(isinstance(e, PermissionDecision) and e.id == "eligible" for e in effects)


def test_cleared_selection_stays_clear_on_subsequent_poll() -> None:
    data = {**_sample_state(), "mode": "detail"}
    _set_state(data)
    _set_state(_state_effect(permissions.update(PermissionInventory(entries=data["entries"][1:]))))
    # Reintroducing the removed entry does not silently reselect it either.
    _set_state(_state_effect(permissions.update(PermissionInventory(entries=data["entries"]))))
    assert permissions._state()["selected_id"] is None
    effects = permissions.update(KeyEvent("x"))
    assert not any(isinstance(e, PermissionDecision) for e in effects)
