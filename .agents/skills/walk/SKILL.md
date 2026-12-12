---
name: walk
description: Walk Ian through the alpha checks only a person can do, one at a time, in order. Use when Ian says walk, "what do I test", "next check", or types /walk.
---

# Walk

Ian sees one check at a time. Never a list, a count or a stint dump.

## Before the first check (silent)
1. Collect open walks: `stint list --tag dogfood`, plus `walk:` items only.
2. Keep a check only if it needs Ian's hands or eyes: a click in the Plexi window, how something looks or feels, keyboard behaviour in the real app. Anything an agent can prove by CLI or test, prove it yourself and drop it. Merge duplicates.
3. Order: setup first (install, restart, reset, experiment approvals), then checks that share setup, riskiest first.
4. Do every setup step you can yourself (`just install`). Confirm the installed version contains each change. Never restart Ian's host.

## Each check
- **Do:** exact steps, with real keys (grep `src/host/keys.rs`) and commands.
- **Expect:** what he should see.
Then stop. He answers pass, what broke, or a question. Stay on the check until it has a verdict.

## Verdicts
- Pass: next check.
- Broke: read `plexi-logs`, file a fix stint (`create-stint`), say its number and name in one line, next check.
- Record each verdict in the walk stint's body. All its checks passed or filed: `stint done`.

## Finish
One line: what passed, what was filed. If nothing was filed, ask whether to promote beta.
