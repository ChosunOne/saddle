# Working in this repository

Saddle is a coding-agent harness in Rust. Its plugin boundary is WASI components whose
authority is a *declared* scope set, checked before instantiation and bounded by the agent's reach.
The binary supports explicitly installed, digest-pinned capability-gated tool plugins (D126–D147), alongside
shipped standard tools and MCP; the loader, canonical WIT and SDK are separate library crates.
`docs/plan.md` is the specification; read it before changing behaviour in the policy, sandbox or tool
layer.

`README.md` is the short orientation: install, first run, configuration and plugins, with
`CONFIG.md` the guided tour of what each setting means and bounds.
`docs/plan.md` is the design document, the rationale and the milestone list,
`docs/plugins.md` is the tool surface a person uses: the delegation table, the budgets, the mutation
contracts and how to build and install a third-party component, and `docs/settings.md` is the
configuration reference a person edits by hand and `config_help` returns to any session (D171).
Both of those live in `crates/saddle-tools/docs/` and are symlinked from `docs/`, because the guest
that compiles them is built from that crate and a published tarball can hold only its own files
(D205).

This file is one of the instruction files saddle loads into its own prompt (the workspace root
`AGENTS.md`; `crates/saddle/src/context.rs`, D32). Keep it accurate — a stale instruction file is worse than none,
because it is followed.

## Layout

| crate | owns |
| --- | --- |
| `crates/saddle-standard` | automatically builds, componentizes and precompiles immutable shipped WASI tools; embeds source/digests and, in the workspace, matching native artifacts, with no runtime authority or writable native cache (D147); keeps the committed component snapshot its published tarball builds from (D205) |
| `crates/saddle-limits` | typed runtime resource/presentation budgets shared by host, loader and guests; no authority, filesystem or Wasmtime dependency (D145) |
| `crates/saddle-cap` | scopes, roots, grants, policy and manifest parsing, the typed interface/eligibility catalogue and component import check (D150), the exec lowering, and the narrowing of a delegated principal's reach (D105, D126). No wasmtime dependency. |
| `crates/saddle-policy` | per-call decisions (`engine`) and the hash-chained audit log (`audit`) |
| `crates/saddle-wit` | canonical read-tool WIT, generated host bindings (D127), and the engine configuration components are precompiled for, exported to `saddle-sdk` through links metadata (D205) |
| `crates/saddle-loader` | actual component inspection, bounded delegation, typed checked-import binding with exhaustive adapters (D150), fresh bounded instances and a narrow host-services trait, without a dependency on the binary's session (D126, D127) |
| `crates/saddle-sdk` | guest bindings generated from the same WIT, so a guest can call only the host services it imports; no `std::fs` authority, no ambient filesystem or socket (D12, D127, D140) |
| `crates/saddle-tools` | standard guest tools: text/image reads, pagination, listing, traversal/search, transcript queries, write/edit/patch, shell and background-task workflows, HTTP/search, and the configuration reference compiled from `docs/settings.md` (D171) and the plugin guide compiled from `docs/plugins.md` (D204) — both files live in this crate so a published tarball can build the guests that embed them (D205); uses runtime-gated SDK services, not native filesystem/database access. Mutations and reads cover policy roots and delegated D66 directories; guests emit minimal human-only hunks and guarded preimages (D131–D147) |
| `crates/saddle-ignore` | authority-free ignore-file parsing, shared by skill discovery, the editor's file-name completion and the guest search components (D68, D133) |
| `crates/saddle-sandbox` | applies a sandbox spec to the current process and execs the target: Landlock, a network namespace and seccomp on Linux, Seatbelt with a per-command loopback proxy on macOS (D79, D251); starts a long-lived child whose stdin and stdout belong to the caller, with the spec on fd 3 (D106); also builds the `saddle-sandbox` helper binary used by its own tests |
| `crates/saddle` | the binary, package `saddle-cli` and binary `saddle` (D203): tool dispatch, model providers, the model loop, the TUI |

`lints/qualified-paths` is outside the workspace: a Dylint library holding the source style lints
(D148, D198), with its own nightly toolchain and UI tests. `cargo build` never compiles it.

`deny.toml` is the dependency policy and `.cargo/audit.toml` its advisory part alone (D200); the
Commands section below says how both are run. Neither reaches `lints/qualified-paths`, which is
outside the workspace and has a lockfile of its own.

Inside `crates/saddle/src`:

| module | owns |
| --- | --- |
| `agent` | the model loop (no request limit unless one is set, D37; a turn stops on a repeated call and answer, D38), the system prompt (base plus grants, so a policy reload replaces only the grants, D47), tool dispatch, and compaction — synchronous at the hard threshold, started in the background at three quarters (D78), and run by the worker thread when the session is idle (D77) |
| `session` | opening the workspace, resolving roots, the policy engine and audit log for a session |
| `manager` | the local `saddle manage` supervisor, catalog, session switcher and native TUI attachment (D234, D235); it coordinates independent sessions without granting any authority or replaying interrupted work |
| `resources` | the session's own descriptor ceiling: raising Saddle's soft `RLIMIT_NOFILE` to the machine's hard limit, clamped to 65536, and reporting both (D226) |
| `plugins` | protected/digest-pinned loading, tool registration, provenance and CLI installation (D128); worker-to-session host calls through the one engine/audit log, reload revocation and bounded reads (D129) |
| `network`, `search_transport` | per-hop attributed HTTP and protected provider/Exa communication, bounded per-principal raw search snapshots; parsing/presentation is guest-owned (D143) |
| `execution` | shared foreground/background subprocess lowering, bounded capture and deadlines (D142, D152, D153, D185) |
| `team` | live workers of one session: typed start/send/status/roster/interrupt/stop, the per-team bus and serial command queue (D195, D196), each worker an ordinary `Agent`/`Session` on its own thread with its own audit and derived policy; shared steering handles for the interface; no nesting, no MCP in workers |
| `tasks` | session-owned background subprocess monitors, principal-isolated status/cancel, bounded retention and completion notices; proxy decisions and audit stay on the session thread (D153) |
| `plugins/mutations` | bounded write/remove batches with all-target permission/precondition preflight, pinned staging and per-entry atomic publication under the plugin principal; not a filesystem-wide transaction (D140) |
| `fs_access` | pinned no-follow directory/file opens for session roots and plugin artifacts/reads (D129) |
| `transcript` | branch-only read-only SQL over messages, request usage and reasoning behind the gated SDK service; no native tool adapter or saved-database access (D92, D94, D98, D137, D147) |
| `tools` | dispatches ordinary names to shipped WASI components and third-party names to their loaded plugins; owns tool results, not native implementations. `tool_search` remains host MCP discovery (D147) |
| `standard`, `file_read`, `net/client` | protected scope-only delegation profiles; harness context/attachment reads and no-escape resolution; checked DNS/HTTP client helpers, none a native tool fallback (D147) |
| `net` | the command network (D79): `hello` reads a hostname out of a TLS handshake, `head` out of a `CONNECT` line or a `Host` header, `proxy` decides and carries a connection, `bridge` joins the proxy's threads to the one engine and the one audit log |
| `saddle-tools::diff` | guest-owned minimal line hunks of edited files, human-only and retained on replay; no native diff implementation remains (D146) |
| `goal` | a person's pinned goal for one conversation (D232, D233): `/goal` sets, shows or clears it, the `goal` tool reports plan/done/finish/blocked, the branch node and its prompt section, and the follow-up turns that keep the agent working until it reports the objective met or blocked |
| `context` | instruction files (`AGENTS.md`, `AGENTS.local.md`, `CLAUDE.md` fallback), read through the policy |
| `skills` | `SKILL.md` skills: discovery through the `read` gate, the prompt listing, `/skill:name` (D64, D67, D68, D69) |
| `ignore` | re-exports `saddle-ignore`'s matching (`.gitignore`, `.ignore`, `.fdignore`), shared with `skills` and the editor's completion; the searching itself happens in a guest (D68, D133) |
| `mcp` | the MCP servers a person declared in `config.toml` (`[mcp.<name>]`): the transport fields and their validation (D104), the `check` lines that compare them with the grants, `saddle mcp call` as the model's own path with no conversation around it (D111), a `decision` record for every call allowed or refused with the arguments hashed (D112), the answers to what a server asks — `roots/list`, `-32601` for sampling and elicitation, a re-read when a catalogue changes (D114) — the discovered OAuth sign-in with its tokens in `auth.json` (D115), and the bearer a call carries with one refresh and one retry when a token expires (D116), the stdio client — JSON-RPC over a sandboxed child's pipes, with a reply deadline and a bounded stderr tail (D107), or over a child a protected launch profile runs, which is the only way a server gets host execution and socket rights (D227) — the streamable-HTTP transport, whose every request is decided against that server's own narrowed net reach and recorded with the server named (D110), and the per-server deadline both transports enforce from the table's own `timeout` (D113), the prompt line per granted server and the label on whose words a result is (D120), `saddle mcp logout` (D121), the `/mcp` report, its restart, and its session-scoped disable and enable (D118, D123), the `exposure` word each table chooses — `deferred`, `direct` or `hidden`, with `codemode` refused by name (D117) — and its exact-name `tool-exposure` overrides (D122), a table defined or tuned in the workspace's own protected file, where an inherited server keeps what it runs (D228), and the registry that `tool_search` declares tools from, so nothing a server offers is in the prompt until the model asks (D108), with a declaration saved as a branch node so a resume, a fork or a `/tree` jump brings it back and a rewind forgets it — and restoring one re-checks the grant (D109) |
| `compact` | replacing the older part of a long conversation with a model-written summary (D33), of a session left alone (D77) or written while the turn carries on (D78); a compaction's summary and its reasoning are one collapsed block opened by ctrl+o (D124) |
| `store` | the saved conversations: a SQLite tree of messages per workspace (D53), imported from the older JSON Lines files once, with one row per model request recording what it used and which model answered (D94), and a `declared` node for what an MCP search declared on a branch (D109) |
| `output` | line-mode output: a terminal, or one JSON object per line for a program (D52) |
| `cache` | the cache-miss notice: one line to the user when a prompt is re-read at full price (D50) |
| `provider/` | the neutral conversation form, the Anthropic, OpenAI-compatible and Responses renderers (every other server is a `[providers.<name>]` table naming which one it imitates, D84), the built-in `litellm` preset and `[providers.<name>.litellm]` gateway mode (session/request headers, model-family prompt caching, `/v1/model/info` discovery, `/key/info` quota, streaming cost and `x-litellm-call-id` error correlation, D253), the cache-affinity key, headers, lifetime and originator, sent to OpenAI's own API and to the subscription backend (D100), and the WebSocket that backend is spoken to over, with the delta a kept connection allows (D101), its endpoint/authentication-bound reuse and completed-socket handoff (D102), and one HTTP recovery of a transient Responses stream failure before text or reasoning is shown (D125), OAuth login and token refresh (D85), the model list, the cached context windows and prices (D34, D36); reasoning is kept for every model and replayed in its original position (D95, D96), while Responses summary parts retain display paragraph boundaries and reasoning renders as Markdown live and on resume (D151), and the pictures one request may carry, older ones replaced by a note past the budget (D162) |
| `tui/` | the full-screen UI: app state, rendering (a prompt is markdown in the user's colour, D81; tables are fitted to the width, D83), editor, login (a key or an OAuth sign-in, D85; the searchable model picker `/model` opens, D88), selection (a drag copies the transcript's text or the open dialog's, D87, and a formula it covers as the TeX it was drawn from, D166), settings, `/transcripts` and `/resume` (the workspace conversation list with rename and confirmed deletion, shared with the manager switcher’s `t` shortcut, D248), `permissions` (the grants editor, D45), `tree` (the message tree, full screen, D54, D168; the branch ends have no default key and take one from `[keys]`, D169; a move that would leave replies behind asks before summarizing them, D167), `image` (drawing a picture: kitty and iTerm2, D59; a formula is pinned to its cells and the cursor is saved around every placement, D165; never where a menu or dialog is drawn, D161), `math` (a formula typeset by LaTeX-Rust or Typst and placed as a picture in the cells the layout reserved — a block's own rows at one image pixel per screen pixel, or one row of a line of text, on its baseline, D165 — sized to the text's lowercase letters and scaled by `[ui] math-scale`; `$…$` and `$$…$$` go directly to LaTeX-Rust, and a fence tagged `typst-math` goes directly to Typst (D247); no translation or cross-engine fallback; the source where it cannot be drawn, and presentation only — the stored text, a copy and the request a model is sent all carry the TeX, the copy in `\(…\)`/`\[…\]`, or in the fence that asked for it, D166), `status` (the `[ui] status` template, D36), `theme` (the colour roles, D71), `catppuccin` (the four built-in flavours, D76), `palette` (pi's role vocabulary, colour forms and the palette derived from the terminal, D72, D73), `terminal` (asking the terminal for its colours and its cell size, D73, D59), `syntax` (code blocks: syntect's grammars, nine roles, the theme's colours, D80), `themes` (the `/theme` picker, D74), `grant` (writing one change into this workspace's policy file, D45), `keys` (the few moves with no default key, read from `[keys]` in `config.toml`, D169), `files` (the `@` file-name completion's own enumeration, which is not an agent tool) and `browser` (opening the link a sign-in shows, D86, and clickable Markdown or bare web links in the transcript, D255) |

`crates/saddle/src/main.rs` dispatches subcommands (`tools`, `plugin install|list|call`, `run`,
`decide`, `check`, `tool`, `mcp list|auth|logout|call|serve`, `login`, `logout`, `session`, `manage`, `audit verify`) and
intercepts `__sandbox` before clap parses anything — that is the helper process path, and it must stay
first in `main`. `mcp serve` exports a selected shipped-tool subset over stdio (D221). The
experimental `claude-code` provider (D222) streams foreground turns through the official CLI with
the D213 protected profile and exact grant; its MCP relay dispatches in the current session.
Claude Code handles its own authentication and has host access, not Saddle sandbox confinement. `saddle mcp serve` exports explicitly selected shipped tools over stdio in its own
policy session (D221), for clients such as the official Claude Code CLI. It doesn't launch or
sandbox the client and doesn't connect to an existing Saddle conversation.

`saddle decide` (D216, D218) sends explicitly supplied stdin JSON to OpenAI `/decisions` or
TypeSafe `/systemone` and prints the native result without opening a session. The separately
selected shipped `decide` tool (D217–D218) uses the protected decision provider and only explicit
evidence and questions. It requires delegated `model-invoke` authority and does not switch the
chat model or act on the answers.

The ordinary tool names are `read`, `write`, `edit`, `patch`, `ls`, `find`, `grep`, `bash`, `run_binary`, `tasks`,
`fetch`, `websearch`, `agent`, `swarm`, `decide`, `session_query`, `config_help`, `plugin_help`, `saddle_check`, `turn_status`, `ask` and `goal` (`tools::NAMES`); each runs a
shipped WASI component chosen by the protected `[standard-tools]` table, and the binary holds no native implementation of any
of them (D146, D147). `config_help` is `docs/settings.md` compiled into a guest that imports only the
budgets snapshot, so its entry delegates no scope: `config_help = []` (D171); `plugin_help` is
`docs/plugins.md` compiled into the same kind of guest, `plugin_help = []` (D204). `ask` is the same shape —
`ask = []`: its guest owns the schema and the wording, while the person is reached through
`saddle:host/ask` and may always dismiss the question. That question is drawn as the end of the lead's
own transcript — never on a worker's transcript, a team board or under another modal — nothing is
ever covered, `pgup`/`pgdn` and the wheel still scroll while it waits, `enter` answers once it is in
view, a digit only moves the highlight and `n` opens a note; scrolled away it takes no answer key,
`end` brings it back, `esc` still dismisses it and `ctrl+c` still cancels its turn — and it waits for
the person with no deadline unless the protected `ask-wait-seconds` sets one, since a model may not
decide how long a person has to think (D197). `goal` is `goal = []` and the mirror image: the person
pins the objective for this conversation with `/goal <text>` — only they can set, replace or clear
it — and the tool reaches `saddle:host/goal` to plan the steps, mark one done with what it
established, report the objective met, or report that no further progress is possible. The objective
and steps are in the system prompt on every request, so a compaction cannot lose them, and they are
saved as a node on the conversation's branch so a resume brings them back and a rewind past `/goal`
forgets them (D232, D233). While a goal is open the session starts a follow-up turn after each of the
agent's turns that ended answered or cut at the output limit, whether or not it called a tool: the
work goes on until the agent reports the objective `finish`ed or `blocked` with a reason, or the
person clears it or sets another — a cancelled, failed, declined, step-limited or repeating turn
stops it too. `[goal] follow-ups` is an optional ceiling on one person's message (unset is no
ceiling, `0` is none, a count caps it) and `[goal] enabled = false` turns continuation off. A blocked
goal is reopened by the person's next message, a finished one is not. That is the session spending
its own requests, never a grant, and only the lead continues — a worker has its brief. The one name that is
the host's rather than a component's is `tool_search`, which is MCP discovery and decides nothing
(D108).
`saddle_check` reports the live session's local setup, grants and limits without the CLI check's
terminal probes or authenticated usage request (D202). Its `saddle_check = []` entry delegates no
operation scope, and only that shipped component can request the report.
`turn_status = []` gives the calling agent elapsed turn time, estimated context use, and already
observed provider quotas without making a provider request (D244). Call it with `{}` during a turn;
an unavailable quota is `null`, and any reported quota includes its observation age.
`agent` and `swarm` start and address **live workers** through the typed `saddle:host/workers`
service (D195), available only to those shipped components and decided as the agent's
`model-invoke`: ctrl+b in the TUI opens a page with the sessions in a list on the left and the
selected one drawn live beside it, plus rows for the team's **message bus** and its **shared command
queue** (D196); tab and the arrows move through the list, enter opens one to steer it,
`PgUp`/`PgDn` walk the selected transcript's turns and a board's full text, and interrupts or stops
one turn while the rest keep running. `d` removes a stopped worker from the overview without
deleting its transcript and the name can be reused (D261). `agent` also takes `enqueue`, `claim`,
`finish`, `queue` and `bus`: a claimed command is run by that member's own `bash` under its own
grants, and the queue only orders the work. Worker-to-worker sends add a short, coalesced bus notice
for the lead at its next model request, without starting an idle turn (D208). `bus` reads a snapshot;
do not poll it. Saved `post` is separate and sends no notice. `start` also takes `provider` and `model` as separate arguments — empty provider is the lead's
own, empty model is that provider's configured model, both empty keeps the lead's — and the
worker's `status` and the page name the provider and model in force. `start` can also take a numeric
`temperature` override for that worker alone; omit it to keep the selected provider settings (D259). A worker cannot send to the lead; when it comes to
rest (idle, interrupted or failed) the lead is handed a notice naming it — mid-turn at its next
request, or as an idle follow-up turn like a finished task's (D174, D195) — and answers with
`send`, which wakes the worker; `status` on a waiting worker says so. They also keep
D194's saved-branch `post`/`read` for findings that must outlive the team.
`patch` applies one apply-patch document across several files, deciding
every path before writing any of them, and refuses the whole patch if one is denied (D56).
`fetch` gets a URL that is already known and `websearch` finds one that is not: the request is carried
out by the **core** transport after the engine allows it, while the guest owns the schema, the parsing
and the presentation (D39, D82, D143), and both name their host in a `net` grant — `fetch`
the URL's, `websearch` the search host's, which is the provider's own (`search-url`, `api.synthetic.new`
for the built-in Synthetic preset) and Exa's (`api.exa.ai`, or `mcp.exa.ai` without a key) when the
provider serves no search (D82).
`fetch` may send headers — a secret belongs there, never in a query string — and the audit log records
the header names but never a value (D48). A command's own network is separate and reaches the proxy in
this process (D79), so `curl` in `bash` works where the grants allow it. Adding network access means
adding a `net` grant to the policy, never widening the sandbox allowlist. A grant is a hostname, a
`*.suffix`, or `*` for any public host (D40); a wildcard still cannot reach loopback or private space,
because that exemption needs a grant that names the address. `saddle tool <name> '<json>'` runs any one
of them as the agent through its shipped component and the gate, which is the most direct way to check a policy change by hand.

`saddle tools` lists shipped component digests; `saddle tools --config` prints the explicit protected
`[standard-tools]` delegation table without editing existing config. New defaults contain it; existing
configs must select their desired entries/scopes. No native fallback exists. Standard scopes select
only current parent reach, with per-tool D66 roles and the same manifest/delegation checks. Source
and precompiled artifacts are embedded by the package build; native bytes are never loaded from a
runtime-writable cache. Standard mutations read/guard preimages and publish minimal human diffs
accepted before effects; safe patch additions require absence.

`saddle plugin install/list/call` is the explicit third-party workflow; `docs/plugins.md` documents its
configuration, grants, SDK build and limits. Installation never enables a plugin or changes grants.
Harness observers and custom plugin events are separate channels and SDK registration APIs (D155).
The observer export needs `transcript-read`; custom publication/subscription need explicit
`event-publish`/`event-subscribe` grants held by the agent and delegated to the plugin. Only the host
constructs harness events. Custom events carry host-assigned publisher identity, exact subscriptions,
bounded queued delivery and the handler's own grants, never the publisher's. Hook-only plugins need
no tool export. `plugins/hooks` owns dispatch; reload clears pending events and rebuilds registrations.
D156 adds separate typed `veto`, `context-contribute`, `persist`, `model-invoke` and `ui`
interfaces. Vetoes only deny/abstain and fail closed; contributions append attributed branch items
with same-plugin corrections; private transactional KV is isolated by workspace/plugin identity.
Explicit model requests use host credentials and shared parent/plugin token and optional cost budgets;
failed or unmetered requests retain reservations. UI panels use closed widgets in labelled host frames,
not model messages, and rendering is read-only. `plugins/services` owns these host effects; the SDK's
`examples/features.rs` exercises their separate APIs. Each requires its own runtime delegation and
manifest ceiling. Reload preserves model spending and KV while clearing queued contributions/panels.
Persistent instances and automatic updates remain deferred; there is no repository auto-loading or
general plugin-to-MCP adapter. MCP
prompts, MCP resources, `codemode` and images in a tool result are refused rather than missing
(D119) — a boundary that is written down, not an omission.

OpenAI API-key sessions use published standard token prices for known non-tiered models when the
config and catalogue state none (D93); compatible servers do not inherit them. ChatGPT login uses
its subscription quota instead, not a fabricated API bill: `{quota}` shows each reported window's
remaining percentage and reset countdown (`5h`, `weekly`). `saddle check` includes absolute reset
timestamps. Usage GETs use refreshed OAuth and the same account headers as model requests.

Resource/presentation budgets are `[tool-limits]` in the protected user config (D145), not component
constants or grants. `saddle check` prints them and `/reload` updates host/guest snapshots without
repinning. `docs/plugins.md` lists every key/default. Keep budget defaults in `saddle-limits`; keep
permission checks independent, and do not add a hard-coded second ceiling in a guest or adapter.

Descriptors are bounded the same way (D226). A session raises Saddle's own soft `RLIMIT_NOFILE` to
the machine's hard limit, clamped to 65536, before it opens the audit log or the saved
conversations — `check` prints it — so the host's own work is never starved by a command's fan-out. A
command is capped at `[tool-limits] open-files` (default 4096) by `setrlimit` in the helper before
the platform sandbox is applied, and the proxy carries at most `net-connections` (default 64) at once across the
session and its workers, throttling by not accepting rather than by refusing: a spent budget is not
a decision, so it writes no audit record and fabricates no denial. `accept` failing with `EMFILE`,
`ENFILE`, `ENOBUFS` or `ENOMEM` is back-pressure and the listener keeps serving; it never ends the
loop, which is the bug D226 fixed. Neither number reaches a path or a host.

Every tool accepts optional `timeout_secs`, a positive integer total wall-clock deadline (D152),
including component work and host waits, without raising protected limits. A deadline the model set
is shown on the call's own block (`· 5.0s of 30s`, or `· 30s limit` when the call is not timed). The host consumes the
execution option unless the underlying schema already declares it. Expiry stops local execution and
returns a failed result; cleanup/restore/audit still finish, committed effects are not rolled back,
and remote MCP work cannot be guaranteed cancelled. Omission retains existing defaults.

`bash` and `run_binary` accept `background: true` to return a session-owned task id, and the
separate `tasks` tool then reports, stops or waits on it — `status`, `list`, `cancel` or `wait`
with `task_id` as appropriate (D153, D182, D258); `cancel` waits a bounded moment for the
process group to be reaped so its own reply says `cancelled` rather than `running` (D180). A finished
task keeps answering: `status`
reports its exit status and bounded capture until `exec-tasks` evicts the record, `list` says
`finished (exit 0)`/`cancelled`/`timed out` per task, and a running one never prints an exit line
(D179). The guests own these workflows; the additive `exec-tasks` SDK service is bounded by the
existing `exec` grant, and a task is held by the principal that asked — the agent, when a shipped
`standard-*` tool started it, so `bash` and `tasks` are one holder (D182). A task's completion
resumes the agent unless the launch said `wake: false`, and `tasks` `action: "wait"` arms one
later — `exec-tasks.set-wake`, additive, authorized and audited like inspect and cancel (D174). `wait` answers at once and never blocks the call, and a one-shot `saddle run` waits for a
task it will be woken by instead of exiting and killing it (D174). With wake enabled, do independent
work or end your turn; do not poll or call `wait`. After the completion notice, use `status` to read
the output. A call that runs no command names
its action and task in the transcript's header — `$ status task-7f3a` — because the header is the
call's detail and a poll has no command to show (D181).
D159 keeps running task launch blocks on the theme's pending background with a spinner and updates
them from host state at completion; a running `bash` call and each background task say how long they
have been going, the first from the frame's clock and the second from its own start (D172). Interactive TUI/line-mode sessions start one normal follow-up
turn for unconsumed completions from model tool calls when idle; active turns receive notices at
safe request points. This may spend a model request, but idle ticks and consumed notices never do.
Hook-only tasks do not trigger automatic model spending. Output still requires owning-tool access.
The TUI's `{tasks}` status field counts this session's running tasks, including unlinked ones;
the default template shows it only when the count is nonzero (D187).
Independent shell commands can overlap (D185). Sequence commands that edit the same files or
depend on the same build outputs; Saddle no longer locks the workspace. `timeout_secs` on a start
also caps task lifetime; polling cannot renew it. A background task keeps the exec deadline — the
`exec-seconds` budget or the `exec` grant's `timeout-secs`, whichever is smaller — unless it passes
`no_timeout: true`, which is valid only with `background: true` and never with `timeout_secs`: such a
task runs until it is cancelled or the session closes, and the one budget that can refuse it is
`task-max-seconds` (default `0`, no ceiling; a nonzero value refuses the request by name) (D224).
A foreground call always keeps its deadline, since the turn waits on it.
Inbound traffic reaches a sandboxed process only through a listener the `exec` grant declares by
name, address and exact port and a background task selects with `listen` (D225). The saddle process
binds that endpoint, records the bind once, and passes the listening socket in as descriptor 3 with
`LISTEN_FDS`/`LISTEN_PID`/`LISTEN_FDNAMES`, so the child accepts connections without ever creating,
binding or connecting a socket itself; the network namespace, the relay and the `net` decisions are
unchanged. Because the kernel completes each connection first, there is one decision per listener and
no per-peer policy: the reach is whatever the address implies, and `saddle check` lists the declared
endpoints.
In the TUI, `/tasks` opens a live list; use Up/Down to select and `c`, then `y`, to cancel a
running task. Escape backs out (D260). Line-mode `/tasks` still prints the list, and
`/tasks cancel <id>` works in either interface. Tasks stop
and are audited before policy replacement on reload and before session close. They do not survive
restart/resume; `exec-tasks` in `[tool-limits]` bounds retained records (16 by default). Never give a
monitor its own policy engine or let task ids lend another principal's output/cancellation reach.

`session_query` requires `transcript-read` in the agent grants. First-run defaults include it;
existing explicit `[agent]` tables remain as written, and `--revoke transcript-read` disables it for
one run. A bare grant covers every conversation of **this workspace**, which is the default; the
grant may name `sessions = "self"` to cover only the conversation in hand (D163). A query is against
one conversation — the one in hand unless an id or unique prefix from the `sessions` view is named —
including pre-compaction messages, through in-memory views including `calls(node,part,name,arguments,principal,ok)` (D194),
`messages(ordinal, id, role, text)`, `requests(ordinal, node, kind, provider, model, input,
output, cache_read, cache_write, cached, cost, reasoning_dropped, reasoning_tokens, at, after)` —
one row per model request, `kind` being `reply`, `summary` or `plugin`, `cached` 1 when the prompt came from
the provider's cache, `reasoning_dropped` the reasoning items the provider said it removed from the
prompt (D97), `reasoning_tokens` how much of `output` was thinking (D99), and `after` the ordinal
of the last message before it (D92, D94) — and `reasoning(ordinal, node,
part, text)`, one row per reasoning block, joined to `messages` on `ordinal` and in arrival order by
`part` (D98), and `sessions(id, name, title, model, updated, messages, forked_from, worker)` — `worker = 1` marks a
subagent's saved conversation, which is readable by id but kept out of `/resume` — the
conversations a query may name (D163). Only the prose is a row: an encrypted or redacted block is kept and replayed (D95) but
has nothing a query could read. That is what a poor cache hit rate is diagnosed
with: `SELECT provider, model, sum(cache_read), sum(input + cache_read + cache_write) FROM requests
GROUP BY provider, model` (D94). It never runs SQL on the saved database, grants filesystem
access to state, or permits transcript mutation (D92). Results are capped at 100 rows and 50 KiB;
SQL and execution are bounded too. A standalone `saddle tool session_query` has no active
conversation of its own, so it reports that unless it names one in the workspace.

## Plugin migration design contract

The harness and each plugin are built once. A plugin's SDK capabilities and directory reach are
controlled by protected runtime configuration and enforced by the core on every operation, not by
Cargo features, alternate guest artifacts or repinning after a permission change (D139). Binding an
SDK interface is not permission to access every resource it can address. Keep bindings, service
availability and operational authority distinct; if a current import/linking rule conflicts with
this contract, revisit that rule explicitly rather than designing a build variant around it.

Plugins own tool schemas, workflows and presentation. The core owns path resolution, permissions,
audit, sandboxing and privileged data/services. A filesystem plugin uses the same SDK functions for
workspace and configured external-directory paths; it must not select an authority mechanism or
carry another directory allowlist. Existing user configuration remains the source of those paths.
Standard plugins replace built-ins as parity and delivery land; no permanent implementation picker.

Before changing this boundary, state a user-visible acceptance case and test it with the same
compiled artifact: workspace access succeeds, configured external access is denied, a runtime
permission change enables it, and revocation denies it again, without rebuilding or changing its
digest. Cover principal isolation and unchanged exclusions as well. Passing implementation tests
is not evidence that an invented boundary matches the requested design.

## Commands

Building the executable requires Rust's `wasm32-unknown-unknown` target. Normal Cargo builds/tests
automatically build/componentize/precompile standard guests in a separate target directory. No
manual `target/*-plugin` preparation is needed for standard tests or end users (D147). A published
`saddle-standard` compiles from the committed snapshot in `crates/saddle-standard/artifacts/`
(D205); a workspace build warns when that snapshot no longer matches what it built, and
`SADDLE_STANDARD_SNAPSHOT=write cargo build -p saddle-standard` refreshes it — commit the result
with the guest change that caused it.

Use **`cargo nextest`** to run tests, not `cargo test`: one process per test, run in parallel, so a
test cannot see another one's state and a leak is caught here rather than in CI. On a suite this
size the wall clock comes out about the same as `cargo test` — the binary's 518 tests take ~2.6 s
either way, because a process per test costs what a thread saved — and the reason to use it is
everything else: `-E` filters by name, `--no-fail-fast` summaries, per-test timeouts and retries,
and isolation that makes a flaky test obvious.

```sh
cargo build
cargo nextest run                            # every suite, one process per test
cargo nextest run --bin saddle               # just the unit tests in the binary
cargo nextest run -p saddle-cap              # one crate
cargo nextest run -E 'test(/^tui::/)'        # by name, with nextest's filter expressions
cargo fmt --all --check                      # must stay clean; no rustfmt.toml, so defaults apply
cargo clippy --all-targets                   # must stay clean
cargo dylint --all --workspace -- --all-targets  # source style lints; needs its pinned nightly
cargo deny check                             # dependency policy: advisories, licences, bans, sources
cargo audit                                  # the same lockfile against RustSec alone
cargo publish --dry-run -p saddle-cap        # packages, builds and verifies one tarball
```

Publishing runs bottom-up in the order D205 lists (`saddle-ignore`, `saddle-limits`, `saddle-wit`,
`saddle-cap`, `saddle-policy`, `saddle-sdk`, `saddle-sandbox`, `saddle-tools`, `saddle-standard`,
`saddle-loader`, `saddle-cli`), because a crate whose dependency is not in the index yet cannot even
be packaged: its requirement resolves against the registry and the package needs a lockfile. A dry
run proves the tarball; the upload is a person's, with their own token. A session can run it itself
through a `run-binary` profile that names `cargo`, holds `$CARGO_HOME` in `read` and claims its
registry cache and lock files in `write` (D206), so the token never enters the environment of a
sandboxed command. crates.io allows five new crates per ten minutes, so a `429` between rounds is
expected rather than a failure; the reply names when to retry.

The development profile carries no debug information (`[profile.dev]`: `debug = 0`,
`strip = "debuginfo"` in the root manifest), because no debugger is ever attached: a panic's
backtrace names the functions it walked and not their lines, while `debug-assertions` still applies.
Add `CARGO_PROFILE_DEV_DEBUG=1 CARGO_PROFILE_DEV_STRIP=none` for the session where a line
number is what the investigation needs.

`cargo deny` and `cargo audit` are separate installs — `cargo install cargo-deny cargo-audit
--locked` — and neither is a dependency of the build. They decide what the workspace will accept
from the registry (D200): `deny.toml` at the root is the gate, `.cargo/audit.toml` repeats only its
advisory part so both tools read RustSec's database with the same exceptions. Advisories —
vulnerable, unsound, unmaintained and yanked alike — are errors, as is a crate from a git repository
or a second TLS or git implementation. The allow-list of licences is closed: a new licence fails the
check, and the answer is a decision in `docs/plan.md`, not a line in `deny.toml`.

Both fetch RustSec's advisory database on every run, so each wants the network. Nothing in the tree
runs them for you: a person runs them before a release and after a dependency changes. The
workspace crates are published (D205), and the `version` beside every `path` requirement is what
makes it a registry requirement, which is what lets `wildcards = "deny"` mean what it says. An advisory that cannot be fixed from this
repository is ignored by name with its reason in `deny.toml`, and the same id goes into
`.cargo/audit.toml` — the two lists are kept in step, and a warning that an entry is unused says it
is time to remove both. Duplicate versions are warnings, not failures: the pinned wasmtime (D14)
and typst (D165) lines carry their own, and a duplicate outside them is meant to be read.

`cargo dylint` is separate from Clippy: install
`cargo-dylint` and `dylint-link` once, and the pinned `lints/qualified-paths/rust-toolchain.toml` is
fetched by rustup on first use. It checks the workspace with that nightly, guest builds included, so
`wasm32-unknown-unknown` must be available for it too. The lint library’s own tests also use
its pinned nightly: run `cargo nextest run` from `lints/qualified-paths`. The main workspace
stays on stable.

`nextest` is installed at `~/.cargo/bin/cargo-nextest` (0.9.146). Three differences from
`cargo test` are worth knowing:

- **Doctests are not run** — nextest runs test binaries, not rustdoc. Nothing here documents a
  runnable example in Rustdoc (D198), so nothing is missed today.
- **One test is one process**, so a test that relies on state another test set up will not see it,
  and `-j`/`--test-threads` is how many run at once rather than how many share a process. It is
  also why a test that leaks a global (an `std::env` variable, a signal handler) passes under
  `cargo test` and fails here.
- **A failure stops the run** unless `--no-fail-fast` is given, so use
  `cargo nextest run --no-fail-fast` to see every failure in one pass.

`crates/saddle/tests/agent.rs` needs loopback `socket()`/`bind()`. D79 lets it run when the command's
network namespace is available; the no-network fallback cannot run those tests. Diagnose the actual
failure rather than assuming every failure in `saddle::agent` is environmental: mock HTTP parsing or
fixture failures are code defects. The mock serves startup catalogue GETs separately from canned
model POSTs (D34), and every fixture uses throwaway home, config and state directories.
One binary at a time is `--lib` or `--test <name>`, as in
`cargo nextest run --test cli`; the binary's own unit tests are `--bin saddle`.

There is no CI config in the tree, no `rust-toolchain` pin and no `rustfmt.toml`. Edition 2024,
`rust-version = 1.100`. All dependencies are declared in the root `Cargo.toml` under
`[workspace.dependencies]` and referenced per crate as `dep.workspace = true`; add new dependencies
in the root, not in a crate manifest.

Do not pass `--offline`. It is no longer needed: a command has a network of its own (D79) and reaches
the crates.io registry through the proxy when the session's `net` grants allow it — which is how
`syntect` arrived (D80). Checked, not assumed: a crate that was not in the cache was added, fetched,
compiled and run without it, and `cargo update --dry-run` read the index.

Dropping it does not make a build depend on the network. Cargo touches the index only when something
is missing, so a build whose dependencies are all present needs no network at all — checked by
building and running the suite with the proxy pointed at a dead port, which succeeded. `--offline`
therefore buys nothing on the ordinary path, and it turns a genuine dependency problem into a
confusing one: a `--offline` build fails with "no matching package" when the real answer was one
download away.

Keep it in your pocket for the case it is for: a session whose grants do not include the registry, or
a machine with no network at all. There an ordinary build still works — nothing is fetched — but a
dependency that is missing fails after about ten seconds of cargo retrying with a connection error,
where `--offline` says `no matching package` at once. That is the only thing it improves. The registry
is still the only place a crate comes from — nothing here is fetched by hand.

An online build leaves `Cargo.lock` alone when the requirements are already satisfied; `cargo add` and
`cargo update` write it, so check `jj diff --stat` after those, as for any scripted edit.

### Running the binary by hand

`saddle` writes first-run defaults into `$XDG_CONFIG_HOME/saddle` and its state into
`$XDG_STATE_HOME/saddle`, where `sessions.db` (D53) holds every saved conversation. Under a sandboxed agent both default to `~/.config` and `~/.local/state`,
which are outside the granted roots, so the process dies with `Permission denied`. Point them at a
writable location:

```sh
XDG_CONFIG_HOME=/tmp/saddle-try/config XDG_STATE_HOME=/tmp/saddle-try/state \
  cargo run -q --bin saddle -- check
```

`--bin saddle` is required: the workspace has two binaries and no `default-run`. `saddle check` is the
cheapest way to see the resolved roots, the grants in force for the working directory, the
effective grants, whether that policy has been reviewed, whether `exec` is available on this kernel,
what network a command will get (its own namespace, or none), the context window and price in force
for the configured model, and what its prompt cache will be told — the key and session headers, the
lifetime, the WebSocket and the originator, each of them conditional (D100, D101).

To change what every workspace allows, edit `[agent]` in `config.toml`; to change one workspace, edit
its file under `policies/` — what it sets replaces the base grant for that scope, narrower or wider,
and takes effect in the next session. `--grant`/`--revoke` do it for one run, and `--profile`/`/profile` pick one of the config's named
grant sets for a run or a session without editing anything (D175). `/permissions` in the TUI edits the same file, and `a`
there adds a grant by typing what it is (`net <host>`, `root <name>`, `exec`, …); it is a person's
tool and no tool exposes it (D45, D46), and a change there applies at once, with the model told on
its next request (D47). Editing `saddle.toml` in a repository has no effect (D42, D43).
`/login` picks a provider and stores its credential: a key typed in, or — for a provider that
authenticates with OAuth — the device flow, with the code on screen while a background thread polls;
the code is put on the clipboard as it arrives, the link is underlined and opens the person's
browser on a click or `o`, and `c` copies it (D85, D86). It chooses for the session it is run in and
stores the credential, and writes nothing else to `config.toml` except the `[providers.<name>]`
entry a server added there needs to exist at all — the default is `ctrl+s` in the model list (or
editing the file by hand), and nothing else the interface does (D91). `saddle login <provider>` and `saddle logout <provider>` are the same thing
without the interface, and `check` says whether the provider in force is signed in.
TypeSafe is a decision-only exception (D219): `saddle login typesafe` and its `/login` entry store an
API key for decision requests without entering the chat-model picker or switching providers.
`/model` with no name is a searchable list of what **every** configured provider serves — each entry
naming its provider, filterable by provider as well as by name — with the provider and model in force
named above it and highlighted in the list; `/model <name>` switches straight to one (D88, D89).
Either way the choice is this conversation's, recorded with it and **not** written to `config.toml`,
so `ctrl+s` in the list is the only thing that changes what a new session starts with: it saves both
the provider and the model (D91).
A resumed conversation therefore comes back on the model it was using, whatever the default has
become since, and two sessions in one directory keep their own models — `/reload` and a hand edit of
the file re-read the settings but never switch provider or model (D91). `/login` ends on the same
list, so a model is chosen the same way whether or not the credential was just entered.
`/skill:<name> <request>` loads a skill's instructions into the conversation followed by the
request, in the TUI and in line mode, and is the only way to reach a skill marked
`disable-model-invocation` (D69). `/goal <text>` pins a long-running goal to the conversation in
both, `/goal` shows it and `/goal clear` stops it; the agent reports plan/done/finish with the `goal`
tool and cannot change the objective (D232). `/reload` reads the instruction files and skills again and rebuilds the
prompt, and re-reads the settings and the theme, so a change made mid-session is picked up without
restarting (D70). `/theme` lists every theme with the highlight previewed on the whole screen — escape puts back the
one that was in force — and `/theme <name>` switches straight to one and saves it (D74); colours are
`[themes.<name>]` tables of roles in `config.toml`, named as pi names them, and the renderer names no
colour directly (D71, D72). A colour is an ANSI name, `#rgb`, `#rrggbb`, `oklch()`, `okhsl()`, a
palette index, a `vars` entry, or `""` for the terminal default; `theme = "light/dark"` picks by
the terminal's answer (or `COLORFGBG`), and `--use-theme` chooses for one run. Every role pi defines
is understood; one for something this interface has no element for is carried and paints nothing. The
four Catppuccin flavours are built in (D76): `catppuccin-latte` is for a light terminal and the other
three for a dark one, and the picker says which. `theme = "system"` asks the
terminal for its own colours at startup (OSC 10/11/4, 100 ms) and derives every role from them with a
WCAG contrast floor, falling back to ANSI colours if it answers nothing (D73). The terminal is asked
**once, before the screen is taken over** — never from inside the interface, where reading a reply
means owning stdin and raw mode, and turning raw mode off leaves every keystroke echoed and the
interface deaf to all of them (D75). Code blocks are
highlighted by `syntect` — with `two-face`'s grammar set, which is bat's — and the scope it reports is
mapped to nine roles whose colours are the theme's `syntax*` ones, so a theme paints code too and no
colour reaches the renderer from anywhere else (D80, D71).
The context is compacted three ways (D33): synchronously when it would overflow (`[compaction]
auto`, `reserve-tokens`, `keep-recent-tokens`), **in the background** at `background-fraction`
(three quarters by default) while the turn keeps generating (D78), and **when the session has been
left alone** at `idle-fraction` (half) for `idle-seconds` (D77). Both of the last two are `/settings`
rows and a `[compaction]` switch, because each spends a request. A background summary is silent until
it lands, and is discarded if the conversation changed while it was written. Neither feature exists in
pi or opencode, so there is no reference behaviour — `docs/plan.md` is the specification.
A compaction summary is collapsed in the transcript like a tool's output — five lines and a note,
its first when done and its last while it streams, with ctrl+o showing all (D124).
While a turn is running, `enter` **steers**: the message enters the conversation at the next request,
after the tool results the turn is waiting on, and the model answers it before the turn ends;
`alt+enter` **queues** it instead, for after the turn (D149). A steered message is an ordinary user
item on the branch, so a resume replays it in the order the model saw it.
`/thinking` (or shift+tab) changes the reasoning effort for the session (D57); `--effort <level>`
(alias `--thinking`) overrides a provider's configured effort for one run, headless or interactive,
without rewriting `config.toml`, and `default` clears it (D262). Claude Code accepts `low`,
`medium`, `high`, `xhigh`, `max` or `ultracode` in its `effort` setting or `--effort` and Saddle
passes the level to the CLI as `--effort` (D263); `/name` and
`/session` name and describe it (D55), and escape twice on an empty prompt opens the message tree (D54), where a prompt can be sent again to
make another branch; `/clone` copies the branch into a separate session instead. `/new` (or `/clear`,
the same action under its old name) starts a fresh conversation in this workspace: the transcript, the
spend the status line shows and the context estimate all begin again, the last conversation stays in
`/resume`, and the session id and audit log carry on because they belong to the run (D90). There is no
trust step (D44): nothing the agent runs can write a policy file, so `saddle check` is the whole
review.

## Committing

This is a Jujutsu repository (`.jj`, no `.git` working tree). Commit with `jj` after each change —
`jj commit -m "<lowercase sentence>"` or `jj describe -m "…" && jj new` — so the work is one
described change rather than an undifferentiated working copy. Never rewrite or abandon another
person's changes to tidy the history; a decision the change adds goes to `docs/plan.md` §3 in the same
commit.

## The invariant that must not be broken

One capability representation, in `saddle-cap`, lowered three ways (plan §5):

1. to the interface set a component may import and export, checked before instantiation;
2. to per-call decisions in `saddle-policy`, for every host call and every built-in tool call;
3. to a sandbox spec for child processes at `exec`.

Anything that gives one of the three its authority from a second source is the failure this project
exists to prevent. Two concrete consequences worth restating, because they are the easy mistakes:

- The exec sandbox spec is *derived* from the same grants as the policy decisions. A principal without
  `net` must not reach the network through `curl` in a child process: the child's namespace has no route
  out, and the one door it has leads to the host proxy, which decides every connection against the same
  grants (D79). The ring is load-bearing — a child that could open a socket outside that namespace would
  reach the internet with no decision at all. D213 host execution is a separate opt-in through
  an exact named `run-binary` grant; it does not change `exec` or any component sandbox.
- **A tool's path is a location under a root; a sandbox list is not a grant** (D65). The file tools
  decide over `roots` (the workspace, `tmp`, `[roots]`): a path is mapped to the root containing it
  and the grant on that root decides, so a path outside every root is refused as unaddressable.
  `[sandbox] read`/`write` and the include rules are what a **child process** reaches under
  the platform sandbox — one list per process, no per-call decision and no record per access — so
  they must never widen `read`, `ls` or `grep`: that would be a second source of authority for a
  decision.
  `bash` therefore reaches more than the tools (`~` minus the withheld stores), which the prompt
  states in those words. Shared read-only content (`~/.agents`, a toolchain) must not become a root,
  because a root is nameable by any workspace policy. Content the harness chooses — the global
  `AGENTS.md`, an attachment — is host-read with no root at all; a skill is not, since `read` loads
  it (D67).
- No tool is privileged. Shipped tools run as bounded component principals, so each passes
  through the same engine, the same audit log, the same budgets and the same sandbox as a third-party
  plugin call (D17, D126, D139): a `[standard-tools]` entry selects a fixed shipped component and the
  operation scopes in it delegate the agent's current reach, never reach of their own. `ls`, `find` and
  `grep` decide and log one read of the directory they start from, then filter everything beneath it
  through the same policy without a record per file, so an excluded file is skipped rather than shown
  (`crates/saddle-tools/src/search.rs`).

A **skill** (D64) is instructions and never authority: its `allowed-tools` is ignored, because a
pre-approval written by whoever wrote the skill would be a second source of authority. A skill is
loaded with `read` on its `SKILL.md`, and there is no tool of its own (D67): discovery reads through
the same gate, so a refused skill is never advertised. The audit's `skill` records are what a
session offered and what was loaded, each with a hash.

Deny is the default everywhere: a decision is a lookup over grants, with no ordering, no fallthrough
and no deny rules. A grant may carry a `why`, which `saddle check` shows and the audit log records; it
is optional (D41). Exclusions live inside the grant they narrow (D22).

## Decision log

Decisions are numbered from **D1** in `docs/plan.md` §3. That section is the source of truth.
Read the relevant decisions before editing a module; they usually explain why the obvious
implementation is wrong.

- New behaviour cites a decision. If none covers it, add a decision to `docs/plan.md` (or a bullet to
  §8 Deferred) in the same change.
- Do not renumber or reuse decision numbers — they are cited across the codebase. Superseding a
  decision means adding a new one that says so.
- §9 Known risks lists the shortcuts that look tempting here. An argv matcher for `exec` is the main
  one: it works until a plugin writes a Makefile.

## Conventions the code follows

- Imports go at the top of the file, and nothing is written inline. Writing `use std::fs;`
  inside a function, or `crate::tui::login::Purpose::Model` in the middle of an expression, is what
  this line forbids: the module gets one import block, and a name used below it is spelled plainly.
  Where two modules bring in the same name, both are imported with an alias that says which is
  which (`Row as PermissionRow`), rather than one of them being qualified where it is used. A test
  module's imports belong at the top of that module. `#[cfg(test)]` on an import is how a
  test-only name stays out of the binary. All crates inherit the workspace lints (D148): rustc's
  `dead_code` and `unused_imports`, and Clippy's `absolute_paths`, `items_after_statements`,
  `wildcard_imports` and `single_component_path_imports`, all denied. They catch a glob import, a
  path qualified with a leading module name, an import after a statement, and an item nothing
  reaches — `host_interfaces` was the last of those and its own test kept it looking maintained.
  None of them sees `crate::`, `super::` or `self::` written inside an expression, so that shape is a
  Dylint lint: `lints/qualified-paths`, declared in `[workspace.metadata.dylint]` and run with
  `cargo dylint --all` (D148). It is outside the workspace members because it needs the nightly its
  own `rust-toolchain.toml` pins, which is the lint's requirement and not the project's. An
  `#[allow(dead_code)]` is for an item that must exist without being read — a colour table, a field
  that is there so a file parses, a fixture one of two test binaries uses. Use an attribute `reason` when an explanation is
  needed. New crates must set `[lints] workspace = true`.
- Rust source has no comments, including Rustdoc (D198). Use clear names, explicit control flow,
  and tests for examples. Put API guidance in Markdown and design rationale in `docs/plan.md`.
  The `no_source_comments` lint denies Rust comment tokens; strings containing comment markers are unaffected.
- `anyhow` with `bail!`/`Context` in the `saddle` binary crate; typed `thiserror` errors in the
  library crates.
- Messages are lowercase sentences. Host errors are prefixed `saddle:` by `main`; policy denials are
  `ToolOutput::denied`, which renders as `denied: <one sentence explanation>` and is returned to the
  model as an ordinary failed result, never as a host error. Keep both shapes stable — tests and the
  system prompt depend on them.
- No `unwrap()` or `expect()` in non-test code. Both are fine inside `#[cfg(test)] mod tests`.
- Tests: unit tests go in a `#[cfg(test)] mod tests` block at the bottom of the file they test.
  End-to-end tests go in `crates/saddle/tests/`, build against `env!("CARGO_BIN_EXE_saddle")`, and
  run the real binary in a `tempfile::TempDir` workspace with throwaway `XDG_CONFIG_HOME` and
  `XDG_STATE_HOME` — never against the developer's real config or state.
- `crates/saddle/tests/cli.rs` covers the gate through the binary (policy layering, denials, the exec
  sandbox, network grants, the audit chain). `crates/saddle/tests/agent.rs` drives the model loop with
  a mock provider that answers catalogue GETs and model POSTs over a loopback `TcpListener`; those
  tests need `socket()`/`bind()` to be permitted. A bind permission error is environmental; other
  failures still need investigation. They use a throwaway home as well as config and state.
- `crates/saddle-sandbox/tests/confinement.rs` re-executes its own test binary as the probe
  (`SADDLE_SANDBOX_PROBE`). It needs real Landlock on Linux, and skips or fails on kernels below ABI
  3; on macOS it needs Seatbelt and exercises the profile, proxy, listener and named-launch paths.

## Rules with security consequences

Treat these as load-bearing, not stylistic. If a task appears to require changing one, stop and ask
rather than loosening it.

- **The policy is not in the tree.** The base grants are `[agent]` in
  `$XDG_CONFIG_HOME/saddle/config.toml` — with one of its `[profiles.<name>]` sets layered on it by a
  top-level `profile = "…"`, swapped for one run or one session with `--profile`/`/profile`
  (D175, D176); a layer may subtract one list entry with `-name`, resolved by `saddle_cap`'s merge
  before anything is parsed, so it is a layering form and never a deny rule (D177) — and a
  workspace's own are `policies/--<path>--.toml` beside it
  (D63), layered on the base (D42, D43); each grants file carries a `workspace = "…"` line and a
  session refuses one that names a different directory, since the filename encoding is lossy. A `saddle.toml` in the repository is not read and a session
  says so once. A workspace file may narrow or widen a base grant: it is the authority for that
  directory, and only a person can write it. `--grant` and `--revoke` change the grants for one run
  without writing anything. Never move authority back into the workspace: neither Landlock nor
  Seatbelt can carve a path out of a granted root, so a policy file there would be writable by any
  command — which is why D42 put it in the config directory, where no root contains it and the
  kernel protects it. A
  `saddle.toml` in the tree is not read, and D178 deleted the snapshot/restore that once guarded it.
- **Nothing inside a root is reserved: a grant is a grant** (D178). `.git/config`, `.git/hooks` and
  jj's in-tree config are ordinary files in the workspace, and `git` and `jj` write them as ordinary
  work — `git remote add`, `git submodule add`, `jj`'s own setup — so a rule that undid those writes
  punished the person, not an attacker. `write` and `bash` now answer the same question the same way:
  the grant on the root that contains the path. Do not reintroduce a special case inside a root; a
  path that must be unwritable belongs outside every root or behind the mount view in `docs/plan.md`
  §8, which no tool or command can write through. (D42's move of the policy out of the tree is
  unaffected: it is not inside any root, and the kernel refuses it.)
- **Symlinks.** A path is decided on both the requested path and the resolved one, including dangling
  links; either denial refuses the call. A link to an absolute path is refused. Resolution goes
  through cap-std (`openat2` + `RESOLVE_BENEATH`), so `..` and symlink escapes are closed.
- **`exec` writes what its grants reach.** Neither Landlock nor Seatbelt can exclude a path beneath
  a granted root, so a command writes everything under the roots and `[sandbox] write` entries its
  grants name, `.git` included (D178). There is no restore afterwards; a command's effects are its
  own.
- **Exclusions do not bind `exec`.** An `exclude` pattern narrows built-in tools and plugin host
  calls only. A secret that must stay unreadable belongs outside every root.
- **A command can look at a path it cannot open.** Landlock decides what a path may be opened,
  created, removed, renamed, executed or truncated for; `stat`, `chmod`, `utime` and `setxattr` are
  outside every ABI (plan D19, §9). The macOS Seatbelt profile deliberately leaves the same metadata
  operations available so the platforms agree. A sandboxed command can therefore tell that an
  ungranted file exists and change the mode or times of one it owns, so a secret has to be somewhere
  the user cannot traverse at all, not merely outside every root. On Linux the fix is the deferred
  mount-namespace view, and it must be built before the landlock ruleset is applied; do not try to
  block `stat` in seccomp. On macOS a mount-namespace equivalent is also deferred; Seatbelt is not
  being asked to hide metadata.
- **Provider keys never reach a child.** Every variable that may hold a key is stripped from the
  environment a sandboxed command inherits, even if the `exec` grant names it.
- **State and config directories are outside every root**, so neither the agent nor a sandboxed
  command can read the audit log, `auth.json`, earlier transcripts, or the policy
  files that govern them. A root that contains the state or config directory is refused.
- **No workspace is invalid, but some need an allowance** (D60). A workspace that is, or contains,
  the home or config directory puts every credential in reach, so a session there is refused until
  `saddle session allow <id> --workspace <path>` has been run for that session id by a person. The
  allowance outlives the session so it can be picked again: `saddle session list [filter]` shows
  them and `--session` takes an id, a unique prefix or a list number, so an id is never memorised.
  An allowance is a bearer permission, so session ids are random rather than a clock and a pid.
  `saddle session pending` lists the ids waiting, `saddle session revoke <number|prefix>` withdraws
  one, `check` reports the same thing without refusing, and `allow-sensitive = true` in the user's
  config skips the check for a machine with no secrets. A project inside home is fine.
- **A command's file access is an enumerated list, not a fixed set of roots** (D62, D160).
  The implicit includes enumerate only `~/.cargo`, `~/.rustup` and `~/.config`, not all of home.
  Cargo credential files and known credential/browser stores inside `.config` are withheld, as
  are Saddle's protected config/state paths. Implicit symlink bases are skipped. Pictures,
  Documents, unrelated checkouts and other dot-directories need explicit command paths or grants.
  `include-defaults = false` disables the built-in includes; custom include rules remain explicit
  authority. An explicit home include remains broad and, with defaults enabled, retains its prior
  merged credential exclusions; overlapping implicit child rules must not undo those exclusions.
  Configuration directories can still contain secrets beyond the known stores: these defaults
  do not claim otherwise. `check` prints the resolved `exec reads`, also listed in the prompt.
  A directory that contains a withheld path is expanded rather than granted, and protected paths
  are withheld regardless of patterns. Same-base rules merge exclusions. Toolchain directories
  never become policy-addressable roots: protected `[sandbox] read`/`write` entries name paths.
- **A `[sandbox]` entry is a claim, not a pattern** (D66). It may be a bare path — a sandboxed
  command's indirect reach, which is all any entry meant before — or a table that adds `tools`, the
  file tools that may name that directory directly. Tool-visible directories are not roots and no
  policy can name one; `check` lists them separately. An entry that names, contains or sits inside
  the state or config directory is refused, and a misspelt tool name is an error because the file
  tools run in saddle, with no kernel behind them.
  D158 permits these claims in the same protected workspace override file as `[agent]`,
  `[plugin]`, `[launch-profiles]` and `[mcp]`: `$XDG_CONFIG_HOME/saddle/policies/--<workspace-path>--.toml`.
  Its matching canonical `workspace` line is required for sandbox lists, launch profiles and mcp
  servers. There is no separate session override file;
  D157's session-specific source is superseded and no longer read. `[sandbox]` allows only `read`
  and `write`. A list of `+path`/`-path` entries modifies the inherited global list; an unprefixed
  list replaces it, and omission inherits it. Mixed lists and operators in global config are
  invalid; reload retains the entire previous setup on error. Unknown workspace sections are
  rejected. Override files/directories cannot be symlinks. List subtraction is not a deny rule and
  cannot carve a hole in a parent claim or change workspace/tmp grants. All sessions in the
  workspace use this file; `check` names it and audits record its hash and effective command lists.
  Neither an entry nor its source is an agent-editable grant mechanism.
  `~/.agents` is built in (`read`, `ls`, `find`, `grep`) unless `tools-defaults = false`, and an
  entry for the same directory adds to it instead of replacing it. A symlink inside one of these
  directories is followed, which no root allows, but only to another declared entry: otherwise a
  link would reach the policy (D16).
  `saddle check` shows `tool paths`; `saddle tool read '{"path":"~/.agents/…"}'` is the by-hand test.
- **Launch profiles are separate definitions, not ordinary sandbox paths** (D184). They are
  inspected by `saddle check` and invoked by `run_binary`. The protected workspace file can override fields:
  omitted fields inherit, supplied lists replace, and `[]` clears. An inherited executable cannot
  be overridden. The separate `run-binary` grant names an exact profile and can be layered or
  revoked independently of `exec`. Protected `helpers` are exact trusted executables (D186),
  not implied by read paths; `allow_children: false` narrows a call to the initial executable.
  Explicit entry points and helpers can be user-installed but must be outside agent write reach
  (D188). `verify-sha256 = true` opts a profile into session-baseline checks for its entry point
  and helpers; reload does not refresh an existing baseline (D189). Launch profiles resolve
  configured `executable` and `helpers` symlinks once per session before the no-follow launch,
  checking both the link and its resolved target against protected and agent-writable paths (D223,
  D254). Do not add these paths to
  roots, file-tool access, or the ordinary exec sandbox. Named launches read the current workspace
  by default; `read-workspace = false` opts out without changing the extra `read` list (D190)
  and `write-workspace = false` removes the D193 write claim. A `write` list names the directories
  and single files one profile may write outside the workspace, for a tool that keeps its own cache
  and lock files there (D206); it is refused when it touches Saddle's config or state, and it never
  adds an executable. The launch's
  cwd is that workspace while either claim is held, so a repository tool finds its repository; a
  profile holding neither starts in a private launch directory (D184).
  `ssh-hosts` narrows named-launch CONNECT tunnels on port 22 to exact hosts, and each tunnel
  still needs a delegated `net` grant with `scheme = "ssh"` (D192). `unix-sockets` independently
  caps outbound Unix stream tunnels at exact paths, each requiring a matching delegated grant
  (D207). The separate `unix-listen` profile field grants socket-node creation under existing
  directories, with Unix stream and sequenced-packet listeners in a private network namespace
  (D209). It adds no outbound connects, descriptor passing or ordinary writes, cannot be combined
  with outbound proxy lists, and changes neither ordinary `exec` nor `no_new_privs`. On macOS the
  same declaration is enforced by Seatbelt socket-node rules in those directories, with no network
  namespace. A listening profile can set `preserve-primary-gid = true` to keep the launch’s existing
  primary GID number inside the Linux namespace without mapping any extra identities (D210); macOS
  has no user namespace and already inherits the primary GID. A protected profile can instead set
  `execution = "host"`
  (D213): exact grant and literal argv still apply but the program and descendants have normal
  host access. This is not a sandbox claim and does not change the scope of any plugin or `exec`.
- **`exec` is Linux or macOS**, never a second source of authority (D251). Linux needs landlock ABI
  3 as a hard requirement. A command there has a network of its own (D79): a user and network
  namespace with no route out, a relay on its loopback, and a proxy in this process that decides every
  connection with the same engine, audit log and `net` grants as `fetch`. The name is read from the
  bytes a client sends (server name extension, `Host` header, `CONNECT` line) and a connection that
  names no host is refused, because a grant names a host and an address is not a name. `AF_UNIX`,
  `AF_PACKET`, io_uring and `setns` stay refused for the command — a network namespace does not
  confine `docker.sock`. If the namespace cannot be made the command gets no network at all, which
  is the pre-D79 behaviour and is strictly narrower. On macOS Seatbelt denies direct network
  operations and allows only a per-command ephemeral loopback relay to the same proxy; there is no
  network namespace, so the relay's port is on shared host loopback and the Seatbelt rule is what
  confines the command to it. Do not add hosts or paths to the sandbox allowlist to make a test pass,
  and do not let the relay learn a protocol: it copies bytes so that a new protocol needs no new code
  there.
- **Every allow and every deny is audited** (D10) with the resolved arguments: a path as
  `root:relpath`, a command as `argv` plus `cwd`, a request as method and a URL whose query values
  are replaced with `key=…`. D24 also lists byte count and content hash for a write, so check both
  the spec and `Request::args` when adding a host call. `saddle audit verify` must keep passing over
  the record shape it produces.

## When you cannot do something

If a task needs authority the policy does not grant, say which grant it needs and stop. Do not look
for a way around the gate, and do not try to write the policy that governs you — it is outside every
root, so the kernel refuses it, and it is a human's file to change (D42). The harness cannot
renegotiate its own policy.
