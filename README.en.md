# xarness

[Русский](README.md) | [English](README.en.md)

xarness is a simple harness with the essentials for working with code.

The goal is to get the most out of a model with as few tokens as possible.

Features:

- OpenAI-compatible Chat Completions API: use a local server such as llama.cpp or a remote API.
- File reading and search, symbol navigation, editing, and shell commands, including background jobs.
- A repository map and instructions from `AGENTS.md` in the model's context.
- Saved conversations, session resumption, and history compaction as the context fills up.
- Switching models and configured reasoning levels during a conversation.
- MCP servers, LSP navigation, skills, and custom subagents.

## Installation

```bash
curl --proto '=https' --tlsv1.2 -sSf https://raw.githubusercontent.com/zeslava/xarness/main/install.sh | sh
```

The script detects the OS and architecture (Linux x86_64/aarch64, macOS arm64), downloads the latest release, verifies its checksum if `shasum` or `sha256sum` is available, and installs the binary into `~/.local/bin`. Make sure this directory is in your `PATH`. To choose another location, set `INSTALL_DIR`:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://raw.githubusercontent.com/zeslava/xarness/main/install.sh \
  | INSTALL_DIR=/usr/local/bin sh
```

Building from source requires Rust with edition 2024 support:

```bash
cargo install --path .
```

## Quick start

1. Start an OpenAI-compatible server with a model that supports tool calling. This example assumes the server is already available at `http://127.0.0.1:8080/v1`.
2. Create `~/.config/xarness/config.json`:

   ```json
   {
     "default": "local/my-model",
     "providers": {
       "local": {
         "base_url": "http://127.0.0.1:8080/v1",
         "models": [
           { "id": "my-model" }
         ]
       }
     }
   }
   ```

   `default` uses the format `{provider}/{model_id}`: `local` is the provider name (a key in `providers`), and `my-model` is an `id` in that provider's `models` list. Replace `my-model` in both places with the model identifier your server accepts. A local server without authentication does not need an API key.

3. Change to your project directory and start the agent:

   ```bash
   cd /path/to/project
   xarness
   ```

4. Enter a task, for example: `Find out why the test fails and fix it`. To explore the task first, use `/plan <task>`: the agent examines the code and proposes a plan; changes and command execution require approval during that turn.

When started without a configuration, xarness tries to create `~/.config/xarness/config.json` with an empty `providers` object and opens the interface with a setup hint. Add a provider and models, then restart the application.

The directory you launch from becomes the working root: reading, writing and editing files outside it require approval. Shell commands run from this directory and also require approval; this is not OS-level process isolation. Ordinary file edits inside the project are applied without a separate prompt.

Shell commands run without interactive input. On Unix, commands, MCP servers and LSP servers start without a controlling terminal, so a password prompt through `/dev/tty` cannot steal input or corrupt the screen. Complete any interactive password authentication in a separate terminal beforehand.

## Configuration

Both JSON and TOML are supported; all examples below use JSON. Settings are read at startup and merged in this order:

| Layer | JSON | TOML |
| --- | --- | --- |
| Global, on every OS | `~/.config/xarness/config.json` | `~/.config/xarness/config.toml` |
| Project settings | `./.xarness/config.json` | `./.xarness/config.toml` |
| Local project settings | `./.xarness/config.local.json` | `./.xarness/config.local.toml` |

Each layer uses only the first existing file: JSON takes precedence over TOML. Create new configurations in JSON; TOML remains supported for compatibility. Later layers override earlier ones by key. Objects are merged recursively; arrays are replaced entirely. For example, a new `models` array replaces the provider's entire model list.

Keep shared project settings in `.xarness/config.json` and personal endpoints and keys in `.xarness/config.local.json`. Add `.xarness/config.local.*` to your project's `.gitignore`. Restart xarness after changing settings.

### Provider and model

An example for a remote API; replace the URL and model identifier with those of your service:

```json
{
  "default": "remote/my-model",
  "auto_compact": 0.8,
  "providers": {
    "remote": {
      "kind": "openai",
      "base_url": "https://api.example.com/v1",
      "api_key_env": "XARNESS_API_KEY",
      "models": [
        {
          "id": "my-model",
          "name": "Main model",
          "context_window": 32768,
          "max_tokens": 4096,
          "temperature": 0.2
        }
      ]
    }
  }
}
```

Set `XARNESS_API_KEY` in your environment before starting the application. You can use `api_key` directly instead of `api_key_env`; if both are set, `api_key` takes precedence.

| Setting | Purpose |
| --- | --- |
| `default` | Startup model in `{provider}/{model_id}` format. If omitted, the first model of the first provider alphabetically with a nonempty `models` list is selected. |
| `providers.<name>.kind` | API type; currently `openai` is supported and is also the default. |
| `base_url` | API prefix. xarness appends `/chat/completions`, so do not include the full endpoint path. |
| `models` | Explicit list of available models; it is not fetched automatically from the server. |
| `id` / `name` | Model identifier sent to the API / optional display name. |
| `context_window` | Actual context window in tokens. Requests pause without discarding history when they no longer fit. |
| `max_tokens` | Response token limit sent to the server. If omitted, the field is not sent. |
| `temperature` | Optional response randomness setting. |
| `auto_compact` | Fraction of the available input budget (window minus output reserve) at which history is compacted after a turn; disabled if omitted. Can be set globally or per model, where it takes precedence. |
| `session_max_age_days` | How many days to keep saved sessions; older ones are deleted at startup. Defaults to 30; `0` deletes all. |

Model identifiers can contain `/`: for example, `remote/org/model` refers to provider `remote` and model `org/model`. Switch models with `/model remote/my-model`; `/model` lists available models.

When `context_window` is unset, xarness requests `n_ctx` for the selected model from `/props`. If unavailable, it looks up `max_model_len` or `context_length` for that model in `/models`. If the window remains unknown, xarness sends the full history and recognizes overflow responses from llama.cpp and Basalt.

### Reasoning levels

Set `think` on a provider or a model. A model inherits the provider's setting unless it defines its own. Use `/think` to list available levels and `/think <level>` to select one.

Reasoning from every committed step stays in session memory and is sent back between tool calls and user turns to keep the prefix stable for the KV cache. Finishing or interrupting a turn does not clear it. Reasoning is never written to disk: `/resume` restores history without it.

For a typical setup, choose a preset and an initial level:

```json
{
  "think": {
    "kind": "qwen",
    "default": "medium"
  }
}
```

The preset defines the available levels and translates the selected level into API fields:

| `kind` | Levels | Request settings |
| --- | --- | --- |
| `openai` | `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` | `reasoning_effort`; `off` is sent as `none`. [API](https://developers.openai.com/api/docs/guides/reasoning) |
| `qwen` | `off`, `low`, `medium`, `high`, `xhigh` | Qwen and derivatives (including Bonsai) through llama.cpp: the `chat_template_kwargs.enable_thinking` switch, budgets, and sampling described below. |
| `deepseek` | `off`, `low`, `high`, `max` | `thinking.type: disabled/enabled`; enabled levels also set `reasoning_effort`. [API](https://api-docs.deepseek.com/guides/thinking_mode/) |
| `claude` | `off`, `low`, `medium`, `high`, `xhigh` | Chat Completions compatibility endpoint: `thinking.type: disabled/enabled`, with budgets of 1024 / 2048 / 4096 / 8192 tokens for enabled levels. [API](https://platform.claude.com/docs/en/cli-sdks-libraries/libraries/openai-sdk) |
| `gemini` | `off`, `minimal`, `low`, `medium`, `high`, `xhigh` | Google's compatibility endpoint: `reasoning_effort`; `off` is sent as `none`. [API](https://ai.google.dev/gemini-api/docs/openai) |
| `openrouter` | `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` | `reasoning.effort`; `off` is sent as `none`. [API](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens) |

A preset's list describes an API family, rather than the capabilities of every model. If your model only supports some levels, restrict the list with the optional `levels` field. It also sets their order in `/think`:

```json
{
  "think": {
    "kind": "deepseek",
    "default": "high",
    "levels": ["off", "low", "high"]
  }
}
```

Omit `levels` to expose every preset level. If set, `default` must be among the selected levels; omitting it uses the server's default behavior. Unknown or duplicate levels, empty lists, and unknown presets are rejected when loading the configuration.

All presets use `providers.<name>.kind: "openai"` and the corresponding Chat Completions endpoint. `think.kind` only selects additional request fields; it does not add native Messages, Responses, or Gemini API support. For Claude through OpenRouter, use `kind: "openrouter"`.

For `claude`, set `max_tokens` above the selected level's budget (for example, 16384 accommodates every preset level). Claude's compatibility endpoint does not return thinking and rejects `adaptive`; on some newer models the budget does not affect thinking depth and disabling thinking is unavailable. Some Gemini models also cannot disable thinking. Check your model's capabilities in the API documentation.

In the `qwen` preset, `low`, `medium`, and `high` send `reasoning_effort: "medium"` with llama.cpp budgets of 512 / 1024 / 2048 tokens; `xhigh` sends `reasoning_effort: "xhigh"` without an explicit budget. Budgeted levels set `reasoning_budget_message: "Conclude your reasoning and provide the answer or tool call."`. Sampling for disabled / enabled thinking is `temperature` 0.7 / 1.0, `top_p` 0.8 / 0.95, and `presence_penalty` 1.5 / 0.0; shared values are `top_k: 20`, `min_p: 0.0`, `repeat_penalty: 1.0`. These are xarness preset settings for local llama.cpp, rather than universal parameters for every Qwen endpoint.

Both forms of the `qwen` preset also send `chat_template_kwargs.preserve_thinking: true`, including at `off`, so templates supporting this option retain reasoning from previous turns. If the template strips earlier reasoning and does not support this option, retaining it in xarness alone cannot preserve the KV cache across turns. For example, the [standard Qwen3 template](https://huggingface.co/Qwen/Qwen3-8B/blob/main/tokenizer_config.json) strips earlier reasoning, while the [Qwen3.6 template](https://huggingface.co/Qwen/Qwen3.6-35B-A3B/blob/main/chat_template.jinja) supports `preserve_thinking`.

Legacy forms remain supported: `"think": ["low", "high"]` or an object with a `levels` list and no `kind` send level names literally as `reasoning_effort`. The `kind: "reasoning_effort"` preset does the same; without `levels`, it provides `low`, `medium`, and `high`. The short form `"think": "qwen"` preserves just the `on` / `off` switch, without sampling settings or budgets. Other preset names can also be given as strings, without selecting a default level.

You can also define arbitrary request fields explicitly. For example, instead of the preset, add the following `think` field to the `local` provider object:

```json
{
  "think": {
    "default": "off",
    "levels": {
      "on": {
        "chat_template_kwargs": { "enable_thinking": true, "preserve_thinking": true }
      },
      "off": {
        "chat_template_kwargs": { "enable_thinking": false, "preserve_thinking": true }
      }
    }
  }
}
```

The selected level's fields are merged into the request body as JSON. Support for these fields depends on your server and model.

### MCP

MCP adds tools from external servers. For each server, set either `command` for stdio or `url` for Streamable HTTP. The following are templates: replace the path, arguments, and URL with your MCP server's settings.

Add an `mcp` object at the top level of the configuration:

```json
{
  "mcp": {
    "local_tools": {
      "command": "/absolute/path/to/mcp-server",
      "args": [],
      "env": { "EXAMPLE_SETTING": "value" },
      "approval": "auto"
    },
    "remote_tools": {
      "url": "https://mcp.example.com/mcp",
      "headers_env": { "Authorization": "MCP_AUTHORIZATION" },
      "approval": "always"
    }
  }
}
```

In `headers_env`, specify the name of an environment variable containing the complete header value, such as `Bearer …`. Literal header values can be set through `headers`.

- `"approval": "auto"` (default) — require approval for tools the server has not marked as read-only.
- `"approval": "always"` — require approval for every call.
- `"approval": "never"` — do not request approval during an ordinary turn.
- `"tools": ["tool_name"]` — expose only the listed server tools; all are available if omitted.
- `"enabled": false` — disable the server.

Servers connect in the background at startup. `/mcp` opens a scrollable panel with their status and the available tools with descriptions, grouped by server; tools are exposed to the model as `server__tool`, and only the allowed tools are shown when `tools` is set. `xarness mcp status` prints the same connection check from the command line. Opening the panel does not reconnect or refresh servers; it shows the existing startup connection result.

For an HTTP server with OAuth, add `"oauth": {}`. xarness discovers the authorization server from the MCP metadata, registers a client (if the server supports dynamic registration) and signs in through a browser with PKCE. For a pre-registered client, provide its parameters, for example:

```json
{
  "mcp": {
    "example": {
      "url": "https://mcp.example.com/mcp",
      "enabled": true,
      "oauth": {
        "client_id": "mcp",
        "client_secret_file": "/absolute/path/to/client-secret",
        "redirect_uri": "http://localhost:8123/callback",
        "scopes": ["openid", "profile", "email"]
      }
    }
  }
}
```

`client_secret_file` contains only the client secret; alternatively set `client_secret_env` to the name of an environment variable. Public clients need no secret. The secret is read at login and stored with the session. `redirect_uri` must match an allowed redirect for the registered client; the default is `http://127.0.0.1:0/callback`, where a free port is chosen at login. The callback accepts HTTP on loopback only, while the MCP server URL itself must use HTTPS (HTTP is allowed on loopback).

Run these before starting the TUI:

```sh
xarness mcp login example
# Print the URL instead of opening a browser, e.g. over SSH:
xarness mcp login example --no-browser
# Check the connection and tool list for each server:
xarness mcp status
# Remove the local session:
xarness mcp logout example
```

Login has five minutes to finish. After signing in, restart the TUI; `/mcp` shows the connection result. On ordinary runs and tool calls xarness reuses the saved session and refreshes tokens without opening a browser. If re-authentication is required, run `mcp login` again. Login and logout also work for a disabled server; the TUI needs `"enabled": true` to connect.

Sessions are stored separately from the configuration and history, in the local data directory (`~/.local/share/xarness/mcp-oauth` on Linux; `XDG_DATA_HOME` is honored). On Unix new directories are `0700` and files `0600`. Changing the URL or `oauth` parameters requires a new login. Logout removes the local credentials but does not revoke the session on the server; open connections close when xarness exits.

### Language servers (LSP)

Configure installed stdio language servers explicitly; xarness does not discover or install them:

```json
{
  "lsp": {
    "rust": {
      "command": "rust-analyzer",
      "filetypes": { "rs": "rust" }
    },
    "go": {
      "command": "gopls",
      "filetypes": { "go": "go" }
    }
  }
}
```

The `lsp` object uses the normal configuration layers. Each server accepts `enabled` (default `true`), `command`, `args`, `env`, `filetypes` (extension without a dot → language identifier), `initialization_options`, and `settings`. For example, set `"settings": { "gopls": { "staticcheck": true } }` for gopls. Two enabled servers cannot claim the same extension; this is a configuration error.

With an enabled LSP configuration, the model receives two read-only tools:

- `find_usages`: semantic references, excluding the declaration.
- `goto_definition`: semantic definition locations.

Both take a file `path` and exactly one addressing form: `name` (one exact definition name, optionally qualified, such as `Type::method` or `Type.method`), or `line` and `column` (one-based Unicode character coordinates). Name lookup reuses `read_symbol` definitions and returns candidates for ambiguous names. For languages without tree-sitter support, use positions. Results are sorted and deduplicated, with at most 50 locations, an explicit truncation notice, enclosing definitions where available, and one line of context. Results outside the working root show locations without reading their contents; their columns are marked with the server's encoding.

`read_symbol` supports `.svelte`: functions, classes, and types inside JS/TS `<script>` blocks (including module scripts), plus named `{#snippet}` blocks. Results use the original component source lines. These definitions also appear in the repository map and support LSP name addressing; comments, ordinary markup, and CSS are not parsed as script code.

Servers start lazily on the first query, with one shared connection per server and tool working root. A subagent using the same root shares the connection; a different directory uses a separate workspace. Subagent tool allowlists still apply: include `find_usages` and/or `goto_definition` to allow navigation. Input paths outside the root require approval.

Open documents are compared with disk before navigation and synchronized with increasing versions; registered file watchers also deliver create, change, delete, and rename events from tools, shell commands, and external editors. Initialization times out after 30 seconds; navigation has a separate shared 30-second deadline for readiness, the request, and retries when the workspace snapshot changes. For rust-analyzer, the client requests `experimental/serverStatus` and waits for `quiescent: true`; other servers use active progress operations, with no universal indexing-complete guarantee. If loading starts during a request, its result is requested again after loading finishes. Cancelling a tool cancels its request and preserves the server; a later call reconnects after a crash. Connection errors, workspace loading errors, unsupported capabilities, timeouts, and successful empty results are distinct, with no automatic text-search fallback. Progress and degraded server health are shown in results and `/lsp`.

`/lsp` shows connection status, capabilities, progress, the last error, and bounded stderr logs. Server requests to apply edits are rejected. Diagnostics, hover, refactoring, and call hierarchy are outside this version. MCP, the repository map, `grep`, and `read` remain independent; connecting or losing a server does not change tool schemas or rebuild the map.

Tests use a controlled Python 3 stdio server. To additionally run the real rust-analyzer/gopls checks with both servers and toolchains installed:

```bash
cargo test real_language_servers -- --ignored --nocapture
```

### Project instructions and skills

Put project instructions — validation commands, conventions, and constraints — in `AGENTS.md` in the launch directory. The file is read at startup and added to the system prompt. Parent directories and subdirectories are not searched.

Skills are reusable instructions stored in `<name>/SKILL.md` files. Directories are searched in this order of precedence:

1. `./.xarness/skills/`
2. `./.agents/skills/`
3. `~/.config/xarness/skills/`
4. `~/.agents/skills/`

If multiple skills share a name, the first one found wins. Example `.xarness/skills/review/SKILL.md`:

```markdown
---
name: review
description: Review changes for bugs and missing checks
---
Read git diff, identify potential bugs, and report file paths and reasons.
```

Users invoke a skill with `/review [task]`; the model can load it based on its description. `/skills` lists the catalog. The built-in `/plan` is available without any files; a custom skill named `plan` replaces it.

Configure additional compatibility directories and disabled skills as follows:

```json
{
  "skills": {
    "compat": ["agents", "claude"],
    "disabled": ["unused-skill"]
  }
}
```

This `compat` setting adds `.claude/skills` in both the project and home directories to the search path.

### Subagents

Define helpers for individual tasks in `./.xarness/agents/<name>.md` or `~/.config/xarness/agents/<name>.md`. Project definitions take precedence; there are no built-in subagents.

Example `.xarness/agents/reviewer.md`:

```markdown
---
name: reviewer
description: Reviews code for bugs without editing files
tools: [read, read_symbol, outline, grep, list_dir]
---
Examine the specified code and return a list of issues with explanations and file paths.
```

List `read`, `read_symbol` and `outline` separately in `tools`. Legacy lists can still use `read_file`.

Grant `replace`, `insert`, `delete_lines` and `replace_symbol` separately in `tools`. Replace legacy `edit_file` entries with the capabilities you need. Permissions do not migrate automatically.

The main agent invokes a helper through the `agent` tool. The subagent gets its own context and returns a final report. Add an `agents` object at the top level of the configuration to select the helper's model:

```json
{
  "agents": {
    "reviewer": {
      "model": "local/my-model",
      "enabled": true
    }
  }
}
```

If `model` is omitted, the calling agent's model is used. You can add `"think": "off"` to the `reviewer` object if that level is configured for the model. The optional `extra` object supplies JSON request fields that override the selected `think` level.

By default, consecutive subagent calls in a single response run in parallel; background calls are also available. For a server with a single slot, set `"agents_parallel": false` **at the top level of the configuration**. `/agents` opens execution inspection; `/agents list` lists definitions. A single available execution opens directly; otherwise you see the list, including an explicit empty state. Use arrow keys to select a row, `Enter` to open output, and `Left` to return to the list. Other starts and completions never switch the output you are reading.

Only `/agents` and `/mcp` open inspection. Within the panel, `/` begins ordinary slash-command entry, allowing section changes within the same visit. `Up` / `Down`, `PgUp` / `PgDn`, and `Home` / `End` navigate the selected output; `End` resumes following its end. The wheel scrolls the viewport under the pointer independently of the conversation. New output preserves your reading position when scrolled up; resize keeps the nearest source passage.

Every execution whose output you open remains readable after completion, with its terminal status and scroll position, until you close inspection. Switching between executions, the list, and MCP keeps these results. `Esc` closes the entire panel and releases completed results; reopening does not restore them. Running agents continue. Close the panel to write an ordinary message; unfinished slash-command text remains in the editor after closing.

## Using the terminal interface

| Command | Action |
| --- | --- |
| `/model [provider/model_id]` | List models or switch the current model. |
| `/think [level]` | List or select a reasoning level. |
| `/plan <task>` | Explore the project and propose a plan. |
| `/compact [focus]` | Replace history with a summary; optionally specify what to preserve. |
| `/clear` | Clear history and start a new session. |
| `/resume [n]` | List saved sessions or load one. |
| `/map` / `/map show` | Rebuild / display the repository map. |
| `/mcp` | Open existing MCP information in the panel. |
| `/lsp`, `/skills`, `/agents list` | Inspect extensions and agent definitions. |
| `/agents` | Open the run list or the sole execution’s output. |
| `/stats` | Show statistics. |
| `/help`, `/quit` | Show help / quit. |

`/stats` breaks down read and search calls and output sizes by model. The median covers only turns with such calls. After an outline, it counts the first read with the same path in a later response within that turn. Pathless reads do not count as follow-ups. Calls and errors are shown separately for each editing tool, with a separate count for `replace_all`. These counters cover activity since session start or `/resume`.

For the last prompt, including restored history, `tool results` and `tool_args` show estimated token totals, call counts and maximum tokens per call for each tool. The `compaction` label identifies a request to summarize history. For each model, `uncached prompt` separates the first request from the sum of subsequent requests since session start or `/resume`.

When the server reports `usage.completion_tokens_details.reasoning_tokens`, the log records the count per request. In `/stats`, `completion` includes reasoning tokens. The `reasoning` subtotal shows how many requests supplied the count.

The `shell read` and `shell search` estimates count the full output of each matching `run` once. Searches (`grep`, `rg`, `git grep`, `find` and others) take precedence over reads (`sed`, `cat`, `head`, `tail`). Only standalone commands and pipeline heads count. Filters such as `cargo test | grep failed` are excluded.

`Enter` sends a message; `Shift+Enter` / `Alt+Enter` / `Ctrl+J` insert a new line; `Tab` completes commands and arguments. `Esc` closes inspection even during slash-command entry; outside inspection it interrupts the current turn subject to editor completion handling. Background tasks continue after an interruption. `PgUp` / `PgDn` scroll the active view and the wheel scrolls the viewport under the pointer; outside inspection, `↑` / `↓` browse input history. `Ctrl+L` fully redraws the screen to clear display artifacts. An approval temporarily owns input and suspends inspection navigation. When it arrives during inspection, explicitly choose an answer with arrow keys or `Tab` after it appears, then press `Enter`; an accidental `Enter` cannot approve the tool. A rejection reason is edited separately from the pending command, which is restored after the answer. During approval, `Esc` interrupts foreground work before it can close inspection; background agents survive.

Sessions are saved automatically in `./.xarness/sessions/`. Saving and loading run in the background in order; normal exit waits for pending writes to finish. Save failures are shown in the interface. `/resume` lists them, and `/resume <n>` loads session number `<n>`. At startup, sessions older than `session_max_age_days` (30 by default) are deleted automatically. To continue the latest session in the same project:

```bash
xarness --continue
# or xarness -c
```

Command line: `xarness --help` lists all flags and subcommands (`xarness mcp --help` for `mcp`); `xarness --version` prints the version.

History is sent intact: xarness never drops older turns or tool results to make room. Near the limit it shows the window size and output reserve. If the next request cannot fit, the turn stops and suggests `/compact` or `/clear`. `/clear` starts a new session and keeps the old log. Automatic compaction requires the `auto_compact` setting.

If the next request cannot fit, xarness first releases reasoning from completed turns and earlier steps of the current turn, keeping the latest assistant reasoning in the current turn and all messages, tool arguments, and results. The cleanup updates session memory so discarded reasoning cannot reappear in later turns. The interface shows the estimated tokens released; part of the cache prefix is rebuilt. If the request still does not fit, the turn stops. This cleanup does not summarize history or replace `/compact`.

If a `/compact` request is estimated to exceed the window, xarness removes all reasoning from the copy used for summarization. If the server reports overflow while the request still contains reasoning, xarness retries once without it. Failed compaction leaves the original history intact.

`/compact` reads the entire history, in chunks if necessary, and appends a JSONL `checkpoint` without deleting earlier records. `/resume` loads the latest checkpoint and subsequent messages. After manual compaction, send a message to continue the task. Failed or cancelled compaction leaves history unchanged.

Diagnostic `meta` records contain timestamps, version, model, request IDs, window size and its source, output reserve, estimated and actual token counts, timing, and request outcomes. Output limits, errors, and cancellations are recorded separately. Metadata never enters model history; reasoning and live subagent transcripts are not persisted.

At startup, xarness checks whether the working directory is inside a Git worktree. The `diff` tool is unavailable outside a worktree or when Git is missing. Restart xarness after `git init` to enable it.

The `diff` tool shows changes under the working directory against `HEAD`. It combines staged and unstaged edits and shows renames as deletions and additions. An explicit `path` may point outside the working directory; it is then diffed inside the Git repository that contains it, and the request requires approval like any other outside-root path.

- `diff()` lists files, added and deleted line counts, and changed definitions for supported languages. The overview checks definitions in up to 32 files with at most 5000 changed lines each. Untracked files are marked with `?`. Use `read` for their contents.
- `diff(path="src/agent.rs")` shows a patch with one context line. Large patches default to a numbered hunk index. Use `mode="patch"` to request the contents directly. When output exceeds the budget, the tool saves the complete result and provides a path and offset to continue with `read`.
- `diff(path=["src/tools/read.rs","src/tools/symbol.rs"], context=0)` shows changes in both files without neighboring lines. Any explicit `context` from 0 to 50 requests a patch. Duplicate paths count once. When the patches exceed the shared budget, `diff` keeps file order, shows small patches in full and indexes the remaining files. Each index gives the total hunk count. Only some headers may fit. To fetch a hunk, use its file path, number and the same `context`.
- `diff(mode="signatures")` lists files and affected declarations under the same limits as the overview. The markers `-`, `+` and `~` indicate previous, new and unchanged signatures respectively. Use the optional `path` to select one or more files.
- `diff(path="src/agent.rs", symbol="drive")` selects hunks containing changes within the definition on either side of a single file's patch. A hunk may include neighboring edits.
- `diff(path="src/agent.rs", hunk=[2,3,5])` selects hunks in patch order from one file. A single number also works. Hunk numbers start at one and depend on the edits and context size. Keep the default context when selecting from the index. Use `read` before inserting or deleting lines.

The `/stats` breakdown counts each call once. Hunk and symbol selections appear as `diff hunk` and `diff symbol`, signatures as `diff signatures`, path arrays as `diff batch`, and explicit single-file patches as `diff patch`. Other calls appear as `diff file` or `diff overview`. The `shell diff` estimate tracks `git diff` via `run` separately.

- `read(path)` shows numbered lines. Files over 4096 bytes get an outline when available. Use `offset=1` to request text directly.
- `outline(path)` lists definitions, line ranges and the total line count.
- `read_symbol(symbol=["Type::method", "helper"])` searches the project for definitions. Use `path` to restrict the search to a file or directory.

**Local dependencies**

Use virtual paths with `read_symbol`, `outline`, `grep`, `list_dir` and `read`. For example, `outline(path="cargo:tokio")` shows the package layout and `read_symbol(path="cargo:tokio/src/sync", symbol="Mutex::lock")` looks up a method in a subdirectory. For file contents, give the full path, e.g. `read(path="npm:react/package.json")`.

| Path | Where xarness looks |
|---|---|
| `cargo:name`, `cargo:name@1.2.3` | Local sources from `cargo metadata --locked --offline` for the host platform. Select an exact version when several match. |
| `go:example.org/mod/pkg` | Longest matching module path from `go list -m -json all`, including replacements. Module downloads are disabled. |
| `py:pkg.module` | Sources in `.venv`, then `VIRTUAL_ENV` and the standard `python3` directories. The package is never imported. |
| `npm:@scope/pkg` | Nearest package installed in `node_modules` in the working directory or its ancestors. Supports JS and TS. |
| `bin:script` | Executable text file on `PATH`. Extensionless scripts use the shebang for language detection. The script never runs. |

Virtual paths are read-only and require the same approval as external files before lookup. For Cargo and Go, xarness caches resolved paths and checks manifests and lockfiles in the working directory and its ancestors for changes. Directory outlines cover the top level and `src/`. Narrow the path to inspect a subdirectory.

In content mode, `grep` accepts `context` (0 to 50, default 0) for lines before and after each match. Overlapping ranges merge. Matches use `path:number:` and context lines use `path-number-`. When available, matches include the innermost definition and its line range, for example `[in App::update:42-58]`.

Three tools edit whole lines and definitions.

- `insert` inserts lines before or after a 1-based `line`. Set the required `position` to `before` or `after`. Supply only the new lines with indentation in `text`.
- `delete_lines` removes `start_line` through `end_line` inclusive. Use the same number twice for one line.
- `replace_symbol` replaces a full definition. Read one symbol with `read_symbol(symbol, path)` first. Use the exact name from the header and include any desired comments, attributes and indentation in the replacement. Use `replace` for ambiguous names or definitions that share lines with other code.

Read complete lines with `read` before editing. An insertion requires only its anchor line. If the range was not fully read, the edit leaves the file unchanged and returns numbered lines for review when reading is allowed. Continue truncated results at the given `offset`. Read changed lines again. Consecutive insertions and deletions at disjoint locations in one file run bottom to top using original line numbers. Each operation has its own access check.

Use `replace` for a substring. The nonempty `old_string` must match once unless you set `replace_all` to `true`. An empty `new_string` deletes the match.

```json
{"path":"src/main.rs","old_string":"start()","new_string":"start_server()"}
```

The editing tools report the path, line range or replacement count, and net change in file length in lines. With read access, the model also gets a compact diff. Long changes show both ends of the removed and added blocks, the number of skipped lines and a read offset. If the search fails, `replace` shows the closest match when available.

Individual tool results still have output limits. Full command output and truncated outlines and symbol results are saved in `./.xarness/tmp/`, and shortened file reads include a continuation offset. Temporary files are cleared at startup and on `/clear`. The session and temporary directories each get their own `.gitignore`.
