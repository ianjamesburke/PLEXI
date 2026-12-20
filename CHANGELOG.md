# Changelog

Newest releases appear first.
## [0.7.0] — 2026-12-20

### Changes
- Distinguish idle AppKit waits from stalled UI frames (#3652)
- fix(commands): run saved Plexi steps from the palette and key bindings (#3651)
- Keep queued approvals out of terminal input and bind plugin requests to running code (#3649)
- Simplify host navigation, context rows, and pane focus (#3648)
- Move Assistant Tool calls into the shared pane header (#3643)
- Resume pane sends and subscriptions from the Attention Queue (#3647)
- Follow agent work, decisions and handoffs in a context plugin (#3646)
- Reload the open image when its file changes (#3642)
- feat(voice): speak the successful talk reply on the invoking channel (#3641)
- fix(palette): a failed or panicking file walk says why and retries (#3638)
- fix(config): CLI init refuses a symlinked profile (#3635)
- fix(notes): CLI capture never overwrites an existing note (#3634)
- fix(profile): refusals name a reset only when it helps and warn before discarding data (#3632)
- fix(explorer): paste and duplicate refuse a folder outside the context root (#3631)
- perf(terminal): cursor capture reads only the rows it returns (#3630)
- security(permissions): an approval request lives as long as its caller (#3628)
- security(permissions): delete the invisible approval keyboard mode (#3627)
- security(plugins): the Permissions role is verified, not named (1279 A3b) (#3626)
- security(plugins): the runtime executes the captured image (1279 A3) (#3625)
- security(plugins): grant rows bind to the package (1279 A2b) (#3624)
- fix(attention): the queue shows only what needs Ian (#3623)
- fix(terminal): tail capture reads only the rows it returns (#3622)
- fix(agent): agent results are write-once per turn (#3614)
- feat(agent): children are tabs of the parent's tile; delete the per-parent child context (#3621)
- fix(agent): a parent hears when a child fails, stalls or exits unreported (#3619)
- fix(cli): list profile in help groups and ownership shards (alpha red after #3616) (#3620)
- feat(agent): a parent's status rolls up its live children (#3618)
- feat(host): one profile format version, older profiles refuse with a named reset (#3616)
- fix(agent): a child's agent ask reaches its live parent (#3612)
- fix(assistant): Pi's bash reaches this channel and its pane send is brokered as the Assistant (#3607)
- fix(assistant): Pi approval asks answer by keyboard, Enter allows, X denies (#3606)
- Assistant tool modes: Ask, Trust this context, Full auto, chosen per context in the pane (#3578)
- Permission modal kit pieces, not wired (#3598)
- feat(permissions): every ask carries typed scopes and offered lifetimes (#3579)
- feat(assistant): Pi tool calls show collapsible traces with input and output (#3593)
- fix(assistant): the Assistant opens beside the pane, not in its own tab (#3609)
- fix(explorer): New File and New Folder refuse outside the context root, as Open does (#3592)
- A closing or pushed parent re-homes its agent children behind a portal (#3583)
- fix(attention): a queue row with no way to answer it can always be dismissed (#3610)
- fix(attention): the queue list scrolls and a dismiss selects the next row (#3608)
- fix(broker): event publishing through the monitor, one guest publish path (#3605)
- feat(permissions): native WASM checks the live broker at each use; permissions.toml retired unread (#3604)
- fix(distribution): a host holds its own package from startup; a build the receipt no longer names is refused by name (#3600)
- security(seal): credentials bound to destinations; account token only to plexiapp.com, keyed requests never follow a redirect (#3602)
- fix(worktree): pane new --worktree -lead reaches the host's reason; reclaim removes empty parent folders (#3601)
- fix(secrets): OPENROUTER_API_KEY is the only name for the OpenRouter secret, clean cut (#3599)
- feat(agent): agents in a Plexi pane get a session-start primer; plexi skill show prints the binary's skill (#3595)
- security(seal): terminal-env inject allowlist sealed in host policy; secret grant resource = keychain account (#3596)
- fix(assistant): the context wall leaves the Assistant's Pi to its consent gate, so a granted cross-context read succeeds (#3597)
- fix(cli): skill and hook installers honor CLAUDE_CONFIG_DIR, CODEX_HOME and PI_CODING_AGENT_DIR (#3591)
- fix(routine): edits refuse a channel folder that links out of the workspace (#3590)
- security(seal): experiments live in host-sealed policy (#3586)
- pane state, capture and status stop at the context wall; a pane still reads its descendants (#3587)
- fix(socket): ack and warn only where the client waits for peer identity (#3588)
- fix(log): RollingFile writes each whole line in one write call so concurrent processes do not split lines (#3589)
- feat(ai): the Assistant and plugin AI accept a keyless openai-compatible endpoint (#3585)
- stint 2148: merge-pr checks non-test host (#3584)
- Enter on an unavailable picker row shows the row's reason as a notice (#3582)
## [0.6.13] — 2026-12-09

### Changes
- fix(assistant): code blocks and the input box read cleanly in light themes (#3580)
- Palette rows for an off experiment show the CLI's enable command (#3577)
- fix(input): host key replies once a UI pass takes it; expired keys never run late (#3576)
- fix(agents): Plexi's own unmodified seeded default agent is replaced with the current seed (#3575)
- fix(agents): agent definitions that fail to load are shown with the fix (#3573)
- fix(theme): code_bg follows the theme's terminal surface so the permission ask body is readable in light themes (#3571)
- feat(plugins): a plugin pane waiting on an approval says so, and pane state reports the request (#3565)
- plexi config edit from a pane opens config.toml in Plexi's text editor (#3559)
- Search fields and QuickNote keep keys typed in the frame they gain focus (#3558)
- Assistant bubble sizes to rendered markdown, not its source, so code replies stop wrapping per character (#3557)
- The Pi Assistant stays in its own context; crossing asks visibly and can be revoked (#3545)
- fix(secrets): each channel keeps its own Keychain service; store reads return Result (#3552)
- fix(agent): Pi agent with no model launches on its [agents.<name>] entry (#3572)
- fix(doctor): check the OpenRouter key names-only through the host status, so doctor files no Needs-you approval (#3569)
- fix(views): closing a split or tab view logs one view_closed (#3568)
- fix(doctor): bounded OpenRouter key wait, per-check progress (#3567)
- fix(install): bundled plugin extract leaves out a checkout's venv, so its interpreter no longer lands 0644 and fails with EACCES (#3562)
- Plugin install and check say when a capability's experiment is off; gate hints name the invoking CLI (#3561)
- fix(agents): launched Claude state hooks run the global install's shared script (#3560)
- fix(build): pi_proxy imports KeySource only where the test helper uses it
- fix(input): a hidden window runs ui while injected input is queued, so agents can drive a covered host (#3556)
- agent_children experiment: agents spawned from a pane become its children (#3554)
- A key OpenRouter refuses names the stored secret, not api_key_missing (#3555)
- Unknown --agent name gets a paste-ready [agents.<name>] entry (#3553)
- Retire plexi note open: notes are files, open them with plexi open (#3551)
- fix(secrets): keychain refusal is its own non-retryable error, never api_key_missing (#3550)
- feat(scratchpad): Cmd+Shift+Space opens a split right of the focused pane; built-in views get [views.<id>] placement (#3548)
- One [agents] table of named entries plus default (#3549)
- Any Pi in a Plexi pane loads pi-plexi through a global loader (#3546)
- feat(cli): plexi pane move into an existing direct child context (#3547)
- fix(focus): editor keeps keys typed in the frame it gains focus (#3543)
- Assistant runs on Pi over RPC (first slice) (#3537)
- security(seal): audit revokes first, never give a revoke back on reload (#3544)
- fix(agent): create and spawn take the workspace from the calling pane's context (#3542)
- fix(plugins): taken-id refusals say how to run a checkout under a dev id (#3540)
- security(seal): drop folder seed, retry sync, reconcile commit, audit revoke (#3539)
- security(seal): bind permission files to profile record (#3538)
- security(seal): refuse standing profiles from Cargo output (#3536)
- security(plugins): refuse conflicting IDs at live admission (#3534)
## [0.6.12] — 2026-12-06

### Changes
- feat(pi): load bundled pi-plexi into Plexi-launched Pi (#3528)
- fix(permissions): key the list view's Reload so the poll cannot stale its ref (#3535)
- Plain open in a pane routes to plexi open (#3531)
- feat(broker): read-only permission monitor queries (#3532)
- security(plugins): record versioned package image receipts (1279 A1) (#3529)
- fix(host): refuse guest file access to .git and Plexi folders, and writes through dangling links (#3533)
- plexi open falls back to the macOS default app; launch types refused (#3526)
- fix(sdk): make the SDK type check pass (#3527)
## [0.6.11] — 2026-12-05

### Changes
- Login-shell env as data: probe off the main thread, seeding sees the login PATH (#3525)
- Open Needs-you choice questions in place from queue Enter and row clicks (#3524)
- perf(launch): run the stray-bundle scan off the UI thread (#3523)
## [0.6.10] — 2026-12-05

### Changes
- fix(agents): refresh stale Claude hook files on startup (#3520)
- Keep Needs-you queue actions attached to the selected row ID (#3522)
- fix(agents): add New chat to the command palette. Reuse the named-agent archive and launch flow, focus the fresh pane after closing the old chat, and show the palette route in sealed-chat notices. Cover the sealed resume and unsealed replacement with HostHarness. (#3521)
- Use launch checkout metadata in the quit regression (#3519)
- Decision overlay answers an agent question without moving focus (#3517)
- fix(attention): withdraw agent questions on exit (#3518)
- Fix plugin_check fixtures for typed UI node kinds; select cli::plugin_check on wasm_python.rs changes (#3516)
- Reject unread keys in Python plugin UI nodes (#3513)
- fix(merge-pr): compile alpha host test targets after squash (#3515)
- Delete the folder secrets experiment (#3514)
- Add just test-changed: run exactly what the selector prints (#3512)
- Seed Cargo debug targets when wtp add creates a worktree (#3511)
- Fix docs-only selection for generated OUT_DIR includes. Resolve the plugin guide's Markdown input from the matching build-script function's Cargo declarations, require the gate when resolution fails, and use verified docs-only paths in the selector selftest. (#3510)
- fix: embedded changelog no longer quotes a test hook name, which failed release builds (#3509)
## [0.6.9] — 2026-12-05

### Changes
- Installer prunes old install generations after activation (#3507)
- Host seal creates a missing KEYCHAIN_PATH keychain (#3508)
- Plugin outline primitives: selected buttons, Markdown, list badges, nested folding lists, ViewRoot detail (#3503)
- fix(todo): repair duplicate ids, keep unknown item keys, assistant tools by id
- feat(plugin-state)!: JSON-only plugin state in plugin_states; Todo rows keyed by id (#3500)
- Alpha green: stale SDK and Actions order tests, SearchBar layout gate (#3502)
- feat(palette): palette command feedback (#3495)
- Six small v1 fixes: To-do opens beside, one ack reply, routine symlinks, dead notification state, SDK docs wrap, flaky submit test (#3501)
- fix(merge-pr): close stints before lane cleanup; failed cleanup reports, never strands closeout
- Agents palette: preview shows output, search matches what agents printed (#3499)
- feat(sdk): multiline TextInput on both runtimes (#3498)
- feat(explorer): Cmd+F filters this folder, a second Cmd+F searches subfolders and contents (#3496)
- feat(plugin-state): native WASM state goes through the shared state service (#3497)
- fix(editor): saving through a symlink writes the target and keeps the link (#3493)
- fix(quit): Cmd+Q confirms with three presses before asking about unsaved files (#3494)
- fix(test): wait for the Explorer to land on the parent folder before searching
## [0.6.8] — 2026-12-03

### Changes
- feat(explorer): Explorer overhaul (#3485)
- fix(run): saved-command steps starting with open, close or focus run again
- Palette-launched commands report every step's real result and show failures in one place (#3492)
- fix(release): register pip and glyph draw sites, shrink deliver_file_open's arguments
## [0.6.7] — 2026-12-02

### Changes
- feat(palette): saved commands collect arguments in inline fields (#3488)
- TOML syntax color in the preview and editor (#3491)
- Syntax color in the palette file preview (#3484)
- plexi open on a missing file offers to create it (#3489)
- fix(attention): a person-opened decision overlay is armed at once (#3490)
- Sidebar pane pips jump to their pane (#3487)
- fix(attention): a main prompt ends a stopped subagent's permission prompt (#3486)
- fix(ui): scope icon padding in the search field (#3483)
## [0.6.6] — 2026-12-02

### Changes
- Palette visual improvements (#3482)
- fix(guide): a release binary carries no test-hook name from AUTHORING.md (#3481)
- fix(agents): every surface shows an agent waiting on the person, and never a working agent as completed (#3477)
- feat(secrets): workspace init --new-id, approved-folder list with remove (#3469)
- fix(plugins): a refusal during a plugin reload leaves the strip when the reload ends (follow-up to stint 1900) (#3480)
- feat(cli): plugin guide carries the authoring guide in the installed CLI (#3479)
- feat(agents): plugin-builder names Sonnet 5.5; its persona says how a plugin calls AI (follow-up to stint 1906) (#3478)
- feat(plugins): a plugin survives an ordinary exception in update or view (#3476)
- feat(plugins): Python plugins call AI through the broker, behind plugin_ai (#3475)
- feat(file-browser): typed letters filter; view preferences are remembered (#3470)
- feat(agents): agent create takes --can-call and --can-handoff; the worker contract names pane messaging (#3472)
- feat(agents): built-in plugin-builder agent (#3473)
- fix(ai): plugin AI spend is held before dispatch and fails closed on the ledger (#3471)
- fix(input): injected input opens nothing the person owns (#3468)
- fix(file-browser): refuse a new file with a taken name; plugin check command line (#3467)
- fix(attention): an agent's own question outlives its state reports; Cmd+I dismisses one with no choices (#3461)
- fix(logging): trace a pane's missing requester once per change (#3466)
- fix(agents): a restored agent keeps its persona, flags and sandbox (#3465)
- fix(sdk): refuse one state key in both SetState and PersistState (#3464)
- feat(plugins): host-owned plugin failure strip and toast (#3444)
- fix(host): a host started from a pane takes only the launch allowlist (#3462)
- fix(agents): a launch from the host UI takes its authority from who acted (#3463)
- fix(secrets): a folder uses a workspace's saved secrets only after you approve it (#3458)
- feat(sdk): keyed SelectList and ListItem with host-owned selection (#3443)
- fix(minimap): make the floating minimap opt-in per context (#3437)
- feat(permissions): a Python connection holds one admission, committed at every send and MCP line (#3455)
- feat(permissions): Python pane commands and log reads admit live at each use (#3454)
- feat(permissions): Python file reads and picks admit live at each use (#3453)
- fix(broker): stage grant saves so a failed save never widens live authority (#3451)
- feat(plugin-state): one revision-checked state service for Python and CLI (#3438)
- fix(secrets): terminal secrets come only from the owning context (#3447)
- fix(broker): permits for plugin dispatch, reply and event emission (#3442)
- feat(sdk): add ViewRoot and named actions (#3441)
- fix(broker): capture pane scope revision at socket admission (#3439)
- feat(commands): plugin manifest commands in Cmd+P while their view is open (#3397)
- feat(commands): register scoped app launches and saved commands (#3373)
- security(secrets): complete host custody for secret inventory (#3370)
- fix(release): stop publishing alpha archives (#3436)
- fix(release): each changelog section lists only its own changes (#3419)
- fix(palette): Files stop shows indexing and truncation, and bounds its cache and walker (#3427)
- fix(cli): pane new --agent asks the named host from outside a pane (#3424)
- fix(cli): pane wait and pane events refuse a caller outside every pane with a clear error (#3417)
- fix(broker): audit an allow before the grant exists (#3433)
- fix(config): hot reload rejects shortcut collisions across global and workspace (#3430)
- fix(cli): experiments hint prints commands that run as written (#3431)
- fix(host): a cancelled restart ends its detached coordinator (#3428)
- fix(config): config check reports shortcut collisions across global and workspace (#3426)
- check-roadmap: active-vs-planned, published-but-unshipped, unlinked tagged stints; runs after merge-pr (#3425)
- Move Explorer and CLI file preparation to workers and apply results in host logic (#3378)
- fix(palette): usage picks survive a late load, a quit and another channel (#3422)
- fix(panes): a killed but unreaped shell reads as not alive (#3421)
- fix(balls): make the visible edges meet on collision
- fix(agents): a resumed named agent keeps the model in its definition (#3418)
## [0.6.5] — 2026-11-29

### Changes
- fix(agents): an agent that exits without agent done has no result (#3416)
- fix(agents): waits end with their pane, unknown panes are refused, late results are kept (#3415)
- fix(cli): waits end when the host closes, name both builds and use one exit code rule (#3414)
- Retire the apps-to-plugins migration (#3413)
- security(release): stable signing and publishing wait for approval (#3411)
## [0.6.4] — 2026-11-28

### Changes
- Picker scope icons inside the search box (#3409)
- feat(release): just bump pushes the release commit to alpha (#3408)
- Quit state is one enum and one route (#3398)
## [0.6.3] — 2026-11-28

### Changes
- Refresh plugin scaffold metadata and MCP bridge launch guidance (#3390)
- Match PluginHarness init and text input to the host (#3392)
- Fix row placement inside right-aligned columns (#3386)
- Restore macOS default-app wording in File Explorer (#3394)
- fix(overlays): show the configured quit shortcut in the quit toast (#3376)
- fix(explorer): clear stale Shift+Down open warning (#3372)
- fix(build): verify pushed PR head before install (#3389)
- fix(release): Tab check types into the person's terminal (#3406)
- fix(update): a channel only installs its own releases; alpha never self-updates (#3399)
- fix(dialog): ignore activation keys just after window refocus (#3396)
- Reap never removes dirty or commitless worktrees (#3395)
- Fix plugin article copy and cover Needs You help (#3393)
- Reject recursive plexi run steps (#3391)
- Resolve Python plugin reload targets across all host windows (#3387)
- fix(tools): resolve config-doc inputs at runtime (#3385)
- fix(host): forward launches once the starting host answers (#3384)
- fix(plugin-check): run the type gate from the plugin venv interpreter (#3382)
- Schedule pending Python admission summaries at their 60-second deadline (#3381)
- Bound live Python trees to pending render frames (#3380)
- Reserve bundled view names independently of plugin discovery (#3375)
- fix(cli): prevent agent hook crashes when Plexi quits (#3371)
- fix(release): promote beta refuses when local alpha has unpushed commits and says what it promoted
## [0.6.2] — 2026-11-26

### Changes
- fix(distribution): stop bundling the Chess Opponent agent (#3368)
- fix(notes): preserve edit and paste order in Quick Note (#3367)
- fix(palette): validate Assign shortcut on its activating pass (#3363)
- fix(palette): validate a file open on its activating pass, keep its anchor after (#3362)
## [0.6.1] — 2026-11-25

### Changes
- perf(build): batch reviewed PRs into one candidate (merge queue, stint 1801) (#3361)
- feat(commands): share palette discovery and shortcut dispatch (#3348)
- feat(agents): bind named Claude chats to per-agent auto memory (#3346)
- fix(editor): refuse host stop with unsaved changes (#3347)
- fix(agents): require host evidence for agent ask (#3350)
- fix(agents): acknowledge ownerless run cancellation after restart (#3353)
- perf(build): seed fresh Codex worktrees from an APFS-cloned warm target (#3359)
- fix(broker): restore legacy audit markers and log decode failures (#3351)
- security(logs): redact Claude question answers from bridge traces (#3349)
## [0.6.0] — 2026-11-25

### Changes
- fix(agents): resumed Claude agents get the question-bridge hook settings (#3356)
- fix(explorer): refused opens keep the search and show a path-free reason (#3355)
- fix(quit): Cmd+Q keeps its normal confirmation after the unsaved-editor prompts (#3354)
- fix(quit): resume Cmd+Q after resolving unsaved editors (#3343)
- fix(agents): refuse agent ask from plain shells (#3344)
- fix(explorer): reserve overlapping shortcuts for the host (#3342)
- fix(palette): Files ranks shallow exact matches first and honours git ignores (#3341)
- feat(agents): bridge Claude questions through Needs You (#3340)
- fix(broker): each pane lifetime is its own principal (#3334)
- security(secrets): ai/doctor store reads and the pane scope check go through the host (#3333)
- feat(dashboard): list, open and follow commit against a broker permit (#3331)
- fix(config): delete stray doc comment left by #3315 (#3332)
- security(secrets): folder secret exec and plexi run go through one host bundle admission (#3328)
- feat(palette): Agents stop, shared Actions step, Reset ranking (#3315)
- fix(secrets): an approved read for a disconnected client never touches the store (#3327)
- fix(broker): seal state first, ask audited before decidable (#3325)
- security(secrets): folder read, set and rm go through the host (#3324)
- fix(permissions): refuse once for a stored secret denial (#3323)
- security(secrets): get, set and delete go through the host (#3319)
- fix(python): guest teardown has a deadline and interrupts a stuck guest (#3322)
- security(seal): profile root from the account database; delete needs-you legacy key (#3320)
- security(root): a context root changes only under a broker permit (#3318)
- security(seal): trust anchors slice 1 (#3317)
- fix(cli): one typed reply decoder for every waiter (#3314)
- fix(needs-you): an agent's question is bound to the pane incarnation that asked it (#3312)
- fix(testing): first-frame wait follows guest startup progress; scene_suite prints per-scene time (#3313)
- security(broker): permit core, secret release and event delivery (#3306)
- security(plugins): a live pane carries its verified owner (#3309)
- feat(palette): Files stop with usage ranking and text and image preview (#3308)
- fix(release): keychain continuity seeds its question from inside the pane (#3311)
- fix(dialogs): destructive actions wait out the arm delay; an early press is told to wait (#3303)
- fix(socket): an outside process may pane send again, attributed (#3304)
- security(plugins): third-party installs off, host-enforced (#3298)
- feat(palette): picker core, Cmd+P Commands stop on one reducer (#3265)
- security(socket): one typed caller at the socket boundary (#3290)
- fix(ui): guard tests follow the per-surface UI test layout (#3301)
- fix(quit): Dock Quit, quit Apple events, logout and shutdown ask about unsaved work like Cmd+Q (#3296)
- feat(agents): each named agent gets a memory folder; agent new-chat archives the current chat (#3299)
- fix(agents): soft grant expiry keeps the user's AGENT.md and settings.toml (#3295)
- fix(ui): ListRow meta text lays out through text::elided_galley, clearing the layout guard (#3294)
- feat(notes): picker rows show how long ago each note changed (#3262)
- fix(ui): update status is a kit StatusPanel; actions never collapse or wrap (#3263)
- fix(update): resolve releases without the paginated GitHub list; retry 5xx (#3292)
- fix(assistant): event tools take exact stream names; '*' is refused before any prompt (#3291)
- perf(resize): one terminal reflow per frame during a window drag; log each resize gesture (#3280)
- fix(ui): darken the default accent to #8755f5 so white on-accent text reaches 4.5:1; one on-fill text rule (#3282)
- fix(cli-tests): one env guard owns PLEXI_SOCKET, PLEXI_PANE_ID and PLEXI_CONTEXT_ROOT (#3287)
- fix(pipes): directed pipes are host-issued connections; relaunch, close and context moves retire them (#3278)
- feat(merge-pr): Stint-partial PR marker releases a stint instead of closing it (#3286)
- fix(context): spawn and state queries into subcontexts answer ancestry from the router (#3284)
- fix(spawn): linked terminals and routines get no secrets; SDK terminals take credentials only from their validated destination (#3277)
- feat(cli): plexi open <path> opens a file through one file.open operation (#3275)
- fix(python): relaunch drops commands the old guest left queued (#3276)
- feat(launch): admit spawn_pane and agent call once into a launch plan (#3258)
- fix(cli): skill drafts read trace records as grammar-named templates (#3272)
- fix(profile): new CLI never migrates under a live old host (#3264)
- fix(trace): host keeps no caller-supplied session, time or plugin-check args (#3273)
- fix(terminal): closing a pane ends its whole process tree (#3266)
- fix(host): host commands address the --profile host, not the default (#3267)
- feat(cli): one front end; argv yields one outcome (#3269)
- fix(terminal): a closed pane frees its Term and event thread (#3261)
- fix(host): pane spawn no longer waits on rayon's global pool (#3250)
- fix(secrets): secret rm reports the Keychain delete outcome; no existence check (#3257)
- fix(broker): a Once grant is never read back from disk (#3255)
- fix(broker): approval authority is session memory; restore retires every authority ask (#3254)
- fix(pane-ops): a node click is one activation, refused when its node changed (#3245)
- feat(wit)!: list and table rows are self-describing nodes (#3251)
- fix(build-cache): a shared slot never serves an artifact compiled from another tree's sources (#3249)
- Guard: a dialog that draws its own buttons fails a structural test (#3243)
- fix(host): host-loop helpers run on bounded::Helper (#3248)
- fix(cli): inject home and install state into setup; palette play test passes its invoker pane (#3247)
- fix(cli): run installer and CLI helper subprocesses through one bounded runner (#3244)
- fix(commands): host shell steps run off App::logic (#3246)
- fix(file-browser): Move to Trash and Rename use the shared dialog kit (#3229)
- Notes picker: one most-recent pile, labelled by project (#3236)
- fix(workspace): closing a conjoined parent pane no longer breaks every save
- fix(ipc): fire-and-forget requests that use sender identity wait for the host's ack
- fix(cli-ops): a plugin runtime relaunch retires its open CLI-operation asks (#3241)
- fix(palette): keep agent panes findable by name when agent rows are off (#3240)
- feat(permissions): Python plugins ask for net.http, fs.write and ai.query in their pane (#3228)
## [0.5.3] — 2026-11-18

### Changes
- fix(context): unpack a sole subcontext when its parent's last pane closes; drop dead strips (#3238)
- fix(config): bound the profile initialization lock wait (#3235)
- Plugin migration guest runs within memory and time limits; staging keeps directory times; CI drops uv (#3227)
- fix(attention): retire approvals when their requester pane or context disappears (#3233)
- fix(cli): read the host pid from host.lock instead of lsof (#3232)
- Keychain access dialog on the shared dialog kit (#3230)
- fix(install): defer the new host while an older one runs (#3225)
## [0.5.2] — 2026-11-17

### Changes
## [0.5.1] — 2026-11-16

### Changes
- Installing 0.5 over a running 0.4 host no longer fails on a re-seeded apps/ (#3219)
- Remove ten manifest keys that parsed and did nothing (#3132)
- Permissions actions target the entry the user saw (#3218)
## [0.5.0] — 2026-11-12

### Changes
- security(custody): only the host process reads the seal key or writes sealed state; install and CLI commands file requests (#3072)
- fix(permissions): a socket caller with no pane identity is not human (#3067)
- fix(permissions): remove the raw socket SetPermission route (#3064)
- feat(website): overhaul site and docs for plugins and views (#3081)
- feat(render): rows hand out width to grow children; Row and Column justify (#3104)
- fix(sdk): containers accept Sequence[Component]; export CanvasCommand; type the scaffold view (#3102)
- fix(render): columns share space between grow spacers; rows align and wrap (#3100)
- fix(plugin-check): layout findings, per-scope headless seeds, honest seeded probe (#3096)
- fix(plugin): lead plugin errors with the plugin's own exception (#3090)
- Gauntlet fixes D: minimal plugin scaffold, login-home walk stop, authoring guide gaps (#3093)
- fix(testing): docs-only skipped gate for aggregate batches (#3079)
- fix(pi-plexi): call plugin tools/call and view open instead of retired app namespace (#3074)
- fix(permissions): plugin guests cannot list or decide broker asks (#3062)
- fix(sdk): plugin state saves again after the rename; contract test for SDK/host message kinds (#3070)
- fix(plugins): failed plugin migration is logged, shown on GUI launch and names the fix (#3060)
- feat(plugins): complete schema-2 manifest contract (#3057)
- feat(plugins)!: rename apps to plugins and views, schema-2 manifests, core-only mode (0.5.0 checkpoint) (#3033)
## [0.4.6] — 2026-11-11

### Changes
- fix(release): align local and release gates (#3055)
- design(plugins): thin core plus core plugins on one capability API (#3024)
- fix(ui): share kit dropdown rows and popup dismissal (#3054)
- fix(editor): keyboard-driven unsaved changes dialog (#3050)
- fix(agent): clear idle hand-launched agent on exit (#3049)
- feat(palette): open changelog from search (#3046)
- fix(ui): use global_style in button test (alpha test build break) (#3052)
- fix(ui): type kit button transparent stroke literal as f32 (#3051)
- Stabilize button appearance and state geometry (#3041)
- feat(cli): pane state/status/wait/heartbeat default to the current pane (#3048)
- fix(restore): verify Claude session transcript exists before resuming (#3047)
## [0.4.5] — 2026-11-11

### Changes
- fix(ui): restore titlebar window gestures (#3044)
- Terminal content inset and top bar profile icon clipping (#3038)
- fix(workspace): reconcile stale focus before saving (#3042)
- fix(scheduler): gate routines on experiment (#3040)
- Settings: open global or repo config from the palette, with shadow notice (#3037)
- Fix text editor find/replace bar clipping and off-screen matches (#3035)
- fix: close changelog with Escape (#3039)
- One kit button: consolidate host, toast and plugin buttons (#3034)
- Palette scale and zoom commands must match their shortcuts (#3036)
## [0.4.4] — 2026-11-10

### Changes
- fix(release): verify self-signed Mac-only stable packages (#3027)
- fix(context): honor explicit targets and current root (#3031)
- fix(host): capture fresh UI without window presentation (#3029)
- fix(ui): readable default app text on resolved surfaces (#3030)
- fix(ui): toasts hug their content within the bound (#3028)
- feat(ui): enforce bounded host composition and readable chrome (#3026)
- perf(host): make shutdown durable, responsive and observable (#3023)
- fix(cli): isolate cross-channel pane identity (#3022)
- fix(panes): restore vertical boundary moves (#3020)
- fix(ui): separate pane focus and state chrome (#3021)
- fix(ui): fit the window title beside toolbar controls (#3019)
- fix(notes): move deleted notes to Trash with undo (#3015)
- fix(sdk): remap container child references (#3017)
- feat(ui): restore core minimap (#3018)
- fix(ui): restore attention queue card contrast (#3016)
- fix(theme): derive attention chrome colors (#3014)
- feat(terminal): minimum text contrast by default so app-chosen colors stay readable on every theme (#3012)
- fix(cli): gate agent mesh and enforce v1 command allowlist (#3011)
- feat(theme): ship Plexi Night, Dusk, Dawn and Day; Dusk becomes the default (#3010)
- fix(terminal): honor bracketed paste mode (2004) so large pastes into agents keep their content (#3009)
- feat(sdk): deliver pane focus and visibility events to Python apps (#3007)
- feat(apps): approved typed one-shot CLI operations (#3006)
- fix(descriptor): remove inert plexi_app and capabilities fields (#3005)
- fix(permissions): reject synthetic input in broker decision overlay (#3001)
- fix(attention): dismiss activated failed bars (#3002)
- fix(host): report screenshot timeout observations (#3003)
- fix(sdk): align shared style tokens (#3000)
- fix(workflow): stabilize source before candidate build
- fix(terminal): preserve overflowing clock glyphs (#2999)
## [0.4.3] — 2026-11-07

### Changes
- fix(ui): bound portal minimap titles (#2998)
- fix(build): normalize Python interpreter receipt identity
- fix(build): tighten cache and qualification inputs
- fix(testing): require explicit candidate check declarations
- fix(testing): run required behavior checks before candidate
- fix(build): preserve task cache owner across PR qualification
- fix(explorer): follow invoking terminal current directory (#2997)
- Fix pane send approval wait reconciliation (#2992)
- fix(toolbar): remove context indicator dots (#2996)
- fix(build): preserve verified reuse through installer dispatch
- fix(build): carry driver evidence authority into installer
- fix(build): bind candidate evidence to exact tag metadata
- fix(build): close candidate and installer provenance gaps
- fix(build): serialize PR operations and bind Python test environment
- perf(distribution): cache authoritative cleanup tool and preserve unknown state
- perf(build): retain owned caches and qualify one PR candidate
- perf(testing): scope installer SDK smoke to affected boundaries
- feat(sidebar): show active ancestry and aligned pip rows (#2995)
- feat(context): reveal sole remaining subcontext (#2990)
- fix(attention): offer only supported request actions (#2991)
- fix(panes): distinguish program activity from working agents (#2989)
- fix(terminal): align selection with the logical grid at fractional scale
- fix(build): snapshot optional channel for managed Cargo (#2988)
- Consolidate stint creation guidance
- fix(testing): streamline targeted validation (#2985)
- fix(overlays): toggle notes picker with its shortcut (#2984)
- infra(agents): align risk-based validation workflow (#2983)
- infra(testing): publish durable PR screenshots (#2982)
- infra(testing): scope scene validation by risk (#2981)
- fix(ui): animate working agent indicator (#2980)
- fix(distribution): ignore foreign package.json when resolving Applications bundle package (#2975)
- fix(distribution): install a real Applications bundle so Spotlight finds it (#2974)
- fix(identity): show the running build's version; warn about stray app copies (#2973)
- fix(config): keep config on every channel; skip only invalid keys (#2971)
- fix(agent): focus and reveal a newly started interactive conversation (#2970)
## [0.4.2] — 2026-11-04

### Changes
- fix(config): keep config on every channel; skip only invalid keys (#2971)
- fix(agent): focus and reveal a newly started interactive conversation (stint 1117) (#2970)
## [0.4.1] — 2026-10-29

### Changes
- fix: land stints 1098, 0948, 1032 onto alpha (#2969)
- fix(panes): wrap zoomed vertical splits into subcontexts (#2968)
- fix(context): make Cmd-Escape return to parent (#2967)
## [0.4.0] — 2026-10-17

### Changes
- feat(workspace): all-over agent state restoration (SavedAgentSession, lazy Standby startup restore, and agent_history.jsonl) (0803) (#2789)
- feat(agents): multi-CLI harness adapters, .plexi/agents/*.toml configs, self-closing sub-context squads, and 2-tier Blocked->NeedsYou escalation (0802) (#2788)
- feat(pane): add schema-validated structured pane results (0666) (#2787)
- feat(agents): Pi package with live workspace UI and durable Needs you continuation (0796) (#2786)
- feat(cli): add plexi pane new --worktree isolation via wtp (0668) (#2785)
- feat(cli): add plexi pane message send/recv mailbox on slot-wait mechanics (0625) (#2784)
- fix(terminal): retain actual PTY exit status for pane lifecycle events (#2782)
- feat(cli): live tool registry via plexi app tools & pane agent help signposts (0594, 0656) (#2781)
- fix(broker): break AB/BA lock-order deadlock between PermissionMonitor::for_profile and ExclusiveHostKey (#2780)
- fix(context): default squad layout from pane count and name squad panes (#2779)
- feat(apps): expose assistant tools on logs and github-issues (0763) (#2778)
- feat(broker,ui): centralize surface-aware needs-you resolve and add sidebar actions (0788 Part 2a) (#2776)
## [0.3.5] — 2026-10-04

### Changes
- fix(release): prepare versions without publishing or updating dependencies
- fix(distribution): make packages runnable and installations recoverable (#2672)
## [0.3.4] — 2026-10-03

### Changes
- fix(infra/build): pass Rust 1.99 Clippy release gate
## [0.3.3] — 2026-10-03

### Changes
- fix(host/navigation): directional move exits pane fullscreen (#2670)
- fix(infra/build): install Linux system libs in shared plexi-ci-env action (#2668)
## [0.3.2] — 2026-09-27

### Changes
- fix(infra/build): create install root parent dir before activation mv (#2666)
## [0.3.1] — 2026-09-21

### Changes
- merge: provision pytest for plexi app test
- fix(cli): provision pytest for `plexi app test`
## [0.3.0] — 2026-09-17

### Changes
- feat(term): deliver negotiated key release and repeat events (#2617)
- fix(terminal): restore bold contrast and smooth shade cells (#2616)
- feat(panes): wait for lifecycle conditions and follow events (#2615)
- Publish pane lifecycle events with provider provenance (#2613)
- Keep app startup, timers, and reloads running while hidden (#2612)
- fix(host/hot-reload): ignore .venv and cache dirs in the app watcher (#2611)
- release: gate the MCP client to the beta tier (#2610)
- apps(calc): modernize SDK usage, regenerate registry (#2609)
- apps(balls): canvas text contrast + watch=true (#2608)
- apps(packs): promote breakout, tetris, github-issues into the core pack (#2607)
- apps(github-issues): remove dead label-chip code (#2606)
- apps(tetris): drop unreachable legacy key arms (#2605)
- apps(sudoku): add SDK logging (#2603)
- apps(snake): modernize SDK usage (#2604)
- testing: give scene-live real framebuffer shots (#2602)
- fix(host/wasm): start the headless response clock at guest start, not launch (#2598)
- fix: clear alpha's three clippy -D warnings errors, add clippy to the gate (#2599)
- fix(host/pane): split claimed_state from observed_state in pane state (#2597)
- fix(host/runtime): restore WASM and Python app panes instead of terminals (#2596)
- testing: make just build part of the pre-push gate (#2595)
- fix(ui): collapse line breaks in single-line list rows (#2593)
- fix(ui/sidebar): wrap context list in a vertical ScrollArea (#2592)
- notes: store on the context-root tier, delete the inbox layer (#2591)
- fix(build): guard doc generator recipes against stdout-redirect truncation
- perf(build): drop CPU throttle from cargo-with-lease, keep flock
- fix(host): route TextInput Escape to apps (#2590)
- fix(testing): make cargo_lease tests independent of how the suite was launched
- perf(build): throttle build CPU, cap test threads, trim debuginfo
- host/scope: one host-stamped origin and resolved-source policy across contexts (#2589)
- feat(sdk+apps/wikipedia): search-to-results-to-detail pattern, wikipedia exemplar rewrite (#2587)
- fix(host/context): auto sidebar name follows explicit root changes (#2588)
- feat(host/context): auto sidebar name follows explicit root changes (#2572)
- fix(mcp): enforce guest stdin wake arming identity (#2573)
## [0.2.6] — 2026-08-03

### Changes
- perf(host/terminal): coalesce terminal reflow to the trailing edge of a drag (#2586)
- fix(host/ai): stop double-probing the Keychain for the OpenRouter key (#2585)
- fix(ui/sidebar): reserve pane-state tier height when a row has no pips (#2584)
- perf: drag-resize frame profiling (#2583)
- fix(ui/palette): add CONTEXTS section header (#2582)
- feat(notifications): resurface notification when origin pane's window comes into view (#2581)
- feat(apps/todo): convert to file-backed state (#2577)
- design(sdk): search-to-results-to-detail pattern decision doc
- perf: keep long host operations off the UI thread (#2578)
- security(host/notifications): derive CLI sender identity from the socket peer (#2579)
- fix(host/text-input): keep the draft while the guest echo is in flight; autofocus search fields (#2574)
- apps(wikipedia): expose ExposeTools search surface (#2571)
- fix(ui/sidebar): single-context sidebar inflates to max width with a dead gap strip and un-resizable panel (#2569)
- feat(logging): fine-grained UiPhase instrumentation for logic() freeze (#2570)
- gutting impl stint skill
- feat(mcp): bridge configured MCP servers onto the connector tool plane (#2499)
- fix(secrets): reconcile the alias index against a real keychain scan (#2503)
- perf(wasm): coalesce decoder wakes, shrink the canvas wire payload, pick the smaller tree encoding (#2489)
- feat(sdk/host/cli): file-backed app state and `plexi app state get/set` (#2566)
- feat: expose app tools through host MCP (#2533)
- fix(ui): stop toolbar buttons stealing keyboard focus without a per-frame surrender
- fix(testing): repair suite compile break and scene /tmp state pollution (#2568)
- fix(release): re-lock the Python SDK when the version bumps
- fix: prevent toolbar buttons from stealing keyboard focus (#2353)
- fix: polish sidebar context rows (#2564)
- perf(terminal): snapshot only the visible viewport in backend sync (#2565)
## [0.2.5] — 2026-08-02

### Changes
- fix(editor): ignore control text echoes
- fix(editor): support command and option deletion shortcuts
- fix(file-browser): show dot directories
## [0.2.4] — 2026-08-02

### Changes
- fix(host): eliminate UI-thread cwd probe stalls (#2562)
- feat: improve QuickNote font and image drops (#2563)
- host: arbitrate Cargo builds with host-owned leases (#2560)
- fix(ci): evidence workflow needs the CPython WASI bundle
- fix(host): surface failed Python guest lifecycle (#2532)
- fix(cli): pane command --enter races the interactive shell (#2557)
- release: stub v1 surfaces and verify roadmap evidence (#2555)
- fix: stamp pane context env explicitly (#2522)
- fix(ci): rust-host drop redundant build job, fix cache key collision (#2556)
- fix: deliver Plexi themes to running apps (#2554)
- fix: todo input and chrome ownership (#2552)
- stint 0695: rewrite plexi-cli skill as map + worked examples (Ian's read)
- human-check: 0241 all four sub-checks PASSED by Ian
- human-check: 0241 sub-check 3 (park/unpark with children) passed
- human-check: 0241 sub-checks 1-2 passed by Ian
- human-check: DAW UI deferred indefinitely per Ian — PoC for audio pipes, not a product surface
- stints 0693/0694: notify cue unreachable from CLI, UI freeze on quit
- human-check: 0569 notify scope PASSED by Ian
- human-check: 0562 soft-wrap visuals PASSED by Ian
- human-check: 0564 sidebar status dots PASSED by Ian
- human-check: 0563 paste-URL-over-selection PASSED by Ian
- human-check: 0627 fullscreen terminal input PASSED by Ian
- fix(ui): render pane id badge in single-pane windows (#2551)
- fix: service app panes that are not rendering (#2550)
- feat: rebuild todo on clean SDK primitives (#2546)
- Context-scoped state persistence audit + duplicate-root/rollup design brief (#2544)
- fix(navigation): cycle contexts through the master-only enumeration (#2543)
- feat(build): bs- recipe namespace — deterministic babysitter lane mechanics (#2542)
- fix(config): channel-named binary wins over ambient PLEXI_CHANNEL (#2540)
## [0.2.3] — 2026-07-31

### Changes
- fix(host): drop needless borrows of &Path in adopt_python_state_orphan (#2538)
- fix(apps/todo): manifest described a state file the app never writes (#2534)
- Reclaim channel-scoped app state (#2531)
- fix(host): attribute tracebacks and quarantine pre-v3 apps (#2530)
- fix(sdk): resolve version from installed metadata too
- fix(sdk): fail loudly on missing version metadata
- fix(sdk): unify packaged Python SDK version
- fix: port repo apps to SDK v3 (#2527)
- fix(release): refuse just bump with no commits since last stable tag (#2523)
## [0.2.2] — 2026-07-29

### Changes
## [0.2.1] — 2026-07-29

### Changes
- Notification lifecycle controls (#2521)
- feat(host): add pane heartbeat timer (#2519)
- fix(host): restore fullscreen terminal input (#2518)
- fix: harden agent lifecycle and CLI transport (#2517)
- Fix scene-live warning-gated build (#2516)
- feat(editor): add soft wrapping for notes (#2515)
- feat: polish editor links and sidebar dots (#2514)
- host: guard pane state and add background launch mode (#2512)
- feat(cli): retire pane orchestration workarounds (#2511)
- feat(cli): agent orchestration verbs — pane send --submit, pane new --agent, pane slot wait (#2510)
- feat(routines): write-side CLI verbs, single schema, routine run context parity (#2509)
- fix(routines): schedule parser accepts documented syntax; lifecycle hardening; firing-path tests (#2508)
- distribution: publish plexi-cli skill via npx skills, version-lockstep release gate (#2507)
- feat(host/notifications): one enqueue choke point, audible cue, context-by-default scope (#2506)
- feat(ui/sidebar): subcontexts have no sidebar presence (#2505)
- fix(testing): test processes route away from the login keychain; would-be prompts become errors (#2504)
- feat(palette): agent panes as command palette results (#2502)
- feat(cli): plexi context sub — one command, N agent panes in a subcontext (#2500)
- feat(ai): local OpenAI-compatible broker backend for Meridian testing (#2501)
- feat(assistant): host.net.fetch URL-fetch tool behind net.http (#2498)
## [0.2.0] — 2026-07-23

### Changes
- input/notes: focus-scoped key routing kills the Tab-swallow regression class; editor UX batch (#2467)
- testing: Notes editor release gate — core/harness/installed-host matrix with seeded fuzzing (#2466)
- notes: Markdown/wiki links with keyboard activation, and dragged-image attachments with inline embeds (#2465)
- editor: code mode, Markdown transactions, and Live Preview (#2464)
- notes: drive TextEditorApp through the shared editor core (#2463)
- feat(editor): extract Ferrite-derived shared editor core (#2462)
- fix(testing): make headless guest-death probe deterministic under load (#2461)
- fix(testing): isolate HostHarness workspace root to stop ambient-state test leak (#2460)
- wip: preserve uncommitted babysitter+docs work before PR #2458 merge (#2459)
- cli: pane slot write ack + babysitter slot-first progress channel (#2458)
- Make Notes agent-drivable end to end (#2456)
- fix(ui): wrap HintBar groups at constrained widths (#2457)
- fix: make cargo tests ignore ambient Plexi state (#2455)
- ui: unify assistant composer and notification copy (#2454)
- ui: migrate rename and Secrets hints to shared primitives (#2453)
- fix(merge): self-heal worktree cleanup + stint-first pipeline path (#2450)
- cli/host: pointer-click passthrough for AppRuntime::Builtin panes (#2448)
- fix: pane capture --from-cursor empty-delta cursor accounting; SDK pytest dev-deps (#2447)
- fix: guard delete_context router-emptying cascade; add File Explorer hidden-files toggle (#2445)
- fix: punctuation-key search, Logs header inset, remove csv_viewer (#2444)
- feat(assistant): never-frozen streaming — tool-arg generation progress row + dots in every waiting state (#2443)
- fix(app-check/sdk): action probe clicks real handlers; teachable view-effect error (#2442)
- assistant: signature-complete SDK reference + placement-aware app-build skill (#2441)
- assistant build loop: fast app check, zero-discovery skill + tier floor, run UX (#2440)
- feat(assistant,host): chronological tool-call transcript + L1 TextInput typing (#2439)
- config: default-config.toml missed in the 0447 mimo rename — installer template now non-pro
- fix(render): flow-app surface fills the pane; root inset moves content only (#2438)
- fix(ai): broker resolves OPENROUTER_API_KEY from process env before keychain (#2437)
- feat(ui): monochrome emoji fallback font — chat emoji render instead of tofu (#2436)
- feat(apps): logs v2 — colored row-per-entry tail with true follow-freeze; FooterKeys standardized across maintained apps (#2435)
- config(ai): default model_medium xiaomi/mimo-v2.5-pro -> xiaomi/mimo-v2.5 (#2434)
- perf(sdk,host): diffed WASM guest→host tree updates — off-paint-thread decode (#2432)
- fix(assistant): standard chat-row layout — measured shrink-to-fit bubbles, user right-anchored (#2431)
- feat(sdk,render): token-driven default spacing — declarative apps look right with zero layout code (#2430)
- fix(apps,host): logs app reads channel log via capability-gated host effect; level-filter UI restored (#2429)
- fix(host): setsid-isolate login-shell probes from the launching terminal; route probe stderr to the channel log (#2428)
- fix(apps): breakout locks to sustainable 30fps with dt-correct physics until 0438 lands (#2427)
- fix(host): WASM panes honor Escape-to-close, overlay placement, centered load spinner (#2426)
- fix(host): first-boot context seeds base root pane via unified context-seeding helper (#2425)
- fix(assistant): left-justify wrapped text inside right-anchored user bubble (#2424)
- fix(apps): snake food truly random; balls restored to live-dims click-driven pre-L1 behavior (#2423)
- infra(install): sign bundle with stable 'Plexi Dev' identity; add just codesign-setup (#2422)
- fix(host,cli,install): stale WASM demo apps no longer hijack app names; WASM Python panes no longer drop queued clicks (#2420)
- feat(assistant): Claude Code-style app-build harness — file tools, embedded exec, diff transcript (#2419)
- fix(assistant): SDK context/tool-cap pause, tool trail collapse, composer centering, drop header (#2418)
- fix(sdk): repair or unexport broken declarative-tree widgets; add enumerate-every-export node-contract guardrail test (0413 gate follow-up)
- fix(sdk): badge/status colors validated against theme semantic roles; host decoder accepts red/green/yellow aliases; app check surfaces decode errors (0413 gate fix round 4)
- feat(assistant): host.files.read/write/edit app-dir-scoped file tools, audit-logged mutations (0413 gate fix round 3)
- feat(assistant): host.terminals.read tool, read-after-run prompt rule, tool-loop cap 10→30 with loud stop (0413 gate fix round 2)
- feat(assistant): builtin build-plexi-app skill + app-authoring prompt carve-out (0413 gate fix)
- feat: node-targeted pane click for WASM/Python app panes (#2417)
- feat(assistant): pane-open targeting + keyboard/responsive permission modal (#2416)
- assistant: interactive model picker + permissions manager (#2415)
- fix: compose remaining component-gallery widgets onto decoder-supported nodes (#2414)
- cleanup: post-WASM-consolidation debt sweep + loud cloud-execution stub (#2413)
- docs+cleanup: resolve stale L1/WIT wording, drop dead native trust-label path, retire done PRMs (#2412)
- fix: sync wasm-poc apps into profile, clarify dev-pack id-open errors (#2411)
- fix: dead-code cleanup, merge-cleanup completeness, rapid pane-key regression test (#2409)
- fix(sdk): Tabs/Grid/Toggle/ProgressBar emit decoder-unsupported node types (#2408)
- feat(host): pane click-injection primitive for canvas testing (#2407)
- fix(host): python_key_name digit mapping + Enter/return key-name mismatch (#2406)
- fix(apps): port sudoku to current SDK — canvas size + hit_region drift (#2405)
- feat(host): emit canvas-space MouseEvent on canvas click (#2404)
- fix(apps): restore sudoku to alpha + redefine core app pack (#2402)
- fix(apps): declare gpu.render + pipe.open capabilities for pong (#2401)
- fix(host): stop flooring grow-canvas height at declared height (#2400)
- feat(wasm): async staging-ring readback for GPU surface composition (#2397)
- feat(wasm): add cross-runtime events and app tools (#2396)
- feat(wasm): add Rust SDK and app scaffold (#2395)
- feat(wasm): reconcile runtime docs and complete host effects (#2394)
- feat: assistant terminal run and compact feedback (#2392)
- feat: expose Python SDK connector tools (#2391)
- fix: capture terminal tail from scrollback history (#2390)
- fix: remove dead code left by CPython-WASM migration (#2388)
- wasm: complete CPython-in-WASM migration (#2386)
- fix: route CLI commands by binary channel (#2385)
- fix: make workspace saves atomic and durable (#2384)
- assistant: add E2E harness and model verification (#2383)
- testing: complete shared host e2e loop (#2382)
- assistant: add skills and native host tools (#2381)
- assistant: add conversation history and rewind (#2380)
- feat(testing): add live TOML scene backend (#2379)
- feat(testing): expose native pane semantic state (#2378)
- feat(assistant): add agent registry and model routing (#2377)
- feat(testing): unify scene actions (#2376)
- feat: scoped Assistant settings (#2375)
- feat: add native explorer media viewers (#2366)
- feat: first-party paid-app product provisioning + real Polar fixtures (#2374)
- v1 polish: app-reported pip status SDK effect + UI gallery smoke (#2373)
- fix: host bug bundle — FooterKeys wrap, OpenArtifact symlink, event identity, cli-renderer cleanup (#2372)
- feat: Polar merchant-of-record money path — checkout, webhooks, gated downloads, 402 envelope (#2370)
- website: legal surface — ToS, privacy, refund, DMCA (#2369)
- polish: agent pips flash yellow when working, solid green when idle (#2368)
- fix: pane key drives native app keyboard handlers (#2367)
## [0.1.17] — 2026-07-08

### Changes
- feat: host plexi account CLI + PlexiAccountProvider; delete license machinery (#2365)
- feat: website account service — Postgres, magic-link auth, device-code flow (#2364)
- fix: host start windowless boot drops seeded/spawned panes (#2363)
- feat: manifest [launch] on_launch policy — focus, dedup, duplicates (#2362)
- fix: clarify merge-pr stint checkout requirement
- Bundle: Epoch 1 close (#2360)
- Bundle: stints 0343 + 0311 + 0296 + 0298 (drive-host skill, Cmd+P fix, canonical core apps, assistant stub cleanup) (#2359)
- feat(cli): plexi host start — CLI-driven host launch with declarative boot state (#2358)
- fix: reset palette scroll offset on open (#2314)
- fix: pane new --tab anchors to caller pane's window, not active (#2357)
- fix: scratchpad/notes editor scrolls to follow cursor on Enter/Tab/backspace
## [0.1.16] — 2026-07-01

### Changes
- fix: Cmd-Shift-K stops at top context instead of wrapping to bottom
- feat: refresh website visual design (#2356)
- feat: add AI onboarding guide (#2355)
- feat: route ai broker through workspace secrets (#2354)
- Expose host chrome to SDK app components
- Harden semantic app shell rendering
- Harden app shell rendering defaults
- Document app builder hot reload loop
- Return actual pane id from app open
- Harden app builder host probes
- Regenerate CLI docs for app scaffold checks
- Validate scaffold shell layout in app check
- Add semantic ActionBar app chrome checks
- Route host app actions to SDK UiAction
- Probe seeded app state in app check
- Scaffold agent app validation contract
- Fix stint claim instructions
- Update alpha app-builder coordination
- marketplace: free hosted registry smoke path (#2352)
- marketplace: scan reviewed-native bypasses (#2351)
- app distribution fixes (#2350)
- rebuild: todo app from scratch (#2349)
- redesign app UI boilerplate: action bar and footer layout (#2348)
- sdk: self-documenting flow (#2347)
- Add whats-next skill
- Correct Plexi v1 roadmap
- Refresh README app install and SDK examples (#2345)
- Revert "feat: scratchpad image URL drag-to-insert with inline preview (#2346)"
- feat: scratchpad image URL drag-to-insert with inline preview (#2346)
- fix(snake): replace deterministic food placement with true uniform random (#2343)
## [0.1.15] — 2026-06-28

### Changes
## [0.1.14] — 2026-06-28

### Changes
- fix(updater): skip sudo bin install in background build (#2339) (#2341)
- feat(promote): warn loudly if version not bumped before promoting
## [0.1.13] — 2026-06-26

### Changes
- feat(sudoku): layered cross highlight, remove 3x3 box tint, sidebar flush layout fixes
- fix(render): canvas_w/h tracks largest canvas, not last
- fix(sdk): canvas_width/height fall back to rect on first frame
- feat: add sudoku as core app (SDK v3 — HStack sidebar, hit regions, theme tokens, min_sdk_version)
- fix(render): Column layout inside HStack — wrap vertical stack in ui.vertical() and pass panel_h before horizontal context
- feat: theme token resolution in Canvas fill/color/border (stint 0309)
- feat: Canvas as L1 node in horizontal HStack layouts (stint 0308)
- feat: Canvas hit regions for click-to-element mapping (#2335)
- feat: CanvasRect border_color and border_width support (#2333)
- fix: SDK versioning unification and min_sdk_version manifest gate (#2334)
- fix(pane-ops): pane new --window uses caller context, not active context (#2332)
- fix(ci): skip release creation when tag already exists
## [0.1.11] — 2026-06-25

### Changes
- fix(app): refresh workspace app registry for palette
## [0.1.10] — 2026-06-25

### Changes
- feat(app): standardize SDK v3 creation flow
## [0.1.9] — 2026-06-25

### Changes
- feat: source-build update flow, persistent compile cache, release CI
## [0.1.8] — 2026-06-25

### Changes
- fix: stats app UI broken after SDK v2→v3 migration (#2328)
- fix: remove global SDK import/install fallback from app CLI (#2327)
- feat: palette search matches renamed pane titles (#2319)
- fix: website build uses stale SDK docs generator (#2325)
- Land SDK v3 as native Python app API (#2324)
- feat: app framework trust labels and bypass scan (#2317)
- fix(sdk): re-export color constants BG/FG/ACCENT/SURFACE/HIGHLIGHT/MUTED/GREEN/RED/YELLOW (#2312)
- fix: workspace-scoped config.toml ignored on initial load (#2315)
- fix: scratchpad scroll-beyond-cursor breaks after filling initial padding (#2322)
- feat: bundled agent definitions and install-time discovery (#2320)
- infra: generate PGAP capability reference docs from protocol schema (#2321)
- feat: assistant app connector protocol (#2311)
- fix(terminal): multi-line URL links broken at wrap boundary (#2310)
## [0.1.7] — 2026-06-20

### Changes
- fix: PIP overlaps pane-type chip on title+subtitle list rows (#2307)
- implement-stint: two-phase sub-agent pattern (#2306)
- infra: generate SDK reference docs from Python docstrings (#2304)
- infra: generate config reference docs from serde structs (#2305)
- feat: replace create-issue with create-stint skill, add S/M/L sizing
- infra: docs CI version accuracy and coverage checks (#2303)
- Rename notes .md file on disk when pane is renamed (#2302)
- feat: config list and config set subcommands (#2301)
- feat: add Cmd+F find bar to scratchpad text editor (#2300)
- fix: add overscroll padding to text editor (#2299)
- fix: detect one-liner wrapper install for self-update (#2298)
- feat(wasm): persistent capability grants + install trust sheet review (#2294)
- feat(wasm): zero-copy present + pong/breakout rename + WASM launch args & breakout --blocks (#2297)
- feat(file-explorer): file-handler routing + launch placement — open files into Plexi apps with OS fallback (#2283) (#2284)
- Complete wasm runtime rebuild lanes
- fix(notes): preserve scroll position across pane zoom transitions (#2293)
- fix(wasm): forward key release + canonical key names to WASM guests (#2292)
- fix(wasm): clear -D warnings build break and flaky G11 timing gate
- feat(wasm): v2 WASM component runtime end-to-end (gates G1–G7, G11–G13) (#2291)
- feat(apps): add audio-synth RT audio WASM runtime POC
- feat(apps): add bevy-pong GPU WASM runtime POC
- feat(apps): add sysmon WASM runtime POC
- feat(wit): add Plexi v2 WASM platform interface definitions
- Revert "Support direct Moss app sources"
- Revert "Add Moss Plexi proof of concept app"
- Add Moss Plexi proof of concept app
- Support direct Moss app sources
- feat(host): event subscriptions for third-party agents (#2288)
- feat(ui): one-click update button in changelog modal (#2287)
- feat(promote): auto-push version tag on just promote main
- fix(tests): prevent CI hang in notify test helper + remove dead tests
- App test scaffold + plexi app test subcommand (#2286)
- feat(promote): add optional install flag to just promote
- feat: canvas styling primitives + Stats dashboard redesign (#2285)
- fix(list): center metadata chip on two-line rows
- feat(sidebar): click parked context to unpark and switch
- fix(minimap): set icon alpha to 200 focused / 100 unfocused
- fix(minimap): widen focused/unfocused icon alpha gap to 200/60
- fix(minimap): standardize portal icon alpha across all pane kinds
- fix(website): derive docs version from Cargo.toml + audit doc accuracy
- feat(theme): add matrix, bios, plexi-night, and plexi-day presets
- fix(demo): harden event matching against user fumbles
- fix(welcome): move 'Brand new to Plexi?' hint above shortcuts
## [0.1.6] — 2026-06-20

### Changes
- feat: config list and config set subcommands (#2301)
- feat: add Cmd+F find bar to scratchpad text editor (#2300)
- fix: add overscroll padding to text editor (#2299)
- fix: detect one-liner wrapper install for self-update (#2298)
- feat(wasm): persistent capability grants + install trust sheet review (#2294)
- feat(wasm): zero-copy present + pong/breakout rename + WASM launch args & breakout --blocks (#2297)
- feat(file-explorer): file-handler routing + launch placement — open files into Plexi apps with OS fallback (#2283) (#2284)
- Complete wasm runtime rebuild lanes
- fix(notes): preserve scroll position across pane zoom transitions (#2293)
- fix(wasm): forward key release + canonical key names to WASM guests (#2292)
- fix(wasm): clear -D warnings build break and flaky G11 timing gate
- feat(wasm): v2 WASM component runtime end-to-end (gates G1–G7, G11–G13) (#2291)
- feat(apps): add audio-synth RT audio WASM runtime POC
- feat(apps): add bevy-pong GPU WASM runtime POC
- feat(apps): add sysmon WASM runtime POC
- feat(wit): add Plexi v2 WASM platform interface definitions
- Revert "Support direct Moss app sources"
- Revert "Add Moss Plexi proof of concept app"
- Add Moss Plexi proof of concept app
- Support direct Moss app sources
- feat(host): event subscriptions for third-party agents (#2288)
- feat(ui): one-click update button in changelog modal (#2287)
- feat(promote): auto-push version tag on just promote main
- fix(tests): prevent CI hang in notify test helper + remove dead tests
- App test scaffold + plexi app test subcommand (#2286)
- feat(promote): add optional install flag to just promote
- feat: canvas styling primitives + Stats dashboard redesign (#2285)
- fix(list): center metadata chip on two-line rows
- feat(sidebar): click parked context to unpark and switch
- fix(minimap): set icon alpha to 200 focused / 100 unfocused
- fix(minimap): widen focused/unfocused icon alpha gap to 200/60
- fix(minimap): standardize portal icon alpha across all pane kinds
- fix(website): derive docs version from Cargo.toml + audit doc accuracy
- feat(theme): add matrix, bios, plexi-night, and plexi-day presets
- fix(demo): harden event matching against user fumbles
- fix(welcome): move 'Brand new to Plexi?' hint above shortcuts
## [0.1.5] — 2026-06-16

### Changes
- feat(release): split version-tag push into a dedicated just release step
- fix(install): use sudo for CLI install when bin dir needs elevated access
- qa: space key routing fix, no-repeat for destructive keys, font size default, subcontext zoom-out on restore (#2280)
- polish: portal minimap icons — drop pencil, enlarge+accent document, larger terminal glyph, sidebar-sized pip
- Text-editor portal preview icon (#2279)
- feat: truncate tab titles to a single line with ellipsis (#2277)
- Automation: namespace conflict hardening (#2278)
- fix(host): text-editor/scratchpad launch creates root pane in empty context (#2276)
- Shortcuts: remove Cmd+Arrow pane navigation aliases (#2275)
- fix(sdk): sync Python SDK version with app version on every release
## [0.1.4] — 2026-06-15

### Changes
- fix(apps): align Python app venv with SDK floor
- fix(ci): pin setup-uv release tag
- fix(ci): update Node 24 compatible actions
- fix(ci): track CLI docs version source
- feat(justfile): add changelog recipe to preview unreleased changes
- feat(promote): auto-install beta after promotion instead of printing manual steps
## [0.1.3] — 2026-06-15

### Changes
- feat(sidebar): drag contexts to reorder, park, and unpark across sections (#2270)
## [0.1.2] — 2026-06-15

### Changes
- fix(theme): improve contrast on light themes — Tokyo Day, Gruvbox Light, Solarized Light
- feat(command-palette): surface commands.toml entries with hot reload (#2274)
- fix(host/context): insert subcontext after parent subtree in sidebar (#2272)
- fix: paste in Cmd+F search mode (#2271)
- v1 polish consolidation (#2268)
## [0.1.1] — 2026-06-15

### Changes
- Refresh interactive demo CLI (#2265)
- Update welcome demo prompt
- Remove host Tab app focus binding
- fix(palette): order panes and notes by recency
- fix(cli): suppress PR completions prompt
- fix(agent): refresh stale hook registrations
- feat(agent): add Codex and Pi hook installers
- Centralize host UI chrome primitives
## [0.1.0] — 2026-06-14

### Changes
- fix(palette): keep search focus after scrolling past first page
- feat(release): add stable-tier rc gates
- fix: apply workspace config on context switch (#2263)
## [0.0.785] — 2026-06-14

### Changes
- fix: include CLI docs in release commit
## [0.0.784] — 2026-06-14

### Changes
- fix: prevent changelog modal overlap
## [0.0.783] — 2026-06-14

### Changes
- feat(ui): add shared list dropdown header
## [0.0.782] — 2026-06-14

### Changes
- feat(assistant): ESC interrupt-and-fold turn policy + cancel seam (#2204) (#2258)
## [0.0.779] — 2026-06-14

### Changes
- fix: tighten assistant thinking dots width
## [0.0.778] — 2026-06-14

### Changes
- perf: cache assistant markdown preprocessing
- feat(ai+assistant): live token/thinking streaming + assistant chat refactor (#2260)
## [0.0.777] — 2026-06-14

### Changes
- feat: ship s2 app-authoring sprint — scaffold/dev-loop, pip status, contracts + specs (#2247)
## [0.0.776] — 2026-06-14

### Changes
- fix(host/markdown): inject PlexiColors into CommonMarkViewer visuals (#2167) (#2252)
## [0.0.775] — 2026-06-13

### Changes
- feat(cli): group top-level --help into Workspace/Apps/Panes/AI/System sections (#2259)
## [0.0.773] — 2026-06-13

### Changes
- feat(cli): plexi pane info --previous N — walk back N steps in focus history (#2081) (#2256)
## [0.0.772] — 2026-06-13

### Changes
- fix(notes-picker): right-align type chips like the command palette (#2227) (#2254)
## [0.0.771] — 2026-06-13

### Changes
- plexi run: dynamic completions + extra_args forwarding (#2253)
## [0.0.770] — 2026-06-13

### Changes
- perf(ai): reduce broker snapshot and tool-loop cloning (#2028) (#2248)
## [0.0.769] — 2026-06-13

### Changes
- fix(theme): improve Nord text contrast for dim and section roles (#2249)
- feat: wire /testing gate into ship lifecycle (#2251)
- fix: context root env refresh — sidebar/overlay and CLI tip (#2250)
- feat: display agent activity status in tab bars
## [0.0.768] — 2026-06-13

### Changes
- Marketplace: hosted registry, publisher submit, paid-app license + payment stub (#2234)
## [0.0.766] — 2026-06-13

### Changes
- feat(ui): improve parked context sidebar UI and add park/unpark context menu
- feat: Ghostty-style segmented tab bar + context navigation shortcuts (#2239)
## [0.0.765] — 2026-06-13

### Changes
- fix(ui): match sidebar hover rect to selected rect size (#2238)
## [0.0.764] — 2026-06-13

### Changes
- feat(host): harden native CLI renderer builtin (#1947) (#2236)
## [0.0.763] — 2026-06-13

### Changes
- feat(assistant): Cmd+R rename, dynamic composer, scrollable picker, MockBroker tests (#2216) (#2224)
## [0.0.762] — 2026-06-13

### Changes
- feat(apps/github-issues): add label picker and smarter label chips (#2164) (#2235)
## [0.0.761] — 2026-06-13

### Changes
- feat(sdk): add PGAP shortcut helper with scene harness parity (#2196) (#2237)
- feat(ui): intensify pip working flash and stagger adjacent pips
## [0.0.760] — 2026-06-13

### Changes
- feat(cli): caller-targeted CLI — portal anchor, context push/set-root/describe, unified --from flag (#2233)
## [0.0.759] — 2026-06-13

### Changes
- perf: throttle remaining Working-pulse repaint loops to 10fps
## [0.0.758] — 2026-06-13

### Changes
- perf: event-driven frames while typing — kill the 60fps agent-pip loop
## [0.0.757] — 2026-06-13

### Changes
- fix: down-arrow newline append — no double input, no dropped repeats
- feat: unify glyph-height caret across every text input
## [0.0.755] — 2026-06-13

### Changes
- fix: closing the last pane in a subcontext collapses it and zooms out (#2232)
## [0.0.754] — 2026-06-13

### Changes
- feat: glyph-height text caret via shared draw_text_caret helper
## [0.0.753] — 2026-06-13

### Changes
- feat(palette): context-scoped pane unpacking with single-pip rows (#2228)
## [0.0.751] — 2026-06-12

### Changes
- fix: replace hand-rolled note cursor with egui's built-in caret
## [0.0.750] — 2026-06-12

### Changes
- fix scroll jitter + notes as palette entries (#2217, #2222) (#2225)
## [0.0.749] — 2026-06-12

### Changes
- fix: cursor height + scratchpad dedup (#2218, #2221) (#2226)
- fix(install): point plexiapp.com/install and README to install.sh at repo root
- feat(install): add --channel flag to one-liner install script
- Themeable status pips + SessionStart idle fix (#2219, #2220) (#2223)
## [0.0.746] — 2026-06-12

### Changes
- fix(install): offer to install Rust inline when cargo is missing
- fix(sdk): add missing Any import to ui.py; improve install.sh error handling
## Older Releases

Detailed generated notes before 0.0.746 were removed because historical tag gaps caused oversized, noisy sections. Use `git log --oneline --decorate --tags` for older commit history.
