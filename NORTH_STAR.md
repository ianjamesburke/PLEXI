# Plexi North Star

> **Plexi — the last app you'll need.**

This is the long-term direction. The [v1 scope freeze](#v1-scope-freeze) decides what can hold up the first stable release.

---

**The last app you'll need.** Not because it does everything. Because you never outgrow it. You grow it.

Plexi is not a SaaS you subscribe to, it's a PC operating system/work environment you own and continue to customize.

It's for people who are ready for a highly customizable PC experience but might not be ready to move to linux from mac or windows.

Plexi is a mini-OS: a tiling, terminal-native personal computing environment where plugins, agents, and terminals share one UI/UX language.
You install it once and build your working environment on top of it for the rest of your life. Software has the ownership relationship backwards — you subscribe to tools you can't modify, storing data you can't inspect, that vanish when you stop paying. Plexi is the opposite bet: an environment you own completely, the way you own a book. And it is built for human + AI collaboration from the ground up — a garden both participants tend, growing interfaces that fit the person using them — not a chat window bolted onto software that was never built to reason about itself.

---

## The Commandments

Evaluate every proposed feature against these commandments before adding it to the plan.

1. **All data lives in portable, open formats — markdown, JSON, TOML.** App state, permission logs, agent transcripts: plain files on your disk that will still open in 100 years. If Plexi disappeared tomorrow, everything you made would still work.

2. **Ergonomics first, then play.** Friction is a bug we treat like a crash. Driving plexi should feel as fast and intuitive as a video game.

3. **Keyboard-first. The mouse is optional.** Every interaction has a keyboard path, and the fast path is the default path.

    **Every action is a command.** Cmd+P is the discovery path for every user-facing Plexi action: moving focus, launching plugins, opening contexts, moving panes, and changing settings. A central command registry gives each action a stable identity, searchable name and aliases, explicit targets and arguments, and availability rules. The palette and configurable keybindings invoke the same command; shortcuts are the learned fast path. Commands remain discoverable when unavailable and explain what they need. Any exception must have an explicit product or security reason.

    Opening the palette preserves the invoking pane and selection. Pane commands act on selected panes when a selection exists, otherwise on the focused pane, and show which targets they will affect. CLI and agent entry points share command behavior and retain their capability checks; discoverability never grants authority.

    **Ctrl+Enter is the keyboard right-click.** On a selected item it opens the same menu a right-click would: that item's commands, with their shortcuts. Terminals and text being edited keep the key.

4. **Every Plexi feature is reachable through the Plexi CLI.** 99% of commands are run by agents. The CLI is the product — the primary interface for humans and agents alike, never a developer escape hatch. If a feature isn't in the CLI, it doesn't exist for the agent.

5. **`--help` covers the entire surface.** An agent — or a person whose first terminal was last month — can learn all of Plexi without leaving it. Help text explains what, why, and what it connects to. It is load-bearing: agents discover capabilities by reading it.

6. **If it needs a manual, it needs a redesign.** No jargon without explanation, no dead commands, no stubs. Obvious over clever.

7. **Your environment is an inheritance.** A Plexi instance is a complete record of how a person works — every plugin, permission, transcript, and piece of state, portable and ownable. Hand someone your machine, and you hand them your working life. Hand the next generation your workflows the way you'd hand them a library. That has never been true of software before.

8. **The whole plugin lifecycle lives in Plexi — build, test, publish, iterate.** An agent scaffolds a plugin, hot-reloads it, tests it, and ships it to the marketplace without leaving the environment. Plugins are portable, auditable, replaceable; any process that speaks the protocol is an app.

9. **Local-first. Cloud is an option, never a dependency.** Sync, hosting, and the portable server instance are opt-in conveniences on the same architecture. Nothing required to run what you own lives on someone else's computer.

10. **Plugins never get ambient authority.** Every capability is declared in a manifest, granted with explicit scoped consent, and logged to an append-only audit trail. The host owns rendering and enforcement; plugins own state and intent. Security by construction, not by policy.

11. **Make the last 20% easy.** When a workflow needs human judgment, Plexi puts the relevant material and the means to change it directly in the person's hands. Their choices become durable, machine-readable changes that automation can continue from. Every handoff preserves context, makes the result immediately perceptible, and supports correction and undo.

    **Pull, never push.** Anything that needs a person (an ask, a failure, a result) waits, discoverable, until they pull it. Nothing takes focus, keys, or the screen when it arrives. When the window is unfocused, a dock badge counts as pull.

    Ask of every human-in-the-loop feature: **Which human decision does this make easier, and can the agent continue from that decision without asking the person to translate it back into instructions?** If the person must describe a change they already made, the handoff is incomplete.

12. **Adopt before invent.** Before adding any new primitive (keybind, command, pane or state model, config syntax), name the prior art (tmux, vim, VS Code, Zellij, ...) and copy its proven behavior. Depart only with a written reason it doesn't fit Plexi cleanly; then reimagine it, keeping the best refinements from existing tools.

    Ask of every new primitive: **What prior art does this copy, and where it departs, why?**

---

## Design Principles

**Product over primitive:** when a Plexi feature overlaps a UNIX primitive (PATH, make, env), the overlap validates the abstraction. The product layer — discoverability, scope labeling, secret injection, agent indexing — is the value. Never decline to build a feature because a power user could assemble it from parts; the target user can't, and the power user benefits from the structured version anyway.

**Small core, everything else an experiment:** stable ships a small core. Every other capability lives behind a per-feature experiment flag, off by default on every channel, and graduates to stable only once Ian uses it every day. Experiments own their data and never get migration code; graduation freezes the format.

**Grown, not universal:** no universal UI. Plexi grows to fit the individual, shaped by use, with the assistant as workspace operator and third-party AI plugins as ordinary capability-gated plugins — never ambient controllers.

---

## Plexi Core and the Plugin Ecosystem

**End goal: a core small enough to trust for life, and an ecosystem where anyone can grow the rest.**

**Core is what plugins can't be trusted to own:** layout, terminals, rendering, input, commands, permissions, secrets, audit, the plugin runtime, and the CLI. It changes slowly and its contracts keep old plugins and data working.

**Everything else is a plugin.** Core plugins are first-party features you use daily, shipped with Plexi. They get no private APIs: if one needs something, the public capability API grows for everyone. Each is good enough to rely on and clean enough to copy.

**The ecosystem loop:** hit friction, ask your agent, get a working plugin, use it, reshape it, share it. Installing someone else's plugin is as safe and legible as building your own: you see what it can touch, own its data, and can fork or remove it. A marketplace adds discovery, review, and payment; it is never required to build, share, or run.

**Build order:** each step earns the next.

1. First-party features run as core plugins on the public API.
2. An agent builds a good plugin on the first try.
3. Plugins package, install, and share locally.
4. Strangers' plugins are safe to run.
5. Marketplace and paid plugins.

Ask of every feature: **Can this be a plugin? If not, what is missing from the public API, or why must the host own it?**

---

## Who This Is For

Now (v1): developers running several CLI coding agents (Claude Code, Codex) on a Mac, who want the best host for the agents they already pay for. Destination: non-technical people who know AI power users have caught on to the terminal and want that leverage without the priesthood. Plexi wraps the whole experience in a CLI an agent can drive and a person can learn. Secondary: power users and agent builders who need a programmable, auditable environment — and a deployment model of "install Plexi, install the plugin, connect a key. Done."

---

## V1 scope freeze

**Run several CLI agents without losing your place.**

I’m editing a file while two agents work in separate terminals. One needs a decision. I finish typing, open the question when I’m ready, answer it and go straight back to my file. The right agent continues. Tomorrow I open the project and pick up the same conversations.

### What must work

- **Stay in control.** Launch the CLI agents you already use and tile them beside a shell. Switch panes from the keyboard. An arriving request never takes focus or consumes a keystroke meant for another pane.
- **Answer in context.** See which agent and project need you. Dismiss a question and find it again. Answer once, see the requesting agent continue and verify the other agent got nothing. Keep permission approvals distinct from answers. A closed requester cannot receive a late approval.
- **Inspect the work.** Find, open, create, edit and save a project file alongside the terminal. Keep the shell, agent and file in reach when switching projects. Agents can use the Plexi CLI to open work for review without taking focus.
- **Come back.** On quit, protect unsaved edits. On reopen, restore the layout and files. Resume a supported conversation with its history and persona intact. If resume fails, say so and offer a fresh start explicitly. A local restart carries no promise of uninterrupted processes.
- **Make one local tool.** Have an agent use the public SDK to build, check and open a small local plugin, such as a panel listing this project's test commands. Change it and reopen it in the same project. A denied operation stays denied.

### What counts as a pass

An independent tester on a clean profile and Ian in daily use must complete this story on the same installed Apple Silicon Mac release candidate. Use the [Workbench walkthrough](docs/walkthrough-core.md) for the detailed interactions. Start with default Plexi settings and the advertised agent CLIs installed and signed in. A required experiment, a source patch or a developer-only workaround fails the run. Record the build and observed outcomes in Stint.

Stable also requires the release test suite, signed and notarized installation and update, a published licence and verified protection of secrets, scoped permissions and user data. Preserve each agent vendor’s sandbox. Only a human click in Plexi can grant a protected request.

### What stays out

Full editor extensibility, converting Explorer and Notes to plugins, third-party plugin distribution, a marketplace, advanced media tooling, voice, the global Assistant, agent teams and remote sessions can all wait. Existing experiments may stay behind their switches. The core plugin architecture above remains the destination.

**Freeze rule.** A change enters v1 only if it fixes a reproducible failure of this story or satisfies a release requirement above. Name the failing interaction and the evidence that will prove it fixed. Everything else waits for after 1.0. Only Ian can reopen scope, by explicitly changing this section. Earlier milestones and backlog tags alone cannot expand it.

---

## The Progression

- **Foundation** *(shipped)* — tiling layout, terminal + plugin panes, PGAP v4 + Python SDK, typed pipes, contexts, capability system with audit trail, CLI, bundled plugins.
- **Phase 2 — The Protocol** — declarative host-rendered UI; a polished plugin in under 100 lines of Python.
- **v1** *(now)* — [The frozen release story](#v1-scope-freeze).
- **Rex compatibility** *(after v1)* — Aim to become a client partner of Superlogical by following the [Rex server protocol](https://www.superlogical.com/rex/docs/reference/api). Open a running Rex terminal in a Plexi pane, stream its output, send input and reconnect from another device without restarting the work. Rex owns the remote session. Plexi owns the local workspace and its permissions. Local terminals work independently of Rex.
- **Phase 3 — Intelligence** — ships only once it replaces Ian's own agent setup day to day. The host Assistant, an ordinary boxed agent with no private back door, becomes a full workspace operator: typed host tools behind the permission broker, named agent personas, skills, plugin connectors, AI onboarding for non-technical users.
- **Phase 4 — The Platform** — WASM runtime (same plugin contract, true sandboxing, mobile-viable), marketplace with review flow and revenue sharing.
- **Phase 5 — The Portable Instance** — your environment runs as a server, local or cloud, same architecture; thin clients attach from anywhere; SpacetimeDB persistence/sync.
- **Phase 6 — Ubiquity** — Linux, Windows, any device that can run a process and render a frame. Same config, same keybindings, for life.
- **Phase ∞ — The Inheritance Layer** — commandment 7, fully realized.

---

## What Does Not Belong Here

- Cloud-required features (sync is opt-in and portable)
- Plugins that duplicate what a terminal already does well
- Capabilities that require trusting the plugin rather than the protocol
- Two sources of truth for state or permissions
- Complexity that serves the implementation rather than the capability
- Pixel math in plugin code — plugins declare structure; the host renders

For the plugin-framework and marketplace execution plan, see [`docs/app-framework-marketplace.md`](docs/app-framework-marketplace.md).
