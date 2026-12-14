"""Request the system voice through the packaged Python bridge."""

from plexi_sdk.effects import Speak
from plexi_sdk.ui import Column, SurfaceHeader, Text


def init(size, args):
    return [Speak("Your next review starts at ten. The prototype is ready.")]


def update(event):
    return []


def view():
    return Column([
        SurfaceHeader("Morning briefing", "Monday"),
        Text("10 AM   Design review", size=16, bold=True),
        Text("The prototype is ready. Bring the latest layout sketches."),
        Text("1 PM   Project sync", size=16, bold=True),
        Text("Review the release checklist with the team."),
    ], gap=12)
