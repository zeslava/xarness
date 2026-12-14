# Alternatives: think levels for server-fetched models

> **BLUF:** "Get think levels from the server" is not uniformly impossible — it splits on the
> server. llama.cpp reports the `reasoning_effort` levels its template renders in
> `GET /props` (`chat_template_caps.reasoning_effort_levels`), and xarness already queries that
> same `/props` for `n_ctx`, so deriving the levels is bounded. vLLM reports nothing. And even
> on llama.cpp this covers only the `reasoning_effort` dimension, not the Qwen-style binary
> `enable_thinking` on/off + budget mechanism — those still need a config preset.

## What the servers expose (verified)

- **llama.cpp** — `GET /props` returns `chat_template` and `chat_template_caps`; the caps
  include `reasoning_effort_levels`, "lists the `reasoning_effort` values the template renders
  distinctly, from lowest to highest". It is a capability probe, not model metadata, and it is
  in `/props`, **not** in `/v1/models`. Source: llama.cpp commit
  [`1b4554e "server: expose the reasoning effort levels of the chat template"`](https://github.com/ggml-org/llama.cpp/commit/1b4554eff124a8f0033bc09b3f708a5e51cbda15)
  and the [llama-server endpoint tour](https://mvysny.github.io/llama-server-endpoints/).
  Empty `reasoning_effort_levels` means the template does not render `reasoning_effort` at all
  (e.g. a Qwen3 binary-thinking template).
- **vLLM** — `/v1/models` reports `id`/`max_model_len`/`owned_by` only; there is no `/props`
  and no endpoint that enumerates reasoning levels. Thinking is a request parameter
  (`chat_template_kwargs.enable_thinking`, `thinking_token_budget`, `reasoning_effort`); the
  levels are a client-side contract the user must declare. Source:
  [vLLM OpenAI-compatible server docs](https://docs.vllm.ai/en/latest/serving/online_serving/openai_compatible_server/).

## What xarness does today (grounding)

- `list_models` fetches `/v1/models` and parses only `id`/`name`/`max_model_len`
  ([src/adapters/openai.rs#L68-L84](src/adapters/openai.rs)); no thinking levels.
- `context_window` already `GET /props` and reads `default_generation_settings.n_ctx`
  ([src/adapters/openai.rs#L52-L64](src/adapters/openai.rs)) — the same endpoint that carries
  the caps, so the fetch pattern (2 s timeout, ignore absence) already exists.
- `think` is sourced only from config: provider-level inherited at resolution in
  `ProviderConfig::model` ([src/config.rs#L410-L417](src/config.rs)), then read by the TUI
  startup ([src/tui/app.rs#L414](src/tui/app.rs)), `/think`
  ([src/tui/app.rs#L1636-L1667](src/tui/app.rs)), completion
  ([src/tui/app.rs#L1056-L1066](src/tui/app.rs)), and `think_patch`
  ([src/tui/app.rs#L1515-L1525](src/tui/app.rs)).
- When a provider's `models` is empty, `/think` is empty — there is no server-derived fallback.

## Option A — Derive `reasoning_effort` levels from `/props` (llama.cpp)

For a provider whose models came from the server, also read
`chat_template_caps.reasoning_effort_levels` from `/props`. If non-empty, synthesize a
`reasoning_effort`-style `ThinkConfig` (`default: None`, `levels: { <lvl>: { "reasoning_effort":
<lvl> } }`) — xarness already builds this exact wire shape via `effort_levels`
([src/config.rs](src/config.rs)) — and attach it to the fetched model(s).

- Pro: server-authoritative levels, zero config, exactly the user's ask for llama.cpp.
- Pro: reuses the existing `/props` fetch pattern; no new endpoint contract to invent.
- Con: covers only `reasoning_effort` models. A Qwen3 binary-thinking template reports empty
  `reasoning_effort_levels`, so `/think` would still be empty — needs a preset (Option B).
- Con: `/props` may require the server to be started with `--props` (version/flag dependent) —
  must fail gracefully like `context_window` already does.
- `[⏳ ACK]` The user's actual llama.cpp build returns a **non-empty** `reasoning_effort_levels`
  for their model. Empirical test scheduled: `curl -s <root>/props | jq
  .chat_template_caps.reasoning_effort_levels` before implementation.

## Option B — Config preset (provider- or model-level `think`)

Set `think` at the provider level; inherited by every fetched model
([src/config.rs#L410-L417](src/config.rs)). Works today, documented
([README.md#L134](README.md)), tested. This is the only source for vLLM and for Qwen binary
thinking. `think` in config must always win over any server-derived value.

## Option C — Hybrid (recommended): server-derived when available, preset as fallback

Combine A and B: prefer config `think`; if absent and the models were server-fetched, try to
derive `reasoning_effort` levels from `/props`; if that yields nothing, leave `think` empty
(server default). One code path in `fill_models` / `context_window`, no new config surface.

- Pro: gives the user's requested behavior where the server can provide it, without breaking
  vLLM or Qwen-binary (they fall through to B).
- Con: two sources of `think` to reconcile (config wins — must be explicit and tested).

## Rejected

- **Enumerate vLLM levels from the server:** not possible — no such endpoint exists.
- **Derive Qwen binary-thinking "levels" from the server:** the server does not enumerate the
  `enable_thinking` on/off + budget ladder; only `reasoning_effort` is reported. A Qwen preset
  (Option B) remains the only source.

## Open decisions

1. Scope: only Option A (llama.cpp `reasoning_effort`), or the full hybrid C?
2. Default level when derived: leave `default: None` (server default) or pick the lowest level?
3. Do you want a log line saying "levels derived from server" vs silent?
4. `[⏳ ACK]` empirical check of the user's `/props` output (Option A caveat) — run before or
   as part of implementation?
