"""UI Gallery — a compact V3 reference for declarative SDK components."""

from plexi_sdk.effects import SetTitle
from plexi_sdk.ui import (
    TEXT_BODY, TEXT_TITLE, Column, Divider, FooterKeys, Heading, Label, Spacer, SurfaceHeader,
)


def init(_size, _args):
    return [SetTitle("UI Gallery")]


def update(_event):
    return []


def view():
    return Column([
        SurfaceHeader("UI Gallery", subtitle="SDK component reference"),
        Heading("Typography"),
        Heading("Heading level 1", size=TEXT_TITLE),
        Heading("Heading level 2"),
        Heading("Heading level 3", size=TEXT_BODY),
        Label("Label — body tone (default)"),
        Label("Label — caption tone", tone="caption"),
        Label("Label — hint tone", tone="hint"),
        Spacer(size=8.0),
        Divider(),
        Heading("Footer"),
        FooterKeys([("q", "quit"), ("j/k", "scroll")]),
    ], grow=True)
