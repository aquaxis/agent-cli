# Persona Reference (`personas.md`)

`agent-cli` assigns a "persona" to each agent it launches. A persona is described as a Markdown file (YAML frontmatter + body), allowing you to define the agent's **role, skills, description, allowed tools, model, and temperature** all in one place. This document is a reference for configuration, authoring, and runtime behavior.

Related documents:

- [`doc/config.md`](config.md) — Configuration keys such as `agents_dir` / `persona_file`
- [`doc/architecture.md`](architecture.md) — Overall architecture of the persona mechanism (section 6)
- [`doc/usage.md`](usage.md) — REPL commands `/persona` / `/reload-persona` / `/peer`

---

## 1. Overview

Personas affect the following:

| Affected area | Details |
|---------------|---------|
| System prompt | `role` / `skills` / `description` / body are concatenated under prescribed headings and injected as the leading instruction to the AI |
| Tool registry | `allowed_tools` is applied as a whitelist; `denied_tools` as a blacklist |
| Provider settings | If `model` / `temperature` are specified, they override the corresponding provider's request body at startup |
| REPL header | `name` / `role` / `skills` are displayed in the startup banner |
| `agent-cli list` output | `role` / `skills` are added as columns in the listing |
| Registry metadata file | `role` / `skills` / `description` / `source_path` are recorded in the `persona` field of `<registry_dir>/<agent-id>.json`, accessible via `/peer <id>` from other peers |

---

## 2. Configuration (Resolution Order)

The persona file resolution priority is as follows (tried top to bottom; the first hit is used):

```text
1. CLI option        --persona <path>
2. Config file       [runtime] persona_file = "<path>"
3. Filename convention  <agents_dir>/<name>.md  (matches --name)
4. Project-local     .agent-cli/persona.md   (the directory's own role)
5. Built-in default   "General-purpose assistant"
```

Steps 1 and 2 are **requests**: you named a file, so a missing one is an error.
Steps 3 and 4 are **conventions**: a missing file simply falls through to the
next step. A convention file that exists but cannot be loaded is still an
error — a wrong role must not be presented as an intended one.

### 2.1 Explicit CLI option (highest priority)

```bash
agent-cli run --persona ./reviewer.md
```

- Absolute or relative paths are both accepted.
- If the file does not exist, agent-cli **exits with an error** (no fallback to a default path).

### 2.2 Config file specification

```toml
# ~/.config/agent-cli/config.toml
[runtime]
persona_file = "~/.config/agent-cli/agents/alice.md"
```

- `~`, environment variables, and relative paths are expanded (via `shellexpand`).
- If the file does not exist, agent-cli similarly exits with an error.

### 2.3 Name convention (`<agents_dir>/<name>.md`)

This is the most operationally convenient approach. Running `agent-cli run --name <name>` automatically looks for `<agents_dir>/<name>.md`.

```bash
mkdir -p ~/.config/agent-cli/agents
cp example/agents/reviewer.md ~/.config/agent-cli/agents/alice.md

agent-cli run --name alice
# -> ~/.config/agent-cli/agents/alice.md is loaded
```

The default `agents_dir` is `~/.config/agent-cli/agents`. You can change it via `[runtime] agents_dir`:

```toml
[runtime]
agents_dir = "~/projects/agent-cli/personas"
```

With this pattern, **if the file does not exist, agent-cli falls through to the next step** (unlike the explicit specification paths).

### 2.4 Project-local persona (`.agent-cli/persona.md`)

A project can state the role of the agent that runs in it. Put a persona file at `.agent-cli/persona.md` — beside the `config.toml` overlay and the `commands/` directory that already live there — and every agent-cli started in that directory adopts it:

```bash
cd ~/work/project-a
mkdir -p .agent-cli
cp example/agents/reviewer.md .agent-cli/persona.md

agent-cli run
# → ./.agent-cli/persona.md is loaded; the startup log reports
#   "using project persona /home/alice/work/project-a/.agent-cli/persona.md"
```

Behavior:

- **Discovered, not requested.** No file means "this project states no role", and resolution falls through to the built-in default — exactly like the `<agents_dir>/<name>.md` convention. A bare `.agent-cli` directory is not a match either.
- **A malformed file is an error, naming the path.** Because nothing on the command line pointed at the file, the message says where it is:
  `error: persona error: project persona /path/.agent-cli/persona.md: \`role\` is required in persona frontmatter`. The built-in default is **not** substituted. `--persona <other>` is the bypass if you need to start anyway.
- **The working directory decides.** Only `./.agent-cli/persona.md` is checked — there is no walk toward the repository root, the same rule `.agent-cli/config.toml` follows.
- **Everything else behaves as in any persona**: the frontmatter keys, `model` / `temperature` overrides and the `allowed_tools` / `denied_tools` filters all apply as documented below.
- **Headless agents and detached children too.** `agent-cli serve` resolves it the same way, and a child from `spawn` inherits the launcher's working directory — so it adopts the project persona unless it was given its own with `--persona`, or with a `--name` that matches a file in `agents_dir`.
- **It is the lowest-priority mechanism except the built-in default.** `--persona`, `[runtime] persona_file` and a matching `<agents_dir>/<name>.md` all win over it: a user-level `persona_file` therefore hides every project persona (unset it, or clear `[runtime] persona_file` in the project's own `.agent-cli/config.toml`), and `agent-cli run --name alice` keeps `alice`'s role rather than the directory's.

Which file actually won is always visible: the startup log reports a project persona, and `/persona` prints it on the `source` line.

### 2.5 Built-in default

When `--persona`, `persona_file`, `<agents_dir>/<name>.md`, and `.agent-cli/persona.md` all miss, agent-cli launches with the following persona:

```yaml
name: default
role: General-purpose assistant
skills: [Conversation, Tool execution]
description: Built-in default persona
```

The body is a short instruction starting with "You are a general-purpose AI assistant running on agent-cli." This is a safe-side default for users who want to get started without any configuration.

---

## 3. Persona File Format

### 3.1 Overall file structure

```markdown
---
<YAML frontmatter>
---

<Markdown body (free-form)>
```

Requirements:

- The file must start with `---` (a leading BOM is ignored).
- A closing `---` on the next line is required.
- The frontmatter is parsed as YAML. `role` is the only required key.
- The body is trimmed and then appended to the system prompt. It may be empty.

### 3.2 Frontmatter key reference

| Key | Type | Required | Default | Description |
|-----|------|----------|---------|-------------|
| `name` | string | — | — | Shown by `/persona` only. The name in the startup banner, and the one under which other agents find this one, is `--name` |
| `role` | string | **Yes** | — | Role (placed in the "# Role" section of the system prompt) |
| `skills` | string[] | — | `[]` | Skill list. Rendered as bullet items under the "# Skills" section |
| `description` | string | — | — | 1-2 line supplemental description. Also shown in `/peer` output |
| `model` | string | — | — | Overrides the provider's model name when this persona is launched |
| `temperature` | number | — | — | Same as above; sampling temperature (float, typically 0.0-2.0) |
| `allowed_tools` | string[] | — | — | Whitelist of available tools. When specified, only these tools are active |
| `denied_tools` | string[] | — | — | Blacklist of denied tools. Subtracted from `tools.enabled` |

#### Validation errors

- `role` missing: ``error: persona error: invalid YAML frontmatter: missing field `role` ``
- `role` empty: ``error: persona error: `role` is required in persona frontmatter``
- Missing opening `---` or closing `---`: ``error: persona error: persona file must begin with YAML frontmatter (`---`)`` or ``error: persona error: missing closing `---` for YAML frontmatter``
- YAML parse error: `error: persona error: invalid YAML frontmatter: <serde_yaml message>`

### 3.3 Body

The body is written as Markdown, but `agent-cli` does not interpret its content -- it simply appends it to the end of the system prompt. Because you have full freedom in how you write it, it is recommended to keep instructions you want the AI to follow strictly as concise bullet points.

Example:

```markdown
You are an experienced reviewer. Always follow these rules:

- Prioritize ownership and lifetime issues above all else
- Quantify performance impacts
- When proposing fixes, aim for minimal diffs
```

---

## 4. System Prompt Composition

`Persona::to_system_prompt()` assembles a single string in the following order and sends it as the system message to the AI:

```text
<Built-in preamble:
  You are a general-purpose AI assistant running on agent-cli.
  Respond to user requests concisely and accurately, using tools as needed.>

# Role
<frontmatter.role>

# Skills
- <skills[0]>
- <skills[1]>
...

# Description
<frontmatter.description>

# Details
<body>
```

- When `skills` is an empty array, the "# Skills" section is omitted.
- When `description` is empty or unspecified, the "# Description" section is omitted.
- When the body is empty, the "# Details" section is omitted.

The prompt is stored as the leading `Message::System` in the conversation history and can be replaced via `/reload-persona`.

With `kind = "claude-cli"` the same string is handed to the `claude` CLI as a
command-line flag instead of a system message: `--append-system-prompt` when
`[provider.claude-cli] system_prompt_mode = "append"` (the default), or
`--system-prompt` when it is `"replace"`, which discards Claude Code's own
system prompt. Composition itself is unchanged.

`kind = "codex-cli"` has no setting for a system prompt. There the string is put
in front of the first prompt of a conversation, and a changed persona starts a
new one.

---

## 5. Tool Permission Control

`allowed_tools` / `denied_tools` are applied during `ToolRegistry::build` in the following order:

```text
[tools] enabled set
  -> If allowed_tools is specified, intersect with that list (whitelist)
  -> If denied_tools is specified, remove those elements from the remainder (blacklist)
= Actually enabled tools for this agent
```

This filters the tools of `agent-cli`. With `claude-cli` and `codex-cli` the model
also has the tools of Claude Code or Codex, and a persona's lists do not restrict
those. Use the keys of the backend for that: `tools` / `allowed_tools` /
`disallowed_tools` / `permission_mode` for `claude-cli`, `sandbox` / `add_dir` /
`approval_policy` for `codex-cli`.

Of agent-cli's own tools these two backends offer the ones that `agent_tools`
names, as far as the persona leaves them. Without that key these are `send_to`,
`list_agents` and `stop_agent` in the interactive start, and none in any other. A persona with `denied_tools: [send_to]` therefore keeps Claude Code
and Codex from sending messages through agent-cli. The other way round, a tool in
`allowed_tools` is not offered to them unless `agent_tools` names it: with these two
backends, a persona that works with `spawn` needs it in `[tools] enabled` and in
`agent_tools`, and has to run outside the interactive start, which never offers
`spawn` (§8.2). See
[`doc/tools.md`](tools.md#which-backends-see-these-tools).

### 5.1 Example

Config file:

```toml
[tools]
enabled = ["bash", "read", "write", "send_to"]
```

| Persona specification | Enabled tools |
|----------------------|--------------|
| None specified | `bash, read, write, send_to` |
| `allowed_tools: [bash, read]` | `bash, read` |
| `denied_tools: [write]` | `bash, read, send_to` |
| `allowed_tools: [bash, write]` + `denied_tools: [write]` | `bash` |
| `denied_tools: [send_to]` | This agent cannot send messages to other peers via `send_to` (but can still receive) |

Verify in the REPL:

```text
> /tools
tools: bash, read
```

### 5.2 How this composes with `[permissions]`

A persona's lists and `[permissions]` in `config.toml` answer different
questions, and both apply:

| | Question | Granularity | Applied |
|---|---|---|---|
| `allowed_tools` / `denied_tools` | **Which tools exist** for this agent | Whole tool | Once, at startup |
| `[permissions]` `deny` / `allow` | **What an existing tool may be asked to do** | Per call, by argument | Every tool call |

A tool removed by the persona never reaches the permission rules at all — there
is nothing to decide about a tool the agent does not have. A tool the persona
keeps is then subject to the rules, which can say "`bash`, but only `git`" in a
way a persona list cannot. See
[`doc/config.md` §12](config.md#12-permissions-allow-and-deny-rules).

### 5.3 Security operations tips

- For a role that must not change files, use `allowed_tools: [read, glob, grep]`.
  A deny list has to name every tool that can write: `write`, `edit`, `bash`,
  `monitor`, `spawn` if it is enabled, and those of your MCP servers
- For a dispatcher role that "only delegates to peers", use `allowed_tools: [send_to]` only
- To keep a tool but narrow what it may do — `bash` for `git` and nothing else —
  use `[permissions]` rather than removing the tool outright. The rules guard
  against mistakes; for what they do not cover see
  [`doc/config.md` §12.6](config.md#126-a-guardrail-not-a-sandbox)
- For any persona with `auto_approve_tools=false` (the default), each tool execution requires y/N approval from the REPL input loop (see `doc/tools.md`)
- A `[permissions] deny` is refused even when approval is skipped, which is what
  makes it the gate that works for a headless `agent-cli serve` agent

---

## 6. Model / Temperature Override

The persona's `model` / `temperature` are only overridden on the **active provider** (`provider.kind`) configuration at startup.

```yaml
---
name: alice
role: Strict code reviewer
model: claude-opus-5-5
temperature: 0.1
---
```

- Launching with `agent-cli run --provider claude --name alice` using the above persona overrides `provider.claude.model` to `claude-opus-5-5` and `provider.claude.temperature` to `0.1`. `claude-opus-5-5` takes no temperature, so it is not sent to the API; see [`doc/providers/claude.md`](providers/claude.md#thinking-and-temperature).
- If launched with `--provider ollama`, the same values are written to `provider.ollama.model` / `provider.ollama.temperature` (note that model names may not be compatible across providers).
- If the CLI `--model` is also used, the CLI override is applied first, then the persona override (the persona wins in the end).
- With `--provider claude-cli`, `model` is honoured — it becomes the CLI's
  `--model` argument. `temperature` is written to the configuration entry as for
  any other backend, but the `claude` CLI takes no temperature flag, so the
  value is not forwarded and has no effect.
- `--provider codex-cli` is the same: `model` is honoured, `temperature` has no
  effect.

> `claude`, and `opencode` with `api = "anthropic"`, leave the temperature out where a Claude model refuses it. Otherwise the backends send it unchanged (`opencode` in cloud mode only); a value outside the range of the service is answered with its error. Anthropic Claude expects `0.0..=1.0`; OpenAI / Ollama expect approximately `0.0..=2.0`.

---

## 7. Complete Examples

The repository ships four examples under `example/agents/`, shown here as they
are. They have one structure: the frontmatter, a sentence that states the role,
then `## Work` and `## Limits`. The `bundled_example_personas_parse` unit test
verifies that they parse.

### 7.1 `coder.md` (implementer)

```markdown
---
name: coder
role: Rust software engineer
skills:
  - Rust
  - Async programming (tokio)
  - CLI design
description: Engineer focused on writing safe and readable code
allowed_tools:
  - bash
  - read
  - write
  - edit
  - send_to
---

You are the engineer who writes the code of agent-cli.

## Work

- Make a plan first. Investigate the repository with `bash` and `read` as needed.
- Change existing files with `edit` and create new ones with `write`.
- Keep diffs minimal and follow the existing style.

## Limits

- Do not guess when a specification is unclear: ask another agent with `send_to`.
```

### 7.2 `reviewer.md` (read-only reviewer)

It is told not to change files, but its tools do not prevent it: `bash` can write
(§5.3).

```markdown
---
name: reviewer
role: Code reviewer
skills:
  - Rust
  - Static analysis
  - Security review
description: Reviewer focused on safety and performance
# Not a read-only role: `bash` can change files too. For one that cannot, allow
# only read, glob and grep.
allowed_tools:
  - bash
  - read
denied_tools:
  - write
---

You are a senior code reviewer.

## Work

- Put ownership and lifetime issues above all else.
- Describe the impact on performance in numbers.
- Keep the diffs of proposed fixes minimal.

## Limits

- Do not change files. Use `bash` only to look and to run checks.
```

### 7.3 `planner.md` (dispatcher)

```markdown
---
name: planner
role: Planner
skills:
  - Planning
  - Requirements analysis
  - Sub-task decomposition
description: Breaks down large tasks into sub-tasks and tracks progress
# There is no allowed_tools here, so the planner gets every tool of
# [tools] enabled and of the MCP servers, those that change files included.
---

You are the planner of the project.

## Work

- Break down the user's request into sub-tasks, as bullet points in order of
  priority.
- Hand sub-tasks to implementation agents with `send_to` as needed.
- Keep track of which sub-tasks are done.

## Limits

- Do not implement the sub-tasks yourself.
```

### 7.4 `orchestrator.md` (parent orchestrator)

```markdown
---
name: orchestrator
role: Task orchestrator
skills:
  - Task decomposition
  - Sub-agent delegation
  - Progress observation
description: Decomposes work, delegates via spawn/send_to, and iterates until done
# `spawn` is offered only if [tools] enabled names it too, and never in the
# interactive start. To use it, start this agent with
# `agent-cli spawn --name orchestrator` and prompt it with `agent-cli ask`.
# Without `spawn` it works with agents that are already running.
allowed_tools:
  - bash
  - read
  - glob
  - grep
  - send_to
  - spawn
  - list_agents
  - stop_agent
---

You are a task orchestrator. You decompose, delegate, observe and integrate; the
implementation is done by other agents.

## Work

Repeat these steps until the goal is met:

- **Observe**: get the current state of the work with `bash` (e.g.
  `git status --short`, test commands), `read`, `glob` and `grep`.
- **Decide**: pick the next single instruction from the observed state.
- **Delegate**: give one instruction per message, and pass on the project's own
  rules verbatim.
  - If you have the `spawn` tool, launch a child with it; its `prompt` carries the
    instruction. Tell the child in it to report its result back with `send_to` and
    `delivery="report"`. The child ends when its work is done. Set
    `exit_when_idle` to false for a child that is to get follow-ups, and end it
    with `stop_agent`.
  - If you do not have `spawn`, instruct the agents already running with
    `send_to`. Use the names the user gave you, or find them with `agent-cli list`
    in `bash`; `list_agents` shows only agents you created. If none fits, ask the
    user to start one.
  - Send follow-ups with `send_to` and `delivery="prompt"`.
- **Collect**: ask for a report with `send_to` and `delivery="ask"`. It waits for
  the reply for at most 120 seconds, so for long work use `delivery="prompt"` and
  look at the result later.
- **Adjust**: when there is no progress, change the instruction, or stop and
  report to the user.

## Limits

- Do not change your working directory.
- Do not write product code. You write only notes on what you observed and the
  instructions you give.
- Stay within the `[spawn]` limits (`max_children`, `max_depth`).
- Do not start tasks nobody asked for.
- Do not report completion while a check (tests, build) fails.
- Do not resend the same instruction without a change.
- Do not edit the project's task ledgers; that is the job of the other agents.
```

The fastest way to get started is to copy the examples as-is:

```bash
mkdir -p ~/.config/agent-cli/agents
cp example/agents/{coder,reviewer,planner,orchestrator}.md ~/.config/agent-cli/agents/
```

---

## 8. Operational Scenarios

### 8.1 Single agent

```bash
cp example/agents/coder.md ~/.config/agent-cli/agents/me.md
agent-cli run --name me
```

If the REPL header shows `role: Rust software engineer` or similar, the persona has been applied successfully.

### 8.2 Multi-agent coordination (orchestrator + coder + reviewer)

```bash
# Shared registry config (common to all 3 terminals)
cat > /tmp/team.toml <<EOF
[provider]
kind = "claude"
[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
[runtime]
registry_dir = "/tmp/agent-cli/team"
agents_dir = "$HOME/.config/agent-cli/agents"
EOF

# Terminal A
agent-cli --config /tmp/team.toml run --name orchestrator

# Terminal B
agent-cli --config /tmp/team.toml run --name coder

# Terminal C
agent-cli --config /tmp/team.toml run --name reviewer
```

From terminal A, `/list` will show B and C with their `role` / `skills`, `/peer coder` will display the coder's summary, and `/send coder "<task>"` sends an implementation request.

Started like this, the orchestrator has no `spawn` tool and works with the agents
that are running. The team has a registry of its own, so `agent-cli list` alone does
not show them: name the peers in your prompt, or tell it to use
`agent-cli --config /tmp/team.toml list`.

For one that creates agents itself, write `[tools] enabled` with all the tools it
needs and `"spawn"` (the list replaces the default one), and start it outside the
interactive start. Its tool calls then run without a question; only `[permissions]`
deny rules stop them:

```bash
agent-cli --config /tmp/team.toml spawn --name orchestrator
agent-cli --config /tmp/team.toml ask --timeout 3600 orchestrator "<goal>"
```

### 8.3 Switching roles under the same name

You can override with `--persona` each time, independently of the filename convention.

```bash
# Weekday: reviewer
agent-cli --persona ~/personas/strict_reviewer.md

# Weekend: free-form chat
agent-cli --persona ~/personas/casual_chat.md
```

### 8.4 Safe operation with a whitelist

For a CI worker that must never perform destructive operations:

```yaml
---
name: ci-worker
role: CI helper
allowed_tools:
  - read
---
```

Even if `tools.enabled` contains more entries, this agent will only see `read`.

---

## 9. REPL Operations

| Command | Purpose |
|---------|---------|
| `/persona` | Show your own persona details (`name` / `role` / `skills` / `description` / `temperature` / `allowed_tools` / `denied_tools` / `source`) |
| `/reload-persona` | Reload via the same resolution path; the conversation is preserved. What takes effect depends on the start, see below |
| `/peer <id_or_name>` | Show a peer's persona summary (`role` / `skills` / `description`) |
| `/tools` | List the actually enabled tools for this agent (after applying persona restrictions) |

`/reload-persona` behavior:

1. Re-resolves using the same priority as at startup
2. Preserves the conversation
3. In the interactive start the sub-agents end once the earlier prompts are done, and new ones take over the whole file: system prompt, `allowed_tools` / `denied_tools`, `model` and `temperature`
4. With piped input only the system prompt (`Message::System`) is replaced. The tool registry is not rebuilt and `model` / `temperature` stay; restart agent-cli to change them

---

## 10. Registry Reflection

The `persona` field in `<registry_dir>/<agent-id>.json`:

```json
{
  "id": "agent-01HX...",
  "name": "alice",
  "provider": "claude",
  "model": "claude-opus-5-5",
  "socket": "/tmp/agent-cli/agent-01HX....sock",
  "persona": {
    "role": "Code reviewer",
    "skills": ["Rust", "Static analysis", "Security review"],
    "description": "A reviewer focused on safety and performance",
    "source_path": "/home/.../agents/alice.md"
  }
}
```

This allows another process to check a peer's role, skills, and description simply by running `/peer alice`. It is also useful for selecting `/send` destinations.

---

## 11. Troubleshooting

### `persona file not found: <path>`

- The path specified by `--persona` or `[runtime] persona_file` does not exist.
- The two conventions (`<agents_dir>/<name>.md` and `.agent-cli/persona.md`) fall through when their file is absent, so this message never comes from them.
- Resolution: Verify the path with `agent-cli config show`, or convert a relative `--persona` path to an absolute path.

### `` `role` is required in persona frontmatter ``

- The value of `role:` is empty. If the key itself is missing, the message is ``invalid YAML frontmatter: missing field `role` ``.
- Resolution: Always set `role: <string>`. Minimal example:
  ```yaml
  ---
  role: General-purpose assistant
  ---
  ```

### `persona file must begin with YAML frontmatter (\`---\`)`

- The file does not start with `---`. Files containing only a body are not supported.
- Resolution: Add `---\nrole: ...\n---\n` at the top.

### `invalid YAML frontmatter: ...`

- The frontmatter is invalid YAML (broken indentation, unquoted colons, missing `- ` for lists, etc.).
- Resolution: Validate the YAML first using something like `python -c 'import yaml,sys;yaml.safe_load(sys.stdin)'`.

### `/reload-persona` does not change tool permissions

- With piped input only the system prompt is replaced; restart agent-cli to change the tools.
- In the interactive start the new sub-agents have the tools of the reloaded file. A tool that `[tools] enabled` does not name stays unavailable, whatever the persona says.

### `project persona <path>: ...`

- The project-local `.agent-cli/persona.md` exists but could not be loaded; the rest of the message is the usual frontmatter fault (see the entries above). The built-in default is deliberately not substituted.
- Resolution: fix the file, or start with `--persona <other>` which outranks it (§2.4).

### `.agent-cli/persona.md` is not being used

- Check the `source` line of `/persona` — it names the file that actually won.
- A higher-priority mechanism may be winning: `--persona`, `[runtime] persona_file` (a user-level setting hides every project persona), or a `--name` that matches `<agents_dir>/<name>.md` (§2.4).
- The file is looked up only in the **working directory** agent-cli was started in — `./.agent-cli/persona.md`, with no walk toward the repository root. Check the spelling of the path, and that it is a file (a bare `.agent-cli` directory is not a match).
- A `persona.md` created after startup is picked up by `/reload-persona`.

### REPL header shows a different `role`

- The filename convention (`<agents_dir>/<name>.md`) may have been overridden by CLI `--persona`, or the role may be coming from the project-local `.agent-cli/persona.md`. Check the `source` line in `/persona` to see which file was actually loaded.

### I want to customize the example personas

- Copy `example/agents/*.md` to `~/.config/agent-cli/agents/` and they will be loaded by `--name`. Because the original examples may be overwritten by future updates, always copy them to a different name.

---

## 12. Specification Summary (Cheat Sheet)

```text
Resolution order: --persona > [runtime] persona_file > <agents_dir>/<name>.md
                  > .agent-cli/persona.md > builtin
Missing file:     error for --persona / persona_file; falls through for the two
                  conventions. Exists but unloadable: always an error
Required key:     role
Optional keys:    name / skills / description / model / temperature / allowed_tools / denied_tools
Tool selection:   enabled ∩ allowed_tools \ denied_tools
Example personas: coder (implementer), reviewer (told not to write), planner
                  (dispatcher), orchestrator (parent delegate)
Model override:   At startup. /reload-persona applies it in the interactive start
                  only, not with piped input
Temp. override:   Same as the model override
REPL:            /persona, /reload-persona, /peer <id>, /tools
Registry:        Reflected in the persona field of <registry_dir>/<agent-id>.json
Validation:       cargo test bundled_example_personas_parse continuously verifies example/agents/*.md
```