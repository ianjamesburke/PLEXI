import importlib.util
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
APP = ROOT / "plugins" / "kraken" / "main.py"


def _load_app_module():
    spec = importlib.util.spec_from_file_location("kraken_app", APP)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_parse_prices_maps_kraken_pair_to_requested_pair():
    app = _load_app_module()
    result = {
        "XXBTZUSD": {
            "c": ["65000.1", "0.1"],
            "b": ["64999.0"],
            "a": ["65001.0"],
            "h": ["66000.0"],
            "l": ["64000.0"],
        }
    }

    prices = app._parse_prices(["XBTUSD"], result)

    assert prices["XBTUSD"]["last"] == "65000.1"
    assert prices["XBTUSD"]["bid"] == "64999.0"


def test_select_list_mouse_selection_and_refresh_subtitle():
    import plexi_sdk as sdk
    from plexi_sdk import _v3_state
    from plexi_sdk.effects import SetState
    from plexi_sdk.events import UiAction

    app = _load_app_module()
    _v3_state._state = sdk.StateSnapshot(dict(app.DEFAULT_STATE, loading=True), {})
    _v3_state._in_view = False

    node = app.view().to_node()
    header = node["children"][0]
    assert header["type"] == "surface_header"
    assert header["subtitle"] == "market ticker · refreshing…"
    select_list = node["children"][1]
    assert select_list["items"][0]["on_select"] == "pair:0"
    detail_card = node["children"][2]
    assert detail_card["type"] == "card"

    effects = app.update(UiAction("pair:2"))
    updated = next(effect for effect in effects if isinstance(effect, SetState)).data
    assert updated["selected"] == 2

    # Pre-seeded ticker state is preserved by init() without forcing loading=True.
    _v3_state._state = sdk.StateSnapshot(
        {
            "pairs": [
                {
                    "pair": "XBTUSD",
                    "label": "BTC/USD",
                    "last": "65000.1",
                    "change": "+2.1%",
                    "high": "66000.0",
                    "low": "64000.0",
                    "volume": "1234.5",
                }
            ],
            "selected": 0,
        },
        {},
    )
    init_effects = app.init((800, 600), [])
    init_state = next(e for e in init_effects if isinstance(e, SetState)).data
    assert init_state["loading"] is False
    assert init_state["prices"]["XBTUSD"]["last"] == "65000.1"



def test_host_refusal_reads_as_a_refusal_not_an_empty_ticker():
    """Stint 1489: a refused fetch shows the host's refusal, which says how
    to allow it, instead of "last -" rows and an error badge."""
    import json

    import plexi_sdk as sdk
    from plexi_sdk import _v3_state
    from plexi_sdk.effects import SetState
    from plexi_sdk.events import HttpResponse

    app = _load_app_module()
    _v3_state._state = sdk.StateSnapshot(dict(app.DEFAULT_STATE, loading=True), {})
    _v3_state._in_view = False
    refusal = "net.http is denied for kraken. To allow it, run `plexi permissions allow cap:kraken:net.http`."
    effects = app.update(HttpResponse(status=0, error=refusal, refused="net.http"))
    data = next(effect for effect in effects if isinstance(effect, SetState)).data
    assert data["refused"] == refusal
    assert data["loading"] is False
    assert app._status(data) == "Network access refused"

    _v3_state._state = sdk.StateSnapshot(data, {})
    tree = json.dumps(app.view().to_node())
    assert "Network access refused" in tree
    assert "plexi permissions allow cap:kraken:net.http" in tree
    assert "last -" not in tree

    # A later successful fetch clears the refusal.
    ok = HttpResponse(status=200, body=b'{"error": [], "result": {}}')
    data = next(e for e in app.update(ok) if isinstance(e, SetState)).data
    assert data["refused"] == ""
