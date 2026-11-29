"""SDK v3 balls app tests."""

from __future__ import annotations

from plexi_sdk.events import MouseEvent, RenderFrame, Resize

import balls


def _one_ball(x: float, y: float, r: float) -> dict:
    return {"x": x, "y": y, "vx": 0.0, "vy": 0.0, "r": r, "color": "#ffffff"}


def test_collision_draws_touching_balls_in_a_full_pane_canvas() -> None:
    from plexi_sdk import theme

    left = _one_ball(120.0, 100.0, 35.0)
    right = _one_ball(191.0, 100.0, 35.0)
    left["vx"] = 120.0
    right["vx"] = -120.0
    balls._runtime = {"balls": [left, right], "w": 640.0, "h": 360.0}

    effects = balls.update(RenderFrame(frame_id=1, elapsed=balls.TARGET_DT))

    assert effects == []
    assert left["vx"] == -120.0 and right["vx"] == 120.0
    assert left["y"] > 100.0
    canvas = balls.view().to_node()
    assert canvas["type"] == "canvas"
    assert canvas["grow"]
    assert canvas["fit"] == "contain"
    assert canvas["width"] == 640.0 and canvas["height"] == 360.0
    assert canvas["commands"][0]["fill"] == theme.bg_darkest
    left_face, right_face = [
        cmd for cmd in canvas["commands"] if cmd["type"] == "circle" and cmd["fill"] == "#ffffff"
    ]
    assert left_face["cy"] == right_face["cy"]
    assert left_face["cx"] + left_face["r"] == right_face["cx"] - right_face["r"]


def test_init_uses_continuous_scheduler_not_timers() -> None:
    effects = balls.init((640.0, 360.0), [])

    assert any(
        type(effect).__name__ == "SetSchedulerMode"
        and effect.mode == "continuous"
        and effect.fps == balls.TARGET_FPS
        for effect in effects
    )
    assert not any(type(effect).__name__ == "SetTimer" for effect in effects)


def test_click_empty_adds_ball_at_cursor_click_ball_removes() -> None:
    balls._runtime = {"balls": [_one_ball(100.0, 100.0, 20.0)], "w": 640.0, "h": 360.0}

    # Click empty space -> add a ball at the exact cursor position.
    balls.update(MouseEvent(x=400.0, y=300.0, pressed=True))
    assert len(balls._runtime["balls"]) == 2
    added = balls._runtime["balls"][-1]
    assert (added["x"], added["y"]) == (400.0, 300.0)

    # Click inside the original ball's circle hitbox -> remove it.
    balls.update(MouseEvent(x=100.0, y=100.0, pressed=True))
    remaining = balls._runtime["balls"]
    assert len(remaining) == 1
    assert (remaining[0]["x"], remaining[0]["y"]) == (400.0, 300.0)


def test_resize_moves_walls_to_live_dims() -> None:
    balls._runtime = {"balls": [_one_ball(100.0, 100.0, 20.0)], "w": 640.0, "h": 360.0}
    balls.update(Resize(width=1000.0, height=800.0))
    assert balls._runtime["w"] == 1000.0
    assert balls._runtime["h"] == 800.0


def test_floor_bounce_uses_live_height() -> None:
    # A ball resting past a shrunken floor is pushed back onto the new floor.
    balls._runtime = {"balls": [_one_ball(100.0, 350.0, 20.0)], "w": 640.0, "h": 360.0}
    balls._runtime["balls"][0]["vy"] = 100.0
    balls.update(Resize(width=640.0, height=200.0))
    balls.update(RenderFrame(frame_id=1, elapsed=balls.TARGET_DT))
    ball = balls._runtime["balls"][0]
    assert ball["y"] <= 200.0 - ball["r"] + 1e-6


def test_ball_stays_below_the_click_hint() -> None:
    ball = _one_ball(100.0, 30.0, 20.0)
    ball["vy"] = -100.0
    balls._runtime = {"balls": [ball], "w": 640.0, "h": 360.0}

    balls.update(RenderFrame(frame_id=1, elapsed=balls.TARGET_DT))

    assert ball["y"] - ball["r"] == balls.PLAYFIELD_TOP
    assert ball["vy"] > 0
    assert balls.update(MouseEvent(x=100.0, y=8.0, pressed=True)) == []
