# Saddle

A coding-agent harness in Rust. It runs a model loop against Anthropic, OpenAI-compatible or
Responses providers, and gives the model a small, fixed set of tools whose authority is an explicit
set of grants: every file read, write, command, network request and plugin call is decided before it
happens and recorded in a hash-chained audit log. Deny is the default.

`CONFIG.md` explains what every configuration feature is for, what it can and cannot do, and where
its boundaries are. `docs/settings.md` is the key-by-key reference (also returned by the
`config_help` tool inside a session), `docs/plan.md` is the design document and
`docs/plugins.md` is the plugin and tool contract (returned by the `plugin_help` tool).

## Install

Requirements:

- Linux for the Landlock command sandbox (ABI 3+; named launch profiles need ABI 6), or macOS for
  the Seatbelt backend. macOS has no network namespace, seccomp or mount-namespace view; the
  command gets proxy-only networking and the platform differences are documented in `docs/plan.md`.
- Rust 1.100 or newer with the `wasm32-unknown-unknown` target, which builds the shipped WASI tools.

```sh
rustup target add wasm32-unknown-unknown
cargo build --release
install -m 0755 target/release/saddle ~/.cargo/bin/saddle
```

`cargo build` builds, componentizes and precompiles the standard tools automatically; nothing else
needs preparing. `cargo nextest run` runs the test suite. On macOS the helper applies a generated
Seatbelt profile; `saddle check` reports the active backend and what its network can reach. Changing a standard tool also changes the
committed snapshot a `cargo install` build compiles from: the build says so, and
`SADDLE_STANDARD_SNAPSHOT=write cargo build -p saddle-standard` refreshes it.

From crates.io, `cargo install saddle-cli` installs the same binary without a checkout (D205). That
build carries the components themselves rather than their precompilation, so each standard tool is
compiled once at first use.

## First run

Saddle writes first-run defaults and keeps its state outside the workspace:

- configuration: `$XDG_CONFIG_HOME/saddle/` (usually `~/.config/saddle/`)
- state, saved conversations and the audit log: `$XDG_STATE_HOME/saddle/` (usually `~/.local/state/saddle/`)

```sh
saddle login <provider>        # or /login in a session
saddle check                   # resolved roots, grants, sandbox, network, model
saddle run "explain this repo" # one turn, in the current directory
saddle run --effort high "plan the migration"  # the same, with reasoning effort for this run
saddle                         # the full-screen interface
```

`/permissions` edits this workspace's grants from inside the interface, and `a` there adds one by
typing it (`net api.example.com`, `root scratch`, `exec`, …). `--grant`/`--revoke` do it for one run.

## Manage parallel sessions (experimental)

After configuring a default provider and signing in, open `saddle manage` from any terminal.
Press `n` to browse for a workspace, starting with the launch directory selected. Use **↑/↓**
to highlight a directory, **→** to go into it, **←** to go to the parent, and **Enter** to use
the highlighted directory and name the session. You can also highlight **`..`** and press
**Enter** to go up. Press `p` if you'd rather type a path.
You can also start sessions from the CLI:

```sh
saddle -C ~/src/api manage start "Login fixes" --project Platform
saddle -C ~/src/web manage start "Review UI" --project Platform
saddle manage
```

Use ↑/↓ or Tab to browse sessions. The selected preview uses the same transcript renderer as
the subagent overview, including live reasoning and tool calls. Press **Enter** to open the
selected session in the normal Saddle interface. **Ctrl+]** returns to the switcher without
stopping work or discarding your draft. Prompts, questions, and `/permissions` work in the session itself.
Press `t` on a selected session to open its workspace's transcript picker in the attached TUI.
You can open the same picker in any normal Saddle TUI with `/transcripts` (or `/resume`). Type to
filter, press **Enter** to resume, **Ctrl+R** to rename, or **Ctrl+D**, then **`y`**, to permanently
delete. To delete the transcript you're using, start a fresh one with `/new` or resume a different
one first. A transcript open in another live session can't be edited until that session releases it.

In the switcher, press `r` to rename the selected session and `g` to move it to a group. Type
an existing group name to join it, or a new name to create one; leave it blank to ungroup.
`i` filters for sessions needing attention and `q` leaves the switcher without stopping sessions.
Names and groups are saved in the manager's catalog, separate from `/name` inside a conversation.
Groups do not share permissions or isolate writes; use separate worktrees for parallel edits. To remove a
stopped session from the switcher, press `d`, then `y`, or run `saddle manage delete ID`.
This removes only the manager entry; saved conversations are still available via `/transcripts`
in the original workspace. Stop a running session first (`/` then `stop` in the switcher, or
`saddle manage stop ID`).

`saddle manage attach ID` opens a running session directly. Use `manage rename ID NAME`,
`manage group ID GROUP`, or `manage group ID --clear` to organize sessions from the command line.
`list` and `show ID` work without a terminal UI. `stop ID` stops a session, `resume ID` reopens its saved conversation, and `shutdown`
stops all managed sessions without deleting conversations. To bring an existing conversation
under management, use `manage start NAME --conversation CONVERSATION_ID` in the original
workspace. Close any other writer to that conversation first.

Detaching keeps work running. After a crash, the saved conversation can be resumed, but drafts,
unsent queued prompts, and in-flight tool calls are not replayed. One terminal can attach to each
session at a time. Shut down the manager before upgrading Saddle or changing credentials supplied
through its launch environment.

## Ask a decision model

`saddle decide` calls the [OpenAI Decisions API](https://developers.openai.com/api/docs/guides/decisions)
without starting an agent session. Set `OPENAI_API_KEY` or run `saddle login openai` first;
a ChatGPT subscription login does not work for this endpoint.

```sh
saddle decide <<'JSON'
{
  "input": "I was charged twice for the same order.",
  "questions": [{
    "type": "predicate",
    "name": "duplicate_charge",
    "instructions": "Does the customer report a duplicate charge?"
  }]
}
JSON
```

The command sends the supplied JSON to `/v1/decisions` and defaults an omitted `model` to
`gpt-6-luna`, independently of the agent's model. You can batch predicate, choice, and score
questions. The full JSON response goes to stdout, including any per-question refusals, confidence
values, and usage. Check those answers before acting on them; Saddle does not run tools or route
agent sessions based on the response. If you override `base-url` in `[providers.openai]`, the
command uses that endpoint instead and it must support `/decisions`.

To make `decide` available to an agent, add `decide = ["model-invoke"]` to the existing
`[standard-tools]` table in your protected `config.toml`. The session also needs an agent
`model-invoke` grant. Start a new session or reload the configuration. The agent tool accepts
text and predicate, choice, or score questions; it sends only those arguments, not the session
transcript. It uses the OpenAI API key even when the agent chats through another provider.
Calls count against the session's model token budget. If the grant has a `cost-per-session`
ceiling, the tool refuses the call because it cannot estimate the Decisions API price.

For [TypeSafe AI System One](https://docs.typesafe.ai/api/system-one), run `saddle login typesafe`
or select `typesafe` in the interactive `/login` menu to save an API key. Alternatively, set
`TYPESAFE_API_KEY`; it takes precedence over the saved key. Signing in does not switch your chat
model or change the decision provider. The CLI supports a one-off provider selection:

```sh
saddle decide --provider typesafe <<'JSON'
{
  "state": {"ticket": "I was charged twice for my order."},
  "questions": {
    "billing": {"type": "noul", "instructions": "Is this about billing?"}
  }
}
JSON
saddle decide --provider typesafe --list-models
```

To select TypeSafe for the agent tool and as the CLI default, set `[decisions]` in protected config:

```toml
[decisions]
provider = "typesafe"
# model = "jev-latest"                # default; the CLI request can override it
# base-url = "https://api.typesafe.ai/v1"
```

TypeSafe uses named `noul`, `choice`, and `score` questions and returns an `answers` object keyed
by question name. OpenAI remains the default when no provider is selected. The agent cannot choose
the provider or model per call. TypeSafe image assets, multipart uploads, and `box` questions are
not supported by this integration.

## Configure

In `/login`, choose **other compatible server** to add a custom OpenAI or Anthropic chat server.
For an Anthropic-compatible server, choose `anthropic` and enter the base URL **without** the
trailing `/v1`: Saddle appends `/v1/models` for discovery and `/v1/messages` for chat. If the
server does not offer model discovery, enter its model ID manually.

### Use a Claude subscription in Saddle (experimental)

On Linux, Saddle can stream the official Claude Code CLI into its own transcript. Install Claude
Code separately and, if needed, run `claude auth login` in your terminal. `claude auth status`
checks the login. Saddle does not read Claude Code's credentials or relay its HTTP requests.

In Saddle's **protected user config**, define the named launch profile. You can use the
installer's symlink directly; it must point to the native Claude Code binary, not a wrapper script:

```toml
[launch-profiles.claude-code]
executable = "~/.local/bin/claude"
execution = "host"
verify-sha256 = true
timeout-secs = 300
```

The workspace needs the exact `run-binary claude-code` grant. The profile is reserved for the
provider; the model cannot invoke it through `run_binary`. This is a **host launch**: the
Claude Code process has normal OS access. Saddle launches it outside the workspace with built-in
tools disabled. This is not OS confinement and does not override administrator-managed Claude
Code policy. Calls routed through MCP use the current Saddle session's permissions and audit log.
The bridge offers only enabled `read`, `ls`, `find`, `grep`, `write`, `edit`, `patch`, and `decide`,
not shell tools or third-party plugins.

Restart Saddle and use `/login` or `/model` to pick `claude-code` and `sonnet`, `opus`, or `haiku`.
Set `effort` under `[providers.claude-code]` or pass `--effort` on the command line to choose a
thinking level; Saddle passes it to Claude Code as `--effort` (levels depend on the model).
If Claude Code updates the symlink to a new version, restart Saddle to pick up the new target.
If you aren't signed in, Saddle points you back to `claude auth login`. Each foreground turn starts
with a new Claude Code process and bounded text history; image input, Saddle compaction, and
background model turns are not supported with this provider.

[Anthropic says](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan)
that `claude -p` draws from subscription limits when signed in with a Claude plan. This is not
a billing guarantee or an Anthropic endorsement. Check your plan, usage settings, and
[Anthropic's integration terms](https://code.claude.com/docs/en/legal-and-compliance) before using
or offering it. Saddle does not intermediate billing or fall back to an API key.

### Use Saddle tools from a separately launched Claude Code process

Use an official, separately installed Claude Code binary with your own Claude Console API key
or supported cloud credential. Saddle does not handle Claude Code sign-in, subscription tokens,
or model billing. See Anthropic's [Claude Code legal guidance](https://code.claude.com/docs/en/legal-and-compliance)
and [Commercial Terms](https://www.anthropic.com/legal/commercial-terms) before distributing or
hosting an integration.

Save an MCP configuration in a trusted location outside the workspace. Substitute the absolute
paths to your Saddle binary and workspace:

```json
{
  "mcpServers": {
    "saddle": {
      "command": "/absolute/path/to/saddle",
      "args": ["-C", "/absolute/path/to/workspace", "mcp", "serve", "--tool", "read", "--tool", "grep"]
    }
  }
}
```

Launch Claude Code from a trusted directory. With an API key or cloud credentials configured in
Claude Code, this uses its documented headless mode and selects only the two listed tools:

```sh
printf '%s\n' 'Use the Saddle tools to summarize README.md.' |
  claude --bare -p --tools '' --strict-mcp-config \
    --mcp-config /absolute/path/to/saddle-mcp.json \
    --permission-mode dontAsk --allowedTools 'mcp__saddle__read,mcp__saddle__grep'
```

The bridge opens **one separate Saddle policy session** for the connection, not an existing TUI
session. It exports only the selected, enabled tools from `read`, `ls`, `find`, `grep`, `write`,
`edit`, `patch`, and `decide`. Each tool runs through Saddle's ordinary grants, limits, and audit;
restart the connection to pick up policy changes. Results use text; shell tools are not exported.
`--bare` avoids project hooks and uses API/cloud auth instead of a Claude.ai login. These flags
control Claude Code's tool catalogue, **not** its OS permissions: the bridge does not sandbox the
Claude Code process. Use separate OS confinement if you need to enforce that boundary.

Grants live in protected configuration, **never in the checkout** — a sandboxed command can write
everything its roots allow, so a policy file in the repository would be no protection at all.

`$XDG_CONFIG_HOME/saddle/config.toml` holds what every workspace shares:

```toml
[agent]
fs-read  = [{ root = "workspace" }]
fs-write = [{ root = "workspace", exclude = [".env*"] }]
exec     = { timeout-secs = 300 }
net      = [{ host = "*.crates.io" }]
```

A single workspace is narrowed (or widened) in `$XDG_CONFIG_HOME/saddle/policies/--<path>--.toml`,
which must carry a matching `workspace = "…"` line. Layers inherit any scope they do not name, and a
list may subtract one entry (`net = ["-api.example.com"]`) instead of restating the rest.

Named permission profiles let one checkout keep several grant sets:

```toml
[profiles.review]
net = []

[profiles.build]
net = [{ host = "*.crates.io" }]
```

Select one with `profile = "…"` in `config.toml`, `--profile build`, or `/profile build` in a
session.

### Running a trusted binary with `run_binary`

A launch profile runs one exact executable, in a separate foreground sandbox, with literal
arguments and no shell. The definition is protected configuration; permission to invoke it is a
separate grant:

```toml
[launch-profiles.gh]
executable = "/usr/bin/gh"
read = ["~/.config/gh/hosts.yml", "~/.config/gh/config.yml"]
net = ["api.github.com"]
timeout-secs = 30

[agent]
run-binary = [{ profile = "gh" }]
```

The workspace is readable and writable by default (`read-workspace`, `write-workspace`); programs a
profile launches are listed in `helpers`. This is not a way to hide a credential from a program it
can run: grant a profile only when you trust its whole command surface. `saddle check` prints what is
in force. `docs/settings.md#launch-profiles` covers helpers, `verify-sha256`, `ssh-hosts`, and the
per-workspace overrides.

## Plugins and extensions

A plugin is a WASI component with a manifest that declares its scope ceiling. It owns its tool
schema, workflow and presentation; the core keeps path resolution, permissions, audit, sandboxing
and privileged data. Nothing a plugin offers is reachable beyond the scopes the manifest declares
*and* the grants a person writes for it.

```toml
# reader/plugin.toml
id = "reader"
version = "0.1.0"
component = "reader.component.wasm"
scopes = ["tool", "fs-read", "tool-read"]
```

Build and install (the loader ships a componentizer example):

```sh
cargo build -p saddle-tools --example read --target wasm32-unknown-unknown --release
cargo run -p saddle-loader --example componentize -- module.wasm reader/reader.component.wasm
saddle plugin install reader/plugin.toml
```

Installation copies the pinned artifact into `$XDG_CONFIG_HOME/saddle/plugins` and prints the
SHA-256. It does not enable the plugin or grant it anything; add both to `config.toml`:

```toml
[plugins.reader]
enabled = true
manifest = "reader/plugin.toml"
sha256 = "…"

[plugin.reader]
tool = {}
fs-read = [{ root = "workspace" }]
tool-read = { tools = ["read"] }
```

Then:

```sh
saddle plugin list
saddle plugin call reader '{"path":"src/main.rs"}'
saddle tool plugin__reader__read '{"path":"src/main.rs"}'
```

The SDK crate is `saddle-sdk` and the canonical WIT is in `saddle-wit`. Besides tools, plugins can
subscribe to events, veto actions, contribute context, persist private KV, ask the model and draw
read-only panels — each a separate interface with its own grant. `docs/plugins.md` documents every
one, with the budgets and the delegation rules.

## The rules that matter

- Every allow and every deny is audited; `saddle audit verify` checks the chain.
- A tool's path is a location under a root, and the grant on that root decides. A sandbox path list
  is not a grant.
- A command's network is its own namespace plus one proxy in this process, which decides every
  connection against the same grants — so `curl` works exactly where a `net` grant allows.
- Nothing the agent runs can write a policy file, so `saddle check` is the whole review.
