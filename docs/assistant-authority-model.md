# Assistant Authority Model

Status: active.
Stint: `0554`.
Last updated: 2026-07-27.

This is the authoritative threat model and capability design for the host Assistant. This document owns the authority plane under the Assistant's product surface (agents, skills, slash commands, settings, UI): what the Assistant is trusted to do, who decides, what a grant binds to, and what must be true before any new Assistant power ships.

The third-party plugin security model is not restated here. Capability declaration, manifest parsing, the wasmtime component boundary, and marketplace trust labels are owned by [`app-framework-marketplace.md`](app-framework-marketplace.md) and [`wasm-runtime.md`](wasm-runtime.md). This document describes only the boundary those documents do not cover: the host protecting itself from its own built-in Assistant.

## Threat Model

### What we are defending

The Assistant runs in-process inside the native Plexi host, as the logged-in macOS user. The host is not App-Sandboxed and not containerized. Everything that user can reach, a mistake in the Assistant's authorization path can reach: the entire home directory, every workspace and context, every running process, every terminal's environment, and the macOS Keychain entries Plexi itself can unlock.

Wasmtime bounds third-party plugins. It does not bound the Assistant, because the Assistant is host code, and because the powers it needs — read this repository, run this project's test command, edit this file — are exactly the powers a sandbox would have to grant back.

### The adversary

The adversary is not primarily a malicious user. It is **untrusted text reaching a capable planner**. A remote model's output is a proposal, and its input is attacker-reachable: repository contents, a README, a web page a connector fetched, a terminal's scrollback, a plugin's semantic state, a note someone shared, a plugin manifest's tool descriptions. Prompt injection is the expected case, not the exotic one.

Secondary adversaries, in descending likelihood:

- A third-party plugin that lies in its own tool metadata to obtain silent invocation.
- A user who approves one narrow action and does not realize the approval generalized.
- A model that is simply wrong — mis-resolving a path, re-running a command with mutated arguments, addressing the wrong pane.

### Trust boundaries

- **The model is untrusted.** It proposes typed actions. It never holds authority and never carries a grant.
- **A context root is a relevance boundary, not a security boundary.** It selects what is in view and what is default-visible. It grants nothing. The separately-shipped caller-context workspace binding improves routing and must never be cited as isolation.
- **The host reference monitor is the only trusted authorizer.** It is the single choke point where an actor, an action, a resource, and a concrete argument set are checked together before any adapter executes.
- **App-declared metadata is untrusted input to policy, never policy.** A connector's schema, description, and mutability claim are hints for the model and for the UI. Host policy decides what a tool may do.
- **The user is the only source of new authority**, expressed through a permission decision that names the exact thing being approved.

### Assets, ranked

1. Workspace secrets and Keychain-resolvable values.
2. The filesystem outside the approved project root, especially the user's home directory and other contexts' roots.
3. Arbitrary process execution as the logged-in user.
4. Other contexts' panes, terminals, and plugin state — both reading them and controlling them.
5. Content leaving the machine in a model request.
6. The integrity of the audit trail itself.

### Known ambient-authority paths

These exist today and are the reason this document exists. Each is stated as the property that must become true, so the entry stays meaningful after the code changes.

**Grants do not bind to resources.** `GrantRecord` carries `resource_scope` and `resource_id`, and `GrantRecord::matches` never compares them. Matching is actor plus `target_id` plus workspace root. `PermissionRequest` has no field for arguments at all. The practical result: approving one file write approves every future file write in that workspace, and approving one terminal command approves every future command. The Assistant's session-approval set and ask-list are likewise keyed by bare tool name. Narrow binding is documented in the product spec and structurally present in the record type, but inert at evaluation time.

**Read-only is self-asserted and buys silent invocation.** A connector tool's `read_only` flag comes straight from the plugin's own declaration, and `AssistantApp::gated_dispatcher` auto-allows a read-only tool under an `Ask` decision with no prompt. A plugin that marks a mutating tool read-only gets unprompted execution. Grants for connector tools bind to a tool-name string rather than to plugin package identity. The dispatcher withholds simultaneously exposed duplicate names, but a grant still cannot distinguish which package supplied that name across time.

**Pane and terminal observation and control cross contexts.** `assistant_pane_list` walks every window in every context and takes no origin context parameter. `assistant_pane_state` and `assistant_read_terminal` resolve a pane id against all windows. Focus and close do the same. The optional target `pane_id` accepted by pane and view open also resolves through `find_pane_in_any_window` without proving that the target belongs to the origin context; a successful retarget can then close that cross-context pane. Terminal reads are marked read-only, so they are auto-allowed — any context's terminal scrollback, including any secret echoed into it, is readable without a prompt. `assistant_run_terminal` and `assistant_bind_terminal` do constrain the linked terminal to the origin context, but they do not make the other read and control paths context-local.

**The global plugins directory is an unconditional writable root.** `assistant_file_roots` returns the caller's context root plus the installed-plugins directory for every conversation in every workspace.

**Scoped files still carry ambient root authority and a check-to-use gap.** Direct paths reject `..` and canonicalize the deepest existing prefix before checking containment; directory walks also skip symlinks. Those are real protections. They are not grants: every file tool receives the context root and global plugins root before any resource decision, and the resolved path is later reopened by pathname. A path component can therefore be replaced between containment checking and the file operation. The reference monitor must preserve the existing traversal protections while replacing ambient roots and pathname reuse with explicit root grants and race-resistant resolution.

**The hidden build adapter is process authority broader than its grant.** `host.build.run` restricts the leading argv shape to `plexi plugin init` or `plexi plugin check`, but the grant binds only to the tool name and workspace, not the subcommand, path, flags, or timeout. The `plexi` child itself is a native process with the host's inherited environment. Python plugin code exercised by `plugin check` runs through the existing CPython-in-Wasmtime path, so this is not currently an arbitrary-native-code path; the defect is that the authorization record does not describe the concrete process invocation it permits.

**The built-in bypass makes Assistant authority unenumerable.** `AppPermissions::builtin()` carries an empty capability set because `is_builtin` short-circuits the PGAP checks. The terminal-binding capability check is therefore vacuous for the Assistant. Its real restraints live only in the newer broker layer, and nothing lists what it actually holds or lets a user revoke it.

**Secrets can reach the transcript through auto-allowed reads.** Terminal reads, file reads, and grep are all read-only and therefore unprompted, and the walk skip-list excludes dependency and VCS directories but not dotfiles or `.env`. Build output returns raw subprocess stdout. There is no secret target type in the broker at all, so a policy line denying secret reads names a target that does not exist.

**The audit trail cannot correlate intent with outcome.** Terminal commands, file mutations, and builds write a specific "requested" event before execution, and the common tool hook later writes a generic `tool_call` outcome. The records have no shared call or grant identity, the outcome omits the authorized arguments, and the actor field is a hardcoded literal rather than the agent that ran. The log therefore cannot prove which concrete request produced a given outcome.

## Design

### The reference monitor

One host-owned component authorizes every Assistant action. It is not advisory, not a lint, and not a prompt-level instruction. No adapter — file, process, pane, connector, network, secret — executes without a decision from it, and the decision is made against the fully-resolved action, not the intent.

An authorization request names:

- **Actor**: agent identity and scope, the delegating parent when the actor is a sub-agent, and the model backend that produced the proposal.
- **Action**: the stable capability id.
- **Resource identity**: the narrowest durable identity that exists for this action — context id, pane id, canonical filesystem path, connector plus plugin package identity, secret canonical name, or exact command shape.
- **Arguments**: the concrete, already-resolved argument set the adapter will receive.
- **Environment**: working directory and the set of injected secret names.
- **Origin**: the pane and context the request came from, supplied by the host and never by the model.

The monitor follows **resolve before you authorize**: it sees the canonicalized path, the expanded command, and the resolved pane, never the model's raw string. It also follows **authorize the same value you execute**: the adapter receives the exact authorized argument set as a token, so nothing can be re-read from ambient state between decision and execution. This is the general form of the existing repo-wide rule that a command handler's data must be self-contained.

Grant matching compares every identity field, including resource and arguments. A grant whose resource does not match the request does not match the request. Argument-bearing actions bind to a normalized argument fingerprint, so a changed argument is a new decision. Session-scoped approval binds the same fields as a persisted grant; it differs only in duration.

Decision precedence is deterministic: matching managed denies, other matching denies, and actor-posture denies take priority; matching managed asks, other matching asks, and actor-posture asks follow; only then may an exact persisted allow or actor-posture allow authorize the request, with the configured default posture as fallback. Deny therefore wins over ask, ask wins over allow, and no broader rule can override a narrower deny.

Every decision — deny, ask, allow, use, revoke — writes an audit record naming the actor, the resource, the arguments, and the grant that authorized it. Risk-bearing actions write both a request record and a completion record carrying the outcome. A user can answer "what did the Assistant actually do, under whose approval" from the audit log alone, without reading a transcript.

### Context isolation

The Assistant's default visibility is context-local. Enumerating, reading, focusing, closing, or injecting into a pane outside the origin context requires an explicit cross-context capability that the user grants visibly and can revoke.

Every pane-addressed action takes the origin context as a parameter and resolves the target within it. Cross-context reach is not a filter applied to a global result; the global lookup is not the default path. A grant issued in one context never satisfies a request from another, and workspace-global grants — a grant record with no workspace binding — are not available to the Assistant.

### Filesystem authority

Filesystem authority is a set of explicitly granted capability roots. The context root is the default root proposed in a permission request, not a root the Assistant may use without a decision. There is no implicit global root; installed-plugin directories are a normal grantable root like any other.

Containment is proven on the canonical path, with symlinks not followed, for existing paths and for not-yet-existing descendants alike. Lexical prefix comparison is never a boundary. The window between checking a path and using it is closed by carrying the resolved handle or path forward from the authorization, so a replacement race cannot swap the target underneath an approved operation. Directory walks do not traverse symlinks. Bounded size, line, match, and depth limits stay in force; they are resource protection, not authority.

### Process execution

The process surface has distinct, permanently separated planes:

**The human terminal** is a PTY a person is watching. Injection into it is a human affordance. It stays context-scoped and bound to the origin pane's own linked terminal, it stays echoed so the human sees what was sent, and it is never a data channel between the Assistant and anything else.

**The command worker** is how the Assistant runs project work. It is a non-visible execution surface with a typed contract: an argv vector rather than a shell string, an explicit working directory drawn from an approved root, an explicitly constructed environment rather than an inherited one, structured streaming stdout and stderr, cancellation, timeouts, process-group isolation with process-tree cleanup, exit status, and background-job identity that survives the turn that started it.

Grants bind the exact command shape — program plus normalized arguments plus working directory. There is no persistent grant for arbitrary shell execution; a request whose program or arguments differ from the grant is a new decision. Commands in destructive classes always ask, regardless of posture and regardless of any existing grant. The existing narrow build path is subsumed by this worker rather than widened in place, and its residual escalation closes because the worker's sandbox applies to the interpreter it spawns.

**The Pi Assistant's tool modes are an owner-ruled departure from the grant rule (stint 2120).** Until the command worker exists, the Assistant runs Pi, whose bash is not sandboxed. A person may choose, per context, a standing allow for Pi's own tool calls: **Ask** (every call asks), **Trust this context** (calls run unprompted unless a file tool names a path outside the context root), or **Full auto** (no Pi tool call asks). The choice is offered once on the first open in a context, shown and changed in the Assistant pane, and kept in the profile's workspace state, never in the repository. The default for a context with no choice is the global `[permissions] assistant_mode`. Trust this context is a relevance boundary, not a security one: a trusted shell command can reach anything the user can. The modes answer only Pi's own tool prompts; host consents (secrets, cross-context access, plugin permissions) still ask in every mode, Full auto included. No destructive-class classifier exists yet, so neither relaxed mode keeps a destructive-class prompt; that always-ask rule belongs to the command worker.

The worker's policy binds the whole process tree. A child process, a shell startup file, an inherited descriptor, or a background job cannot exceed the filesystem and network policy of the worker that spawned it.

### Workspace secrets

A secret is an environment capability, never model context. A grant binds the canonical secret name, destination command shape, working directory, workspace, actor, and duration; none may be omitted.

Values are resolved at process-construction time and injected directly into the child's environment. They never enter a prompt, a transcript, a tool result, a command preview, an audit record, or an error message. The audit trail records that a named secret was injected into a named command; it records nothing about the value. A worker receives only the names explicitly injected for that invocation, not the host's ambient environment.

Because injected values live in a running process's environment, terminal-read and command-output paths are secret-adjacent surfaces and are not eligible for unprompted access. Redaction of known secret values on egress is a backstop for accidents, not the boundary.

### Connector trust

A plugin's declared schema, description, and mutability claim are model-facing hints. Host policy decides authority.

**Ruling: tool mutability is host policy, never a plugin connector's self-declared `read_only` bit.** The host independently establishes whether a tool mutates, from the capabilities the plugin actually holds and the adapter the call reaches. A connector's own `read_only` declaration is an untrusted input to that determination with strictly one direction of effect: it may *downgrade* trust — a plugin volunteering that its tool mutates is believed, because the claim is against the plugin's own interest — and it may never *upgrade* it. A `read_only: true` claim from a plugin whose held capabilities or target adapter indicate mutation is discarded, and the tool is treated as mutating. Where the host cannot establish the class, the tool is ask-gated; silence is never read as read-only.

This closes the current behavior in which `AssistantApp::gated_dispatcher` converts a plugin-asserted `read_only` flag into an automatic allow under an `Ask` decision, giving a plugin unprompted execution for a tool it merely claims is pure. That path is removed rather than narrowed: no unprompted-invocation decision may key on a value the plugin supplies.

A connector tool's effective risk class is assigned by the host from the capabilities the plugin actually holds and the adapter the call reaches. A plugin cannot lower its own risk class. A tool whose class the host cannot establish is ask-gated conservatively. There is no unprompted-invocation path whose key is a value the plugin supplies.

Connector grants bind to the plugin's package identity together with the connector and tool id, and to the resource the call names. Two plugins exposing the same tool name are different grants. Reinstalling under a different package identity does not inherit the previous grant.

### Model context

A model request carries only what the current context needs and what the user has authorized. Unrelated panes' metadata and contents are absent from the request — not truncated, not summarized, absent. Terminal scrollback and plugin state reach the model only through an intentional tool call whose authorization the user can see and revoke.

Project instructions — the root and nested `AGENTS.md` files, compatible `CLAUDE.md` imports, explicitly granted additional roots, and path-scoped rules — are model context and never authority. An instruction file cannot grant a capability, widen a root, pre-approve a command, or alter a grant. It is attacker-reachable text like any other repository content.

### Turn input

One ordered content-block envelope serves every entrypoint: the pane composer, Quick Note, Notes panes, plugin connectors, tests, and headless clients.

The authority rule for that envelope: an attachment reference is a claim, never a capability. A path in note Markdown, a screenshot reference, or a client-supplied filename is resolved canonically and then authorized as an exact-file request through the reference monitor. Resolution is relative to the source note or the declaring pane. Nothing scans the surrounding directory for related files. A remote URL is never fetched implicitly; it requires an approved network action first. A rejected attachment fails visibly and never reaches the provider.

### Migration and revocation

Existing persisted grants were recorded under identity fields that this design no longer accepts as sufficient — workspace-and-tool-name breadth, no resource, no arguments. They cannot be mechanically widened into the new shape, because the user never approved the resource the new shape would have to invent.

Existing broad grants are therefore invalidated rather than translated. The next matching request asks again, in the new narrow form, with the UI showing what previously would have been covered. Session-scoped state does not survive the transition. Revocation removes the grant and terminates authority derived from it: an in-flight worker holding a revoked secret or root is cancelled rather than allowed to finish.

The permission surface shows the Assistant's actual holdings, enumerated per actor, resource, and duration. Nothing the Assistant holds is invisible to that surface — the built-in bypass is removed, and built-in status becomes a default-posture input rather than an enforcement shortcut.

## Runtime Boundary Decision

**Decision: keep the model and tool loop in-process behind a mandatory host reference monitor, and put an OS-sandboxed helper-process boundary around execution workers — the command worker first. Wasmtime is rejected for this role.**

The reasoning starts from where the authority actually lives. The model and tool loop holds none. It parses provider responses, decides which typed action to propose, and formats results. Every dangerous thing happens in an adapter behind the monitor. Sandboxing the loop constrains a component whose only power is to ask, at the cost of putting an IPC boundary through the middle of the Assistant's hottest path — streaming deltas, permission round-trips, and pane state.

That cost is not neutral for security. Marshalling the loop out of process means encoding every authorization request as a wire message, and the resulting serialization surface is a larger and more error-prone place for authority bugs than the monitor call it replaces. Defense in depth that adds attack surface at the boundary it is meant to protect is a bad trade.

The blast radius that genuinely needs bounding is execution: a project command, its interpreter, and its process tree, running attacker-influenced code from the repository. That is where an OS sandbox does real work, because the policy is legible — these roots, this network posture, this process group — and because the worker is already a separate process with a typed contract. On macOS this is a sandboxed child with an explicit profile; the same contract holds on other platforms with their native mechanism, which is why the boundary is specified as a process contract rather than as a macOS API.

**The macOS mechanism is seatbelt: `sandbox_init` with a custom profile, applied by the worker child to itself immediately before it execs the user's command.** The alternatives do not fit. App Sandbox entitlements are assigned to a whole signed bundle at launch, so they would constrain the Plexi host itself rather than one short-lived child, and they cannot vary per invocation — but the worker's policy is exactly per-invocation, since the granted roots and network posture come from the specific grant being exercised. Seatbelt is the only macOS interface that takes a policy at process start, applies it to that process and everything it spawns, and is irrevocable once entered, which is what makes the worker's child processes, shell startup files, and background descendants inherit the bound rather than escape it.

`sandbox_init` is formally deprecated API. That is accepted deliberately and with eyes open: it remains the mechanism Apple's own sandboxing is built on, it is what every current sandboxing tool on macOS uses in practice, and there is no supported replacement that offers per-process, per-invocation policy. The deprecation is a documentation status, not a removal, and the cost of the bet is bounded because the profile is a leaf detail behind an already-correct process contract — the worker's typed argv/roots/environment contract does not change if the enforcement primitive does.

**The migration path is the WASM-era runtime.** When the plugin runtime's WASM/WASI substrate matures to the point where it can host the user's real toolchain rather than only capability-shaped plugin code, the execution worker moves onto it and seatbelt drops out. That is the same substrate that already bounds third-party plugins, so the endgame collapses two sandbox mechanisms into one. It is explicitly not today's answer — the reasoning in the paragraph below still holds against WASI as it stands — but it is the direction the process contract is shaped to accommodate, which is why the boundary is specified as a process contract and not as a seatbelt profile.

Wasmtime is the wrong tool here specifically. It is excellent for third-party plugin code, whose needs are expressible as a small capability set. The Assistant's execution worker exists to run the user's real toolchain — compilers, package managers, test runners, git — as native processes with filesystem and network access. Putting that behind WASI means granting back essentially everything the sandbox would have withheld, producing the appearance of containment without the substance, at a very high implementation cost. Reusing the plugin runtime here would also blur a boundary the product depends on staying sharp: third-party plugins are sandboxed; the first-party Assistant is *authorized*. Those are different mechanisms answering different questions.

Host UI and authorization ownership stay in Plexi in all cases. The monitor never moves out of the host, and a worker never renders a permission prompt or evaluates a grant. A worker can only execute what it was handed.

This decision is scoped to defense in depth for the model and tool loop. It does not reopen the third-party plugin sandbox, and it does not propose sandboxing the Plexi desktop host.

## Required Security Proof

Each property is a testable claim, not a checklist item. Implementation is not complete while any of them is unproven.

- A pane in one context cannot enumerate, read, focus, close, or inject into a pane in another context without an explicit cross-context grant.
- A grant issued for one context, pane, path, command, connector, or actor does not satisfy a request naming a different one.
- File read, write, and edit cannot escape a granted root through `..`, an absolute path, a symlink, a replacement race, or a not-yet-existing descendant.
- A grant for one command does not authorize the same program with different arguments, a different program, or a different working directory.
- A worker sees only the secret names explicitly injected for that invocation, and no secret value appears in any model request, transcript, tool result, command preview, or audit record.
- A worker's child processes, shell startup files, inherited environment, and background descendants cannot exceed the worker's filesystem and network policy.
- A connector's self-declared mutability cannot produce an unprompted call that host policy would otherwise ask about.
- A remote-provider request contains no metadata or content from panes outside the current context and outside the authorized attachment set.
- A pane client and a headless client submitting the same envelope produce identical authorized provider content blocks, and a denied or invalid attachment never reaches the provider.
- A note handoff reads only the chosen assets after canonical resolution; relative traversal, unrelated assets in the same collection, oversized files, unsupported media, and unapproved remote URLs are all rejected visibly.
- Every deny, ask, allow, use, and revoke is attributable to the exact actor, resource, and arguments, and risk-bearing actions record outcome as well as intent.
- The permission surface enumerates every authority the Assistant holds, and revoking one terminates work already running under it.

## Implementation Decomposition

Implementation is split so that each piece is independently testable and lands behind the reference monitor rather than beside it. The ordering below is a dependency order, not a schedule, and the stint tasks that carry it are created separately.

**The reference monitor comes first and alone.** Widening `PermissionRequest` to carry resource identity, arguments, and origin; making grant matching compare every identity field; binding session approval to the same fields; adding argument fingerprinting; removing the built-in enforcement bypass; and invalidating the old broad grants. Nothing else in this list is safe to build before it, because everything else expresses its authority in its vocabulary. It is provable entirely through host tests on grant matching and evaluation, with no new capability attached.

**Context isolation of the pane and terminal surface** follows immediately, since it is the largest live gap and depends only on the monitor. Origin-context parameters on every pane-addressed action, the explicit cross-context capability, and removal of the unconditional global plugins root. Proof is harness tests asserting that a second context's panes are invisible and unreachable.

**File tool completion** brings the read, write, edit, grep, and list surface fully under canonical, no-follow, race-resistant resolution against granted roots, with roots as first-class grantable resources.

**The command worker** is the largest single piece: argv contract, working-directory roots, constructed environment, streaming output, cancellation, timeouts, process-group cleanup, background job identity, exact-command grants, and the destructive-class always-ask policy. It subsumes the existing narrow build path rather than widening it.

**The sandbox profile for the worker** is deliberately a separate follow-on. The worker's typed contract is valuable and testable on its own, and the OS sandbox profile is a platform-specific layer applied to an already-correct process boundary. Splitting them keeps a platform detail from blocking the authority work. On macOS that layer is the seatbelt profile described in the runtime boundary decision — generated per invocation from the grant being exercised, applied via `sandbox_init` in the child before exec.

**Workspace-secret environment injection** depends on the worker, since a secret's destination is a command. Fully bound grants, injection at process construction, and egress redaction as a backstop.

**Project-instruction loading** is independent of the worker and can land in parallel: root and nested `AGENTS.md`, compatible `CLAUDE.md` imports, explicit additional roots, path-scoped rules, and the invariant that none of it can widen authority.

**Connector trust policy** is likewise independent: host-assigned risk classes, package-identity-bound grants, and removal of the self-asserted unprompted path.

**Edit checkpoints and background jobs** build on the file surface and the worker respectively, and each is testable against its own substrate.

**The shared turn-input envelope** unifies the pane and headless entrypoints, after which **Quick Note and Notes image handoff** and **provider multimodal dispatch** land on top of it as separate, separately-provable pieces.

**The installed-host general-project parity gate** is last and is a gate, not a feature: on a real installed build, in a non-Plexi repository, inspect, edit, build, test, use a workspace-scoped secret without disclosing it, recover from one failed command, and produce an auditable final diff.

## Decisions Needing Sign-Off

Everything above is decided. The decisions below are provisional and are worth explicit human confirmation, because each trades user friction or migration pain for containment and the right balance is a product judgment.

**Invalidating existing broad grants rather than translating them.** This is the correct security answer — a grant the user gave under "this tool, this workspace" was never consent to a specific resource — but it means every existing Assistant user re-approves their common actions once. The alternative, a one-time migration prompt that lets a user re-issue the old grants in narrow form, is friendlier and weaker.

**Destructive-command classes always ask, with no grant able to suppress the prompt.** This is a deliberate hole in the grant model: it makes some approvals unrepeatable by design. A user running a destructive command in a loop will feel it. The judgment call is whether the classifier's scope is drawn tightly enough that this is rare.

**Terminal reads lose unprompted access.** Making terminal scrollback ask-gated is correct because injected secrets live in that environment, but it changes the feel of the Assistant noticeably — reading a terminal is currently free and frequent. A narrower alternative is unprompted reads only for terminals in the origin context that hold no injected secrets, which preserves most of the convenience and is meaningfully harder to reason about.
