# EGM Lite Checklist — server-derived think levels (Option C: hybrid)

**Task:** Populate `/think` with the server-reported `reasoning_effort` levels for providers
whose `models` list is empty (fetched from the server), with config `think` always taking
priority. Scope: **C (hybrid)** — server-derived where the server provides it (llama.cpp
`/props`); config preset remains the fallback (vLLM, Qwen binary thinking).

**Baseline:** last commit `849b85c`. The working tree at exec-start already carries uncommitted
work that is the base for this task: the `fill_models` feature, the P3 "models-not-loaded" fix,
and the provider-think inheritance tests. Option C layers on top. The Section 4 diff review
measures Option C's changes against this working-tree state, not HEAD. Untracked
`docs/designs/plugins.md` is unrelated to this task and excluded.

**Spec Review Status:** Verified [✅ LGTM]
**Diff Review Status:** Verified [✅ LGTM]

## Change targets

- [x] 1. **`LlmProvider::reasoning_effort_levels`** — new trait method returning
  `BoxFuture<'static, Option<Vec<String>>>`, default `async { None }.boxed()`, alongside
  `context_window` / `list_models` — [src/domain/ports.rs](src/domain/ports.rs#L60-L80).
  Rationale: server-derived reasoning-effort levels, paralleling the existing server-query methods.
- [x] 2. **`OpenAiProvider::reasoning_effort_levels`** — `GET {root}/props` (`root` = `base_url`
  minus trailing `/v1`), 2 s timeout, bearer auth; parse `chat_template_caps.reasoning_effort_levels`
  (string array) → `Some(levels)` if non-empty, else `None`; graceful on any failure — mirror
  `context_window`, [src/adapters/openai.rs#L52-L64](src/adapters/openai.rs#L52-L64).
  Rationale: only server that exposes the levels; reuse the existing `/props` fetch pattern.
- [x] 3. **`fill_models`** — in the `p.models.is_empty()` branch, build the provider once and fetch
  `list_models` and `reasoning_effort_levels` in parallel; after populating `p.models`, if
  `p.think.is_none()` and levels are non-empty, set `p.think = Some(derived)`. Never override an
  existing config `think`. Explicit-models providers still make no `/props` request —
  [src/adapters/mod.rs#L24-L53](src/adapters/mod.rs#L24-L53).
  Rationale: Option C core — server-derived with config priority and no behavior change for
  explicit lists.
- [x] 4. **`config.rs` — expose the `reasoning_effort` wire mapping** — add
  `impl ThinkConfig { pub(crate) fn from_reasoning_effort_levels(names: Vec<String>) -> Self }`
  reusing `effort_levels` — [src/config.rs#L178-L186](src/config.rs#L178-L186).
  Rationale: single source of the `{ "reasoning_effort": lvl }` patch; DRY.
- [x] 5. **Tests** —
  - `openai.rs`: mock `/props` → levels present / field missing / empty array / 404.
  - `adapters/mod.rs`: derived when models empty; config `think` not overridden; empty levels keep
    `p.think` `None`; explicit-models provider makes no `/props` request (assert no connection).
  - `config.rs`: `from_reasoning_effort_levels` builds `default: None` and the correct level map.
- [ ] 6. **(optional, P2) Startup info line when levels are derived** — requires `fill_models` to
  return a per-provider summary and `App::new` to log it (signature change + `App::new`
  test-construction updates across `path_tests`) — [src/tui/app.rs#L372-L394](src/tui/app.rs#L372-L394),
  [src/tui/mod.rs#L40](src/tui/mod.rs#L40). Drop for minimal; `/think` populates regardless.

## Deferred empirical tests / risks / exclusions

- `[⏳ ACK]` The user's actual llama.cpp build returns a **non-empty** `reasoning_effort_levels`
  for their model, with `/props` enabled. Scheduled empirical test (user, before relying on the
  feature): `curl -s <root>/props | jq .chat_template_caps.reasoning_effort_levels`. The build is
  defensive (graceful absence), so it is safe even if empty — but an empty result means Option C
  populates nothing for that model and the config preset (Option B) is the only path.
- Exclusion (pre-review): **vLLM enumeration** — out of scope; no endpoint exists, vLLM falls
  through to the config preset.
- Exclusion (pre-review): **Qwen binary thinking** (`enable_thinking` on/off + budgets) — the
  server does not enumerate it; remains a config preset.
- Exclusion (pre-review): **synthesized `off` level** — derive exactly the server's
  `reasoning_effort_levels`; do not add an `off`/`none` level, to avoid sending a value the
  template may reject (`reasoning_effort_rejected` → 400).
- No accepted CONTEST rationales yet (first checklist).

---

### 🔍 Assumption Lifecycle Legend:
- `[⚠️ UNVERIFIED]`: Siloed external contract. Requires indisputable evidence to verify.
- `[⏳ ACK]`: Acknowledged assumption. Factual evidence unavailable; risk accepted and opaque-box
  empirical test strictly scheduled.
