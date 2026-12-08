# Sidebar for agents and MCP

* **Author:** Slava
* **Status:** Implemented
* **Date:** 2026-12-08

## Overview

Provide one sidebar for inspecting agent runs and existing MCP information. The interaction is open, inspect, close. Only `/agents` and `/mcp` open the sidebar. Opening inspection makes its navigation available without requiring a separate focus-switching step; closing it returns the user to the conversation. There are no opening shortcuts or clickable opening controls.

The agent section lets the user choose a running execution and read its output independently of the main conversation. During one open-sidebar visit, every execution whose output the user opens remains available if it finishes. The user can switch between those results until Esc closes the sidebar and releases completed views. This is the author's selected retention option B; it does not require an archive of executions that the user never inspected.

The MCP section presents the existing server list, status information, tool counts, and errors. Its connection logic, status meanings, and update timing remain as they work today. Moving this information into a sidebar does not introduce continuous monitoring.

## The Problem

The existing subagent pane always follows the end of its output. Page keys and the mouse wheel change the main conversation's scroll position, so earlier output in the pane cannot be read independently. The heading advertises `/agents next`, but the parser does not support that command; repeating `/agents` currently cycles through agents and closes the pane.

Completion removes the live transcript and can close a view while the user is still reading it. Simply retaining transcripts would be incorrect: foreground display labels can recur, and the current UI uses transcript existence as evidence that an agent is running. Readable completed output and ongoing execution must remain distinguishable.

MCP information currently appears in the main conversation through `/mcp`. The user wants to inspect the list and its existing statuses in the sidebar. Changes to MCP connection management are unnecessary for that request.

Inspection also shares keys with the editor, completion menus, and tool approvals. Its navigation must have a clear recipient so selecting a row cannot accidentally submit a message or approve an unrelated tool call.

## Goals

* Open agent or MCP inspection, navigate its content, and close it with Esc without a separate manual focus switch. Define higher-priority approval and cancellation behavior before implementation.
* Let the user select an individual agent execution. New starts and completions must not unexpectedly replace the content being read, and repeated executions of the same agent must not mix their output.
* Scroll inspected output independently of the main conversation. When reading earlier output, new text must not move that reading position; returning to the end resumes following.
* Keep the output of executions inspected during the current sidebar visit available after they finish, with a state that distinguishes ongoing work from a terminal outcome. Switching views does not discard these results; Esc closes the sidebar and releases its completed views.
* Open inspection through the normal slash-command editor only. Keep command submission behavior as today; do not add a separate action that opens inspection over an existing draft. Navigation must not edit or submit editor contents, and an approval reason must not consume unrelated command text.
* Show the existing MCP information in the sidebar while preserving current connection and status behavior, including existing loading, error, and empty states.
* Keep navigation hints consistent with implemented actions and maintain usable inspection in narrow terminals and after resize.
* Preserve access restrictions, tool approvals, atomic history commits, stale-event rejection, session reset boundaries, and delivery of background reports between turns. Inspection itself must not send model messages or cancel work.

## Non-Goals

* Starting, stopping, or messaging agents through the sidebar; managing configured agent definitions.
* Archiving or persisting every completed agent transcript, or restoring live subagent transcripts from a saved session.
* Changing MCP connection setup, status meanings, update timing, authentication, configuration, or reconnection behavior; adding disconnect monitoring.
* Requiring an expanded MCP tool catalog or schema browser in the first version. Existing detailed inspection routes remain available.
* Adding sections for LSP, skills, metrics, or other services in this change.
* Opening shortcuts, clickable opening controls, or a mechanism to open inspection over an existing conversation draft.
* Changing model prompts, tool schemas, model-visible history, compaction, or background report scheduling.

## Open Questions

No unresolved product or architecture decisions remain within this scope. The implementation uses visit-scoped retention of inspected executions, command-only opening, independent viewports, and execution identities scoped to the session.

## Critical User Journeys

### Read an agent while it finishes

* **Given:** An agent's output is open and the user has scrolled to an earlier part.
* **When:** The agent produces more output and then finishes.
* **Then:** The reading position remains stable, its state changes to the known terminal outcome, and the view stays open until explicit dismissal. Another execution with the same display name cannot append to it.

### Inspect existing MCP information

* **Given:** MCP has its ordinary current startup state, whether pending, successful, failed, unconfigured, or all disabled.
* **When:** The user opens the MCP section.
* **Then:** The sidebar presents the existing information with its current meanings and update timing. Opening it makes no connection request. Closing it returns to the conversation.

### Switch between inspected results

* **Given:** The sidebar has stayed open while the user inspected executions A and B, and both have now finished.
* **When:** The user returns to the agent list, selects A, then B, or temporarily visits the MCP section.
* **Then:** Both inspected outputs remain available with their independent reading positions. Esc closes the sidebar and releases both completed views. They are not restored when inspection is reopened.

### Receive an approval during inspection

* **Given:** A sidebar is open, possibly with an unfinished slash command in the editor.
* **When:** A foreground or background tool requests approval.
* **Then:** The visible approval interaction has one explicit input recipient. A previously pending sidebar Enter must not approve the tool, command text must not become a rejection reason, and inspection resumes after the approval interaction with its visit and reading positions preserved. The input contract below defines this behavior.

## Technical Plan

### State and data boundaries

One sidebar has a visible screen: closed, agent list, an agent's output, or MCP information. The visible screen determines navigation without introducing an additional manual focus toggle. Conversation editing, approval input, selection in a list, and scrolling a document are different state concerns.

Execution identity must be independent of the human-readable agent label. Every start, text fragment, tool/approval update, and terminal outcome must be attributable to the same execution. Reusing an agent definition or a parallel-group label must never reuse the identity of a retained view.

Whether an execution is still active must not depend on whether readable output exists. Active executions continue receiving valid events even when the sidebar is closed. Completed readable output is governed by the retention choice below; it does not keep a background job alive or affect model report scheduling.

```mermaid
flowchart LR
    F[Foreground agent events and parent run ID] --> V[Validate execution and session]
    B[Existing separate background channel] --> V
    V --> R[Active execution state and readable output]
    R --> S[Sidebar screen and selected execution]
    M[Existing MCP startup result] --> S
    S --> U[Existing split layout and text renderer]
    K[Keyboard and mouse events] --> O[Visible input recipient]
    O --> S
    O --> A[Existing approval policy]
    O --> E[Conversation editor]
```

### Lifecycle and event correctness

`src/agent.rs` needs UI execution identity and an individual terminal outcome for each subagent, including a fast child that ends before its parallel siblings. Emit this outcome when that execution ends, before waiting for the entire parallel group. Preserve the existing foreground result, background report, and atomic assistant/tool-result commit paths.

`src/tui/app.rs` must stop using a parent's ordinary tool result as permission to delete all foreground readable output. A terminal event marks the execution inactive and applies the selected retention rule. A tool error is not itself proof that the agent failed; derive the terminal outcome from the execution result. Preserve an explanatory error or interruption marker in any retained output.

Validate foreground events against the current parent `run_id` and execution identity. Background starts as well as subsequent events need a session-generation boundary so events queued before `/clear` or successful `/resume` cannot recreate old views. Retained buffers must not make an otherwise stale event acceptable. Reset closes inspection, clears readable buffers, and preserves existing cancellation/report rules for the departing session.

### Input and navigation boundaries

`/agents` selects the agent section instead of cycling between runs and closed state. It opens the output directly if exactly one active or retained execution is available; otherwise it shows the list, including an explicit empty state. Repeating the command while the sidebar is already open does not end its visit or release retained output. `/agents list` remains the route for configured definitions. `/mcp` selects the existing MCP information. Unsupported `/agents next` is removed from hints.

Only these slash commands open or select sidebar sections; there are no new opening shortcuts, clickable openers, or section-switching hotkeys. The commands use the existing editor and submission path. Opening over an existing draft is outside scope: entering a command requires replacing or clearing that text, as it does today. The sidebar must not automatically park an earlier message, restore an overwritten message, or interpret it as part of the command.

While viewing the sidebar, typing `/` enters normal slash-command editing in the existing command line. That visible command-entry state owns its text, cursor, completions, paste, and Enter. Submitting `/agents` or `/mcp` selects the requested section within the same visit, preserving inspected results. Other slash commands retain their existing behavior; `/clear` and successful `/resume` reset inspection as described above. This is command entry, not an additional focus-switch gesture. Do not send ordinary message text from a sidebar navigation key.

Outside visible command entry or approval, sidebar navigation has this contract:

| Input | Agent list | Agent output | MCP information |
| --- | --- | --- | --- |
| Up / Down | Select the previous / next row | Scroll one line | Scroll one line |
| Enter | Open the selected execution | No action | No action |
| Left | No action | Return to the run list | No action |
| PageUp / PageDown | Move by a visible page | Scroll a visible page | Scroll a visible page |
| Home / End | Select the first / last row | First line / follow the end | First / last line |
| `/` | Begin slash-command entry | Begin slash-command entry | Begin slash-command entry |
| Esc | Close the entire sidebar | Close the entire sidebar | Close the entire sidebar |

Clicking a run inside an already open list selects and opens it. A visible back-to-list target performs the same action as Left. Such navigation cannot open a closed sidebar. Wheel events scroll their own viewport. Ordinary text/paste outside slash-command editing and approvals does not edit or submit a conversation message; the visible footer tells the user to close inspection to write a message. While the sidebar is open, Esc closes it even if a slash command or its completion menu is being edited; leave the unfinished editor contents available on return to the conversation.

Approvals remain subject to the existing access and approval policy and temporarily suspend sidebar input without ending the visit. Keep the pending editor text/cursor separate from approval-reason input and restore them when the approval is answered. The approval must be visibly presented before it can accept navigation or a decision. If it arrives during sidebar inspection, begin with no selected answer; a deliberate Left/Right/Tab selection is required before Enter can answer. A bare Enter intended for the sidebar therefore cannot become approval. This only changes ownership and presentation of the existing approval choices, not access checks or the meaning of yes, allow for session, and no.

Use the existing cancellation precedence: Esc during an active approval interrupts foreground work; it does not count as ordinary sidebar close, and background work survives. Otherwise an open sidebar consumes Esc as close; Esc with no sidebar or higher-priority editor interaction retains existing foreground cancellation behavior. Existing global Ctrl+C, quit, and redraw controls keep their current meanings and are not new opening bindings. After each event is consumed, it cannot fall through to a second recipient. The implementation must apply this ownership before current newline/paste early returns.

### Independent scrolling and rendering

Use the existing split log area: at its current wide threshold the sidebar is beside the conversation, and on narrow terminals it occupies the existing lower split. Header hints must remain usable at the actual width. During resize reflow, preserve the nearest surviving source passage to the current reading anchor and clamp its mapped position to the new viewport bounds; width-only reflow does not count as new output. A new resize/drag configuration system is outside this change.

The main conversation and inspected content need independent visible areas, positions, follow flags, and unseen-output tracking. Wheel events use the pointer's actual inner viewport; PageUp/PageDown use the visible input recipient. List selection is independent of document scroll position. A redraw must not scroll an unrelated viewport.

For live output, following is enabled at the end and paused when the user scrolls up. Content growth preserves the visible anchor while paused. Reflow after resize is not new output and does not increase unseen counts. The implementation must address logical positions above 65,535 rows; narrowing a total or offset to `u16` is insufficient. Reuse the existing `Log` preparation and painting where possible, with a bounded rendering window at the terminal API boundary; do not truncate readable content to satisfy that API.

### MCP presentation only

`App::mcp_status` and `App::on_mcp` remain the source of the current status information. The sidebar can project that existing data or text without changing `connect_all`, transports, service ownership, error semantics, or timing. Preserve existing pending, absent, disabled, count, and error behavior. Do not invent live availability labels or trigger status refreshes on open. The MCP adapter and configuration need no changes for this feature.

### Retention — Option B selected by the author

A sidebar visit begins when a closed sidebar is opened and ends when Esc closes it or a session reset clears it. Moving between the agent list, agent outputs, and MCP section does not end the visit. Temporarily handling an approval does not end it either.

Track the execution IDs whose output the user actually opens during the visit; merely highlighting a list row does not mark its output inspected. Opening the only available execution directly does mark it inspected. Keep the output and viewport state of these executions if they reach a terminal outcome, so the user can return to them through the run list. Other starts and completions must not steal the selected view.

On a terminal event, remove the execution from active membership. Retain its readable buffer if its output was inspected during this visit; otherwise release it. List rows therefore represent active executions plus completed executions inspected in the current visit. A retained buffer must not allow subsequent activity events to reopen or mutate a terminal execution.

On Esc close, clear the visited set and release every retained terminal buffer. Do not stop or discard the ongoing execution of live agents; their output remains available while they run and can be inspected on a later visit. A live execution that finishes after close is released unless the user inspected it during a new visit. Closed completed views cannot be reopened.

Foreground interruption marks affected executions interrupted; keep already inspected output under the same visit rule, while background work continues. `/clear` and successful `/resume` clear the visit and all readable buffers for the departing session, in addition to the existing cancellation behavior. Persist neither the visited set nor live transcripts.

The selected tradeoff is that memory grows with the number and size of inspected outputs while the sidebar stays open. Do not silently evict or truncate them. This is a visit-scoped set of inspected results, not a session-wide archive. Option A, retaining just one completed view and requiring close before another selection, was not selected.

### Component responsibilities

Keep the execution/report loop in `src/agent.rs`. Add ephemeral execution identity and terminal outcome attribution there; do not change provider contracts, tool schemas, model message types, or report timing.

Keep the sidebar state owned by `App`, with a small `src/tui/sidebar.rs` module for its screen, inspected execution IDs, records, selection, and per-output viewport state. `src/tui/app.rs` bridges validated events, commands, approvals, cancellation, and session reset to that state. It continues to own the conversation editor and committed history.

`src/tui/ui.rs` projects sidebar state into the existing split layout and captures the actual hit areas. `src/tui/log.rs` supplies reusable text preparation and a rendering window that can address long content. `src/tui/mod.rs` registers the sidebar module and preserves separate foreground/background event channels. `src/tui/commands.rs`, `README.md`, and `README.en.md` describe the actual opening and navigation contract together. No new dependency or configuration field is needed.

The Detailed Implementation Plan below specifies the event shapes and rendering mechanics. Implementation must not reintroduce rejected opening controls or weaken the chosen retention boundary.

## Alternatives Considered

These alternatives explain the tradeoffs behind the implemented design.

### A separate focus-switching step

* **Mechanism and benefit:** Keep the sidebar open while a separate key transfers keyboard navigation between the editor and sidebar. The editor remains directly accessible while inspecting output.
* **Cost:** The user must track which area owns the next key and perform an extra action after opening inspection. This adds another interaction state to approvals, completion, and editing.
* **Reason for rejection:** Rejected by author: the requested interaction is simply open, inspect, close. The approved plan makes navigation available when the sidebar is opened and returns to the editor on close.

### Opening shortcuts or clickable opening controls

* **Mechanism and benefit:** Ctrl+O with section selection, separate F2/F3 section keys, or clickable controls can open inspection without first replacing an editor draft.
* **Cost:** These add opening routes, bindings, and discoverability requirements beyond the existing slash-command workflow.
* **Reason for rejection:** Rejected by author: the sidebar must open only through commands. Keep `/agents` and `/mcp`, preserve normal command submission, and omit a separate opening-over-draft mechanism. Clicking a run inside an already open panel remains ordinary navigation.

### Retain only one completed output

* **Mechanism and benefit:** Option A holds only the currently inspected completed result until Esc, limiting retention to one completed buffer.
* **Cost:** Another result cannot be inspected without first closing that view; the dismissed result is unavailable when inspection is reopened. This prevents returning between several completed inspected outputs.
* **Reason for rejection:** Rejected by author: option B was selected. It retains all outputs actually opened during one sidebar visit, permits returning between them, and releases completed views on Esc. Its accepted cost is memory proportional to the inspected outputs; it does not have a fixed byte bound.

### Archive every completed execution

* **Mechanism and benefit:** Retain all completed outputs after panel close, potentially persisting them for later reopening. This makes results available even if the user never inspected them while they ran.
* **Cost:** It requires a broader retention, eviction, and possibly storage contract. Persisting live subagent transcripts would also conflict with the project's committed-history boundary.
* **Reason for rejection:** Outside the approved scope: retention B is limited to inspected outputs within an open-sidebar visit. Existing final reports remain in their normal delivery path; this feature does not introduce a transcript archive.

### Cycle executions by resubmitting `/agents`

* **Mechanism and benefit:** Keep the existing cycle through running outputs and closed state, possibly adding a real `/agents next` alias to repair the misleading hint. This needs fewer selector changes.
* **Cost:** Selection and closing remain coupled, and choosing a particular execution requires repeated command submissions. Merely repairing the hint does not provide direct selection or return navigation between retained results.
* **Reason for rejection:** Not selected in the approved Technical Plan: `/agents` opens the sole available execution directly, or a visible selector when there are zero or multiple executions; Enter opens a selected row, Left returns to the list, and Esc closes. Preserve `/agents list` for configured definitions and remove unsupported hints.

### Add live MCP status tracking

* **Mechanism and benefit:** Observe transport shutdowns or actively check availability so MCP status changes after startup.
* **Cost:** This changes connection/status behavior beyond presenting existing information. It needs lifecycle events, meaningful failure distinctions, and additional verification.
* **Reason for rejection:** Rejected by author for this change: MCP status should work as it does today. The sidebar reuses the existing startup results, counts, errors, and empty/loading states, without new monitoring or reconnection behavior.

## Non-Functional Requirements

Inspection adds no model requests, changes no system prompt or tool schema, and persists no live transcript, visit, or editor state. Existing committed-history and diagnostic JSONL boundaries remain intact. Permission checks still run through their existing tool paths.

Retained memory is proportional to active output plus output actually inspected during the open visit. Esc releases completed output and its render caches; resetting the session releases all inspection state. There is no automatic eviction or truncation of readable results. Rendering prepares only the selected transcript, the main conversation, or the MCP text being viewed; it does not reflow all retained outputs every frame.

## Detailed Implementation Plan

The file sections below describe the complete implementation scope, but work must be delivered in the buildable phases that follow them. Each phase groups interface changes with every in-repository caller, constructor, fixture, and test that must change with that interface. A phase is complete only when its focused tests and a Cargo compile check pass; no later phase may be needed to repair compile failures introduced by an earlier one. Tests live beside affected modules; there are no new test directories, dependencies, configuration keys, or persisted schema changes. The implementation creates one Rust file and modifies eight existing files. The links below are the complete production/documentation file scope; this draft, its predecessor brief, and the concept review are design artifacts, not runtime inputs.

### 1. [src/agent.rs](../../src/agent.rs) — Modify execution events and lifecycle

**Why:** Display names can repeat and parent results arrive too late to identify individual completions. Retained output needs immutable execution identity without changing model messages or final report ordering.

* Define an ephemeral `ExecutionId` containing a session generation and a monotonically allocated execution number. A cloneable execution scope holds the captured generation and a shared atomic counter. `App` creates the counter once; the current generation is captured by value in each `Run`, including background children, so an old task cannot acquire a new generation by reading shared mutable state after reset. Do not serialize these UI types.
* Add an execution reference with ID, display label, and foreground/background kind. Preserve existing readable labels and the background label counter independently of execution identity. Add the scope to `Run` and update its constructors and in-file test fixtures.
* Replace label-only subagent start/text routing with internal event forms: a start containing execution reference and task; an attributed subagent event containing execution ID and an existing event payload; and a terminal event containing execution ID, outcome, truncation flag, and optional explanation. Nested payloads carry text, tool starts/results, approvals associated with the waiting execution ID, retries, an attributed retry-finished marker carrying its retry sequence, metrics, and diagnostics. Use the local presentation timer below to produce that marker. Main-agent event variants and model message types retain their meanings.
* `sub_sink` wraps attributable child events after applying the existing label/model metadata. It continues excluding child commits, reasoning text, and history/usage internals. Dispatch must consume this envelope as a child event; it must never mistake a child's terminal event for the main turn's `Finished`.
* Allocate identity after a delegate's definition/configuration/workdir validation succeeds and before it begins model execution. An invalid invocation remains the existing tool error without a phantom running sidebar row.
* For foreground delegates, inspect `drive`'s result and emit one terminal event before returning the existing delegate result. Emit it inside each delegate future, so the fast child can end while its siblings remain blocked in `join_all`. Success with a report is completed; a nonempty truncated report is completed with a truncation flag; an execution error or empty report is failed with its existing explanation. Never infer agent failure from an individual tool's `is_error`.
* For background execution, keep the separate channel. Its start, event, and final-report envelopes carry execution identity, including generation. Emit the UI terminal event before the existing final-report envelope. Report contents, parent `ToolResult`, and between-turn delivery remain as today; do not emit the terminal marker into model history.
* Foreground abortion may prevent a future from emitting its terminal event. `App::interrupt` therefore marks its active foreground records interrupted synchronously, then invalidates queued foreground events as today. Session reset discards the old inspection records instead of trying to await aborted tasks.
* Add deterministic in-file lifecycle tests using scripted providers and notifications: repeated names get different IDs; a fast parallel child's terminal event precedes the slow child's release and the parent tool result; error/empty/truncated outcomes are distinguished. Keep existing atomic-commit, context, skill, and report behavior covered by their existing tests.

#### Retry presentation timer contract

The provider's actual backoff sleep remains in `src/adapters/openai.rs`. No adapter, domain event, or provider contract changes are needed. `src/agent.rs` owns a separate presentation deadline: expiry means the announced waiting interval has elapsed, not that the provider has confirmed a new request has started. `Running` after expiry includes waiting for a silent provider.

* Keep an optional `(retry_sequence, deadline)` beside the active provider stream in `drive`, with a monotonically increasing retry sequence for that execution across requests. On receiving `LlmEvent::Retry`, increment the sequence, replace the previous deadline with `tokio::time::Instant::now() + delay`, and emit the attributed retry-start notification with that sequence and announced delay. The clock starts when the agent receives the notification; it does not measure or control the adapter's sleep.
* Receive stream items concurrently with `tokio::time::sleep_until(deadline)` using `tokio::select!`. The timer branch is disabled when no deadline exists. Do not await the delay directly in the Retry handler and do not spawn a detached timer task. Keep the stream future and timer inside the execution's lifetime.
* When both branches are ready, use biased selection with the stream item first. Process a replacement Retry or a terminal item before considering the previous deadline. After any nonterminal stream item, check the current deadline and emit its expiry if due, so a continuously ready stream cannot starve expiry. A zero-delay retry therefore emits its start before its matching finish. A replacement Retry may expire immediately only under its own new deadline and sequence.
* On expiry, take and clear the pending deadline before emitting exactly one retry-finished marker for its sequence. Later text and tool events retain their existing handling. On stream Done, error, or closure, clear the deadline before the existing completion/error handling; do not emit a finish for that cancelled deadline. A subsequent provider request begins without a pending deadline. Dropping or aborting the execution drops the timer with it; foreground interruption and session reset keep their existing synchronous UI invalidation rules.
* Factor the receive/deadline handling into a private helper in `src/agent.rs` and use it in both provider-stream loops (`drive` and compaction), preserving their existing text/statistics reset behavior. Main-agent retry-finished markers are presentation-only and may be ignored by the existing main retry notice; only child envelopes update sidebar execution state. Each loop owns its timer and sequence; compaction has no child execution record.
* Sidebar records remember the latest retry sequence. Accept retry-finished only for a live execution in `Retrying` with that exact sequence; a marker from a replaced retry, an old execution/generation, or a terminal execution is ignored. A new retry replaces the remembered sequence even if the record is already `Retrying`. Clear the pending sequence on accepted expiry or terminal outcome. App does not run a second timer.
* Phase 1 tests use paused Tokio time and a scripted provider held open by notifications: expiry without further provider output, stream consumption during the delay, replacement Retry with the old deadline passing first, zero delay, simultaneous ready terminal/retry items and deadline, stream error/closure, and abortion before expiry. Confirm one finish per accepted deadline and no finish after cancellation. Phase 3 tests inject superseded and terminal execution markers to verify that they cannot clear a newer retry or revive a finished record. Tokio's `test-util` feature is already enabled under dev-dependencies in `Cargo.toml`; use it without changing dependencies or expanding the file scope.

### 2. [src/tui/log.rs](../../src/tui/log.rs) — Modify layout indexing and rendering windows

**Why:** `Paragraph::scroll` and the current paint offset are 16-bit. Merely storing a larger number would still make a long paragraph inaccessible. The same row mapping must drive painting, anchors, and copied text.

* Give cached entries a stable in-memory entry key that survives append-only edits and removal of other entries; never reuse keys after clear within the same `Log` instance. Track source-content revision separately from width/layout invalidation. Retain the current per-entry Markdown parse and width-dependent render caches.
* Add prepared visual-row descriptors with `usize` addressing. Each descriptor identifies its cached entry, logical rendered line, contributing grapheme ranges, style/alignment, and origin offset. Build them from the existing rendered `Text`, not from a second Markdown parser or truncated strings.
* Implement local row segmentation equivalent to the locked Ratatui `Wrap { trim: false }` behavior. Use public `Line::styled_graphemes`, grapheme whitespace classification, and the existing Unicode width support. Carry pending word/whitespace segments, wrap at the existing word boundary, split overlong words by grapheme, preserve empty lines and leading indentation, and apply the existing handling for symbols wider than the viewport. Do not import Ratatui's private `reflow` module or add a new crate. If adapting its wrapping logic, retain the applicable attribution/license notice in this file.
* Store exact contributing source ranges rather than full duplicate transcripts. At paint time, select `rows[offset .. min(offset + height, total)]`, materialize only those styled rows, and render them as already wrapped local lines starting at vertical offset zero. Terminal `Rect` dimensions remain `u16`; document positions and cache keys remain `usize`. This handles a document with many lines and a single source line whose wrapping alone exceeds 65,535 rows.
* Change the reusable painting boundary to accept a logical `usize` offset. Keep clipping and the existing cached terminal buffer, keyed by source/layout revision, visible area, and logical offset. Zero-width or zero-height areas are empty viewports and must not panic or disturb stored reading state.
* Expose row-origin lookup and reverse anchor lookup for viewport restoration. An anchor is entry key plus logical line and grapheme position. Map it to the containing visual row after width changes; if a width-dependent Markdown/table re-render removes that exact location, use the nearest surviving location in the same entry, then the nearest surviving entry. This is a deterministic resize fallback, not an assertion that deleted/reformatted content still exists.
* Add viewport state with logical top row, follow flag, source anchor, previous width/height/revision, and unseen-output marker/count. New content while paused preserves the anchor. Width-only reflow does not create unseen output. If content and width change together, measure growth at the previous width before remapping; same-row text additions still set the new-output marker. End or scrolling to the actual bottom enables follow and clears unseen output. Each inspected execution has its own instance.
* Preserve the existing short-document rendering oracle tests against ordinary Ratatui `Paragraph`; extend them with whitespace, styled text, wide/combining graphemes, Markdown/table rendering, cache invalidation, and resize. For large content, compare known row fragments around 65,535/65,536 and the end, including one overlong logical line. Do not use the same row-layout helper to compute expected results.

### 3. [src/tui/sidebar.rs](../../src/tui/sidebar.rs) — Create the inspection state model

**Why:** Keep inspection state and visit retention independent of the conversation editor, model history, and execution task handles.

* Define screens Closed, AgentList, AgentOutput(ID), and Mcp. Keep ordered execution records keyed by execution ID; each record holds label, task, source kind/origin, start/end time, known state/outcome, last tool name, `Log`, and its viewport. Record states distinguish running, awaiting approval, retrying, completed, failed, and interrupted. Display a remembered tool as **last tool**, not a fabricated current action; a result clears the running-tool indication. Truncation is a flag on the terminal outcome.
* Expose operations for start, attributed event, finish, approval/retry transitions, open/select section, select/open execution, back to list, close, and reset. Unknown identities, wrong-generation events, and activity after a terminal outcome cannot create or mutate records. Only a valid start can create an active record; duplicate starts are ignored. Apply the transition table in the App integration section; stale retry-finished events cannot change terminal states.
* A visit holds the IDs of outputs actually opened. Returning to the list or selecting MCP retains this set. On finish, retain visited records and remove unvisited ones. On close, remove terminal records, clear visited IDs and command-entry state, and keep live records/output available for a later visit. Reset removes all records and returns Closed.
* Order list rows newest-first by immutable start sequence. Track selected identity, not just row number, so insertion does not steal selection. If an unvisited selected row finishes and is removed, select the nearest surviving row at its prior position; keep the list visible. Starting the first execution after an empty list selects its row without automatically opening output. A selected output has already been visited, so its completion cannot remove it.
* `/agents` opens the sole available active or retained execution directly; with zero or multiple executions it opens the visible list. Returning with Left always shows the list, even if only one record remains. Back/selection click targets exist only while open. Keep MCP viewport and inspected output viewports across section changes during the visit; a new visit initializes its MCP position at the top.
* Keep all task cancellation, policy decisions, model messages, and report delivery outside this module. Add state-transition tests for retention B, repeated labels, selection stability, background survival, late-event rejection, close/reopen, and reset. No filesystem/network is needed for these tests.

### 4. [src/tui/app.rs](../../src/tui/app.rs) — Modify event integration and input ownership

**Why:** This is the existing boundary for commands, execution channels, approvals, editor state, cancellation, and session replacement.

* Replace the label-based `transcripts`/`view`/cycling helpers with one owned sidebar state. Create the execution scope/counter and session generation here; capture it in each new `Run`. Keep real task handles and background report accounting separate from retained UI records. The main conversation uses its own viewport; update existing scroll/page/hit-testing helpers to use logical offsets without casts that can wrap.
* Validate the outer foreground `run_id` before handling a child envelope, then validate execution identity/generation and live state before transcript/activity mutation. Keep the existing transient main-log summaries and metric display labels; route the retained output by identity. Remove broad transcript deletion on an unrelated parent `ToolResult` or main `Finished`. Main-turn completion is not an individual child's outcome.
* Background report accounting needs a pending-report membership keyed by execution ID. Keep it until the final-report envelope arrives even if the earlier UI terminal event already marked the execution inactive or removed an unvisited output. Validate generation plus pending membership to deliver the report exactly once. Do not gate final-report delivery on a retained buffer or live UI state. Reject every old-generation background envelope, including Started, after reset.
* Centralize recipient selection before the current newline, completion, history, and paste branches: global controls; visible approval; sidebar close; visible sidebar slash-command entry; sidebar navigation; ordinary editor. Each event is consumed once. With the sidebar closed, retain current editor/completion/path behavior. Normal letters or paste in sidebar navigation cannot submit or alter a message; `/` starts visible command entry. In that state, use existing editing/completion/submission, but only submit slash commands. A pasted or edited non-command remains unsubmitted until the user returns to the ordinary editor. Esc always closes an open sidebar outside approval and leaves unfinished command text/cursor available in the editor.
* `Command::Agents` and `Command::Mcp` select the appropriate sidebar screen without ending a visit or appending the status listing to the main conversation. Preserve `/agents list`, normal command history, other commands, and queued-message handling. Opening/switching is local UI work and cannot invoke the model. On empty agent lists, show the sidebar's explicit empty text instead of a cycling error.
* Initialize MCP content from the unchanged `mcp_status()` formatter as a scrollable text view. Preserve its existing names/descriptions as plain text; add no expandable catalog interaction. Rebuild that presentation when the existing `on_mcp` startup batch arrives, with no new connection/status calls. Returning to MCP preserves/clamps its viewport; `/clear` or successful `/resume` can reset presentation state while retaining the existing application MCP status.
* Store approval-reason editing separately from editor input/cursor/recall. When the first approval suspends inspection, park command-editing state once; queued approvals do not overwrite that saved state. Approval handling must not put a rejected reason into command/message history. When the queue clears, restore the parked command state before existing interruption or queued-message restoration runs, so it cannot overwrite text returned by that path. Reset follows the existing session action: restore or discard parked command state as appropriate, and never append the approval reason to a message automatically.
* Give approvals an immutable presentation ID, optional selected choice, and a presented flag. An approval arriving during inspection starts unselected. Ignore decision/selection input until its visible presentation is acknowledged; subsequent Left/Right/Tab selects a choice and Enter answers only a selected choice. A queued successor gets its own presentation boundary. Preserve the existing session-wide allow behavior and per-tool/access checks. Esc uses the current interruption path, leaving background execution alive; it is not visit close.
* Associate every queued child approval with the execution ID waiting on it; main-agent approvals without a child execution ID do not create an agent record. Use these transitions: `Running → AwaitingApproval` when the request is queued; on explicit Yes or No, `AwaitingApproval → Running` before releasing the answer to the tool loop. No is a denial result and does not itself mean the agent was interrupted. Automatic allow or allow-for-session moves every affected execution to `Running` before releasing its answer. A real foreground interruption marks its waiting execution `Interrupted`. An answer must not wait for a later `ToolStart` to clear approval state because the approved tool runs without another start event. A subsequent tool result updates the last-tool field and leaves the execution Running unless another approval or retry begins.
* On a retry event, set `Retrying` and remember its sequence. The agent-owned presentation timer defined above emits retry-finished at its local deadline; transition `Retrying → Running` only for the matching sequence, even if no text or tool event follows. A terminal/interruption event received first wins; ignore a late or superseded retry-finished event. A new retry can replace a pending retry as well as transition `Running → Retrying`. These transitions affect sidebar presentation only and do not alter retry policy, access checks, tool execution, or report delivery.
* A foreground interrupt marks current active foreground records interrupted and applies retention B before invalidating queued events. Preserve the existing return of queued messages for editing. On `/clear` and successful `/resume`, advance session generation, cancel the departing session's background work, clear pending reports/approvals/inspection, and then install the cleared/resumed history. A failed or merely requested resume must not install a new session generation or restore a stale view; preserve current failure/cancellation behavior.
* Add App integration tests that assert outcomes rather than internal helper calls: command-only opening; no model/history additions; slash section switching without retention loss; pane keys versus editor keys and paste; presented/unselected approval arrival plus queued successors; reason/input separation; Ctrl+C interruption with background survival; clear/successful resume rejecting queued old Starts/text/results/reports. Extend the existing input/frame/session tests for the changed state rather than replacing them.

#### Approval and retry state transitions

| Trigger | Execution state before | State update and ordering |
| --- | --- | --- |
| Child approval is queued | Running | Record its execution ID with the approval and set `AwaitingApproval` before showing the approval. Main-agent approvals without a child execution ID do not create an agent record. |
| User chooses Yes or No | AwaitingApproval | Set `Running` before releasing the corresponding answer to the tool loop. No is a tool denial result; it does not by itself mean the agent was interrupted. |
| Automatic allow or allow-for-session releases an approval | Running or AwaitingApproval | Keep or set every affected execution to `Running` before releasing its answer. An automatic decision may bypass the visible queue entirely. Keep the existing approval policy and scope. |
| Foreground run is interrupted while approval is pending | AwaitingApproval | Mark the affected execution `Interrupted` synchronously as part of the existing interrupt path; later queued approval events cannot restore it. |
| Retry delay begins | Running | Set `Retrying` and remember the retry sequence and announced delay. The agent owns the local presentation deadline. |
| Retry presentation deadline expires | Retrying | The agent emits retry-finished and clears its deadline. Set `Running` only if its sequence matches the record's latest retry, even when no further text/tool event follows. Ignore superseded markers and markers after terminal/interruption. |
| A new retry begins | Running or Retrying | Set `Retrying` with the new sequence/delay; replace the pending presentation deadline. The old retry cannot end this new waiting state. |

Approval and retry state updates are presentation metadata only. They do not alter tool approval checks, retry timing/policy, model history, or report delivery. These transitions need focused tests for explicit yes/no, automatic and session-wide allow across affected IDs, interruption, retry expiry before subsequent text, and late expiry after a terminal event.

#### Buildable implementation phases

1. **Execution identity and event contract.** Implement the `ExecutionId`/scope, attributed start/activity/terminal events, and retry presentation timer contract in `src/agent.rs`; update every `Run` constructor and fixture, plus all existing `src/tui/app.rs` and `src/tui/mod.rs` event consumers needed to keep the current UI compiling. Add lifecycle tests for repeated labels, parallel child completion order, terminal outcomes, and all timer ordering/cancellation cases listed above. Checkpoint: focused `agent`/event-routing tests pass and `cargo check` passes.
2. **Long-log indexing and painting.** Implement logical `usize` row indexing, bounded rendering windows, and anchor mapping in `src/tui/log.rs`; in the same phase update every affected `src/tui/ui.rs` painting call and `src/tui/app.rs` scroll, selection, and copy caller. Add the short-document oracle, boundary, Unicode, cache, and resize tests described above. Checkpoint: focused `tui::log` and affected UI/copy tests pass and `cargo check` passes.
3. **Sidebar model, App behavior, and visible projection.** Add `src/tui/sidebar.rs`; integrate records, visit retention, command routing, approval/retry transitions, editor parking, and session reset in `src/tui/app.rs`; and update `src/tui/ui.rs` to render and route input from that sidebar state. In the same phase, update `src/tui/mod.rs` dispatch and frame-presentation acknowledgement so every changed App/UI/event-loop interface has its consumers updated together. Add the state-transition, App, TestBackend, and presentation-acknowledgement tests listed above. Checkpoint: focused `tui::sidebar`, App, UI, and event-loop tests pass and `cargo check` passes.
4. **Command descriptions and parser/help contract.** Update `src/tui/commands.rs` descriptions/help and its focused parser/help assertions. This phase changes no App, UI, event, or rendering interfaces. Checkpoint: focused command tests pass and `cargo check` passes.
5. **User documentation and full verification.** Update both README files, then run the full suite, clippy, formatting and diff checks, followed by the native-terminal pass below. This phase records actual results and does not defer compile fixes from earlier phases.

Each phase is a reviewable commit-sized unit, though committing is a repository workflow choice. Its checkpoint must pass before starting the next phase; later phases may extend behavior but must not be required to repair an earlier phase's compilation or focused tests.

### 5. [src/tui/ui.rs](../../src/tui/ui.rs) — Modify drawing and hit areas

**Why:** All sidebar screens need the same existing split allocation and accurate routing geometry; rendering must reflect the actual navigation recipient.

* Replace the subagent-only `viewed()` branch with the sidebar screen projection. Reuse the current 45 percent split and 100-column side/below threshold. Reserve the existing editor, live line, approval/completion panel, and status line as today. Measure the selected screen's inner rectangle, header/back target, and visible list-row hit areas each frame.
* Draw a short section heading, selected execution label/state where applicable, and working hints. Clip the content label before hiding essential `Esc close` / `Left list` hints. Show `last tool` only when known, freeze elapsed time at terminal outcome, and display a new-output marker only for the selected output with unseen content.
* Draw the run list from the stable selection and viewport supplied by the sidebar; task previews are clipped presentation, never replacements for the full task retained in the output. Draw agent output and MCP text through the prepared-row rendering window at their own offsets. Do not prepare all unselected retained logs each frame. Implement the key and click behavior from the Input and navigation boundaries table above; this file-level rendering plan does not define a second navigation contract.
* Draw the actual input recipient: slash command, approval reason, or inspection hint. Preserve a visible cursor only for a real text editor. Render an unselected inspection-origin approval with no highlighted answer and an explicit choose-then-Enter hint.
* A drawn approval is not yet a successfully presented frame. Return its presentation ID from drawing for the event loop to acknowledge only after synchronized frame presentation succeeds. Do not mutate approval readiness merely because `draw` ran in memory.
* Update main-log highlighting/copy helpers to use the prepared row mapping and logical offsets. Copy selected rows in bounded local windows so a long selection does not cast total height to `u16`. Preserve existing main-log selection behavior and clear it on layout reflow as today. Adding sidebar drag-to-copy is not required in this change.
* Add TestBackend rendering/hit-area checks for wide/narrow/short layouts, long headings, selected rows, terminal retained output, MCP text, independent scroll positions, and unselected approvals. Check visible cells/hit regions rather than snapshotting unrelated full screens.

### 6. [src/tui/mod.rs](../../src/tui/mod.rs) — Register state and acknowledge presentation

**Why:** The event loop is where a frame becomes visible and where independent foreground/background channels must remain separate.

* Register the sidebar module; keep the existing channel topology and startup MCP connection code. Adapt event dispatch to the new attributed lifecycle shapes without merging background into foreground `run_id` routing.
* After `terminal.draw` and the enclosing synchronized frame update succeed, acknowledge only the approval presentation ID actually returned by that frame. Do not acknowledge on rendering or terminal I/O error, and do not acknowledge an approval replaced/reset before the acknowledgement.
* Preserve frame invalidation for sidebar state and selected-output changes. Animation activity comes from actual execution state, not the presence of a retained completed view; a finished view must not keep the application animating indefinitely. Keep writer shutdown and terminal restoration unchanged.
* Exercise this acknowledgement contract through App/UI integration tests with TestBackend; native terminal checks remain in the verification steps below.

### 7. [src/tui/commands.rs](../../src/tui/commands.rs) — Modify user-facing command descriptions

**Why:** The current descriptions imply cycling and advertise the old pane model.

* Keep command names, parser support, `/agents list` argument completion, and unknown-argument behavior. Describe `/agents` as opening agent inspection and `/mcp` as opening existing MCP information. Do not add a `next` argument or an opening shortcut.
* Update HELP for list/output navigation, command entry within an open panel, viewport-dependent wheel behavior, Esc precedence, and inspection-origin approval choice requirements. Preserve ordinary editor shortcuts and their descriptions outside inspection.
* Add focused parser/help assertions for the supported command contract and absence of the false `/agents next` hint; avoid exhaustive string snapshots.

### 8. [README.md](../../README.md) — Modify Russian usage documentation

**Why:** The subagent paragraph, command table, terminal controls, and MCP section currently describe output in the main conversation and `/agents` cycling.

* Document command-only opening, direct/list selection, Left back, Esc close, Page/wheel behavior, slash commands during inspection, and retention B including loss of completed views after close and no effect on running agents.
* Describe the existing MCP output moving into a scrollable panel with unchanged startup/status behavior; preserve the CLI status/login/logout instructions and avoid new health guarantees.
* Explain the visible temporary approval interaction and deliberate choice when it interrupts inspection. Preserve the existing access, persistence, and background interruption statements.

### 9. [README.en.md](../../README.en.md) — Modify English usage documentation

**Why:** Both maintained README versions must describe the same controls and retention boundary. Apply the same user-visible changes as the Russian README, preserving existing CLI and configuration examples.

### Verification Plan

The implementation includes automated lifecycle, sidebar, viewport, input ownership, session-boundary, MCP projection, and TestBackend rendering checks. The table below defines their observable requirements.

| Area | Required observable result |
| --- | --- |
| Invocation lifecycle | Same display name in later calls uses distinct output; the first of two parallel executions can finish while its sibling and parent group remain active; empty/error/truncated outcomes are truthful. |
| Retention B | Inspect A and B, finish them, switch via the list and MCP without losing either output/position; Esc frees both completed results; live agents survive; reopening cannot restore closed completed views. |
| Session boundaries | After clear or successful resume, replay old-generation background Started, content, approval, terminal, and final-report envelopes; none recreates UI state or enters model history. Old foreground `run_id` is rejected as today. |
| Reports and history | UI completion can precede report delivery, but each background report is delivered once between turns. Inspection and UI events add no model messages; tool calls/results remain atomically committed. |
| Input ownership | Panel navigation cannot edit/submit messages. Slash commands can switch sections during one visit. Paste/newline have one recipient. An approval not yet presented or still unselected cannot accept a pending Enter; command text never becomes a rejection reason. |
| Scroll and layout | Main and sidebar wheel/Page actions affect only the intended viewport; paused output stays anchored as text arrives; End resumes follow. Resize alone adds no unseen output. Check zero/small areas and both responsive layouts. |
| Long output | Verify visible content before, at, and after row 65,536 and at the end of a much larger log; include one logical line wrapping past that boundary, styled/Unicode text, and bounded-window copying. |
| MCP | No configuration, connecting, all disabled, startup error, zero tools, and populated output retain existing text/semantics; opening and switching sections never starts a connection or status refresh. |

Verification completed on 2026-12-08:

* `cargo test` outside the restricted sandbox: 164 passed, 0 failed, 3 ignored. The initial sandbox run passed 159 tests; five OAuth tests required loopback sockets and passed in the full rerun outside the sandbox.
* `RUSTC_WRAPPER= CARGO_CACHE_RUSTC_INFO=0 cargo clippy --all-targets -- -D warnings`: passed.
* `cargo fmt --all -- --check` and `git diff --check`: passed.

The environment prefixes apply to the restricted sandbox described by project instructions. Outside that sandbox keep normal sccache enabled. No project configuration was changed to accommodate the sandbox.

Native-terminal verification was unavailable in this session and remains unverified: open each section by command; inspect two parallel agents, scroll upward during streaming, switch and close after completion, trigger an approval during navigation, and resize across the side/below threshold. Confirm that completed inspection can remain idle without continuous animation. Automated TestBackend checks do not establish native terminal behavior.
