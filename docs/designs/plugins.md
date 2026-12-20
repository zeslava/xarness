# Plugins for Xarness

* **Author:** Slava, with agent assistance
* **Status:** Draft for discussion; implementation not started
* **Date:** 2026-12-13

## Overview

A plugin is a versioned bundle of components that Xarness can discover,
configure, and expose through its existing skill, subagent, and MCP mechanisms.
It carries an identity, resources, and requirements. Xarness owns execution,
access checks, conversation state, and user interaction.

The first acceptance examples are Frontend Design, EGM, and Context7. They cover
a skill, a workflow with bundled resources and independent reviewers, and an
MCP connection. EGM must not become a special branch in the runtime.

Install from Git or a local directory without requiring Claude or Codex.
Reuse their package formats through readers that normalize supported fields
into one internal model. Synchronization is explicit. Keep upstream files,
Xarness adaptation, and user configuration separate.

This document records the discussed direction and proposes concrete contracts.
Command spelling, storage layout, and configuration fields below are proposals,
not existing interfaces or individually approved decisions.

## Confirmed scope decisions

* Use Frontend Design, EGM, and Context7 as the first acceptance examples.
* Installation and enablement are separate actions. Enablement may be global
  or project-scoped; connections start through ordinary session startup.
* Synchronization is explicit; updates do not change a running session.
* Ship tested declarative adaptation profiles with Xarness and allow custom
  local profiles. Format readers and package-specific profiles remain separate.
* Defer hooks. The first version has no hook execution engine or lifecycle-hook
  API. Inspection reports declared hooks as unsupported. A component that needs
  a hook cannot be described as fully supported merely because its files load.

The general policy for enabling partially compatible plugins remains proposed,
not confirmed. Deferring hooks does not decide that separate policy.

## Problem and current code

`src/skills.rs` discovers skill directories and understands invocation flags.
It lacks package ownership and a bundle root; its displayed path can be a
registration symlink. Copying skills alone loses access to sibling resources.

`src/subagents.rs` discovers named definitions separately. `src/agent.rs`
starts each child with its task rather than parent turns, but currently passes
project instructions and the repository map. Children cannot delegate again.
A persona's textual read-only instruction does not restrict its tool access.

`src/config.rs` merges global, project, and local configuration. MCP startup
uses the existing client in `src/adapters/mcp.rs`. `src/main.rs` and TUI startup
currently discover these components independently. There is no package manager.

The personal EGM installation in `~/.config/xarness/egm` demonstrates the
required resource and agent adaptation. It is a manually generated snapshot,
not evidence that the plugin mechanism or native EGM workflows already work.

## Goals

* Install complete bundles and expose skills, agents, and supported MCP servers.
* Keep existing standalone skills, agent definitions, and MCP configuration working.
* Identify every plugin component by its owner, source revision, and local name.
* Preserve source files while allowing explicit Xarness adaptation and user overrides.
* Prepare, inspect, and explicitly apply updates, with rollback.
* Freeze the selected components for a running session and resumed history.
* Enforce supported access and context restrictions; report unsupported semantics.
* Validate the architecture with the three selected examples.

## Non-goals for the first version

* A marketplace, popularity ranking, or dependency version solver.
* Reading installed-plugin registries from Claude or Codex. These can become
  additional source resolvers later, without changing execution.
* Running lifecycle hooks, installation scripts, or native extensions in Xarness.
* Arbitrarily rewriting Markdown or having a model silently repair a plugin.
* Full behavioral emulation of Claude or Codex, nested subagents, or hot reload.
* Automatic updates, automatic workflow activation, or automatic conflict resolution.
* LSP provisioning and vendor UI/app surfaces.

## User experience

Proposed commands, shown with full Git URLs to avoid inventing shorthand rules:

```sh
xarness plugins install https://github.com/google/elephant-goldfish-model.git --format claude --profile egm
xarness plugins install https://github.com/anthropics/claude-plugins-official.git --path plugins/frontend-design --format claude
xarness plugins install https://github.com/anthropics/claude-plugins-official.git --path external_plugins/context7 --format claude
xarness plugins install /path/to/local/bundle --format openai
xarness plugins enable egm --project
xarness plugins disable egm --project
xarness plugins list
xarness plugins inspect egm
xarness plugins sync egm
xarness plugins sync egm --apply <candidate-id>
xarness plugins rollback egm
```

Installation copies a snapshot into the managed store and reports its exports
and compatibility. It does not enable the bundle, launch MCP servers, run
scripts, or write registrations into shared `~/.agents/skills`.
Enabling adds the package to global or project configuration. A subsequent
session loads it. `/plugins` inspects the session's inventory; package mutation
is a CLI operation in the first version.

`sync` prepares a candidate and shows changes to source, adaptation, exports,
requirements, and MCP launch settings. `--apply` names that exact candidate;
it must not fetch a different revision during application. Existing sessions
continue with their original activation. A failed operation leaves the current
activation usable. Rollback chooses a retained previous activation.

Installing a changed source under an existing local ID is rejected unless it
is an explicit source change. A manifest name alone is not source identity.
Local directories are snapshotted too; they are not live development mounts.
Store the tracking branch or tag when one is requested; resolve it only during
explicit synchronization. An exact commit stays fixed until the user selects
a different revision. Never infer an update target from the highest cached version.

## Internal model and boundaries

```mermaid
flowchart LR
    S[Git or local source] --> B[Immutable source snapshot]
    B --> F[Package format reader]
    A[Versioned adaptation profile] --> P[Normalized plugin definition]
    F --> P
    P --> C[Compose with user configuration]
    C --> V[Validate names and requirements]
    V --> R[Session inventory]
    R --> K[Existing skills]
    R --> G[Existing subagents]
    R --> M[Existing MCP client]
```

Keep three different records rather than one mutable plugin object:

| Record | Content |
| --- | --- |
| Source snapshot | Repository URL or local origin, requested ref, resolved commit or content digest, package subdirectory, files and checksums |
| Activation | Snapshot ID, selected format, adaptation snapshot and digest, normalized exports, compatibility diagnostics, previous activation |
| Session inventory | Selected activation IDs, effective component settings and provenance, host capability version, deterministic component order |

A normalized definition has metadata, skills, agents, MCP servers, optional
skill-scoped host guidance, resources, and typed requirements. Components use
stable IDs such as `egm:skill:egm-review` and `egm:agent:egm-design`.
Display labels and model-facing tool names are projections of those IDs.

Package management belongs outside the model loop. Format readers belong in
adapters and do not call the runtime. Normalized types must not import adapters.
Composition and validation are pure operations over definitions and settings.
The TUI receives an inventory; it does not fetch packages or parse vendor files.

## Format readers

Support `claude` and `openai` as explicit choices. Auto-detection succeeds only
when exactly one supported family is present. If both exist, require selection.
Do not union their exports: EGM has multiple manifests describing overlapping
content with different host-specific agent behavior.

The Claude reader handles `.claude-plugin/plugin.json`, conventional skills and
agent locations, explicitly declared component paths, and supported MCP config.
Implement the documented field/default combination rules for supported fields;
do not approximate them by recursively loading every directory.

The OpenAI reader recognizes portable root `plugin.json` and the
`.codex-plugin/plugin.json` compatibility form. Follow documented extension
precedence; do not merge two forms arbitrarily. A file named `plugin.json`
without a recognized structure is not sufficient to classify a package.

Metadata-only unknown fields can produce informational diagnostics. Unknown
execution, permission, context, dependency, or required configuration semantics
make the affected component unavailable until explicitly addressed. A package
with an unsupported required dependency cannot claim full compatibility.
Parse success, component availability, and end-to-end verification are separate
statuses. Hooks must be reported as unsupported rather than silently ignored.

## Adaptation and configuration

A profile is declarative data plus optional bundled Markdown. It can select
components, add agent definitions, supply host guidance, define aliases, map
supported tool capabilities, and request supported context policies. It cannot
execute an installer or define arbitrary Rust callbacks.

Ship tested built-in profiles with Xarness. Select one by ID, for example
`--profile egm`; a path such as `--profile ./my-profile` selects a custom local
profile. Ordinary packages can use the format reader without a package-specific
profile. Frontend Design and Context7 should exercise that generic path; EGM
exercises a built-in adaptation profile.

Each profile records its own version, expected package identity, required files
and capabilities, and tested upstream revisions. Validate the selected source
against those expectations; a matching manifest name alone is insufficient.
Compatibility checks do not establish end-to-end verification for every revision.

Snapshot the selected profile files and version with the activation, whether
built-in or local. Upgrading the Xarness executable does not silently replace an
installed plugin's profile. Explicit sync can propose an updated built-in profile
alongside the upstream update, with both changes visible in the candidate diff.
Custom profiles remain the user's responsibility and are never overwritten by
a built-in profile with the same label.

Keep profile content in a dedicated data/resource directory in the Xarness
distribution. Adding another profile should require profile data and tests,
not a `name == "egm"` branch in the runtime. No profile distribution registry
or native package manifest is needed in version one.

Source paths resolve against the source bundle. Added profile files resolve
against the profile snapshot. Their origins remain distinguishable; a profile
cannot silently replace a bundled standard with an identically named file.
User documents and generated artifacts resolve against the launch directory,
unless the user explicitly selects another artifact directory.

Example configuration shape, with activation IDs abbreviated for discussion:

```json
{
  "plugins": {
    "egm": {
      "enabled": true,
      "activation": "<optional pinned activation ID>",
      "skills": {"egm": {"alias": "egm"}},
      "agents": {"egm-design": {"model": "local/reviewer"}}
    },
    "context7": {"enabled": true}
  }
}
```

Reuse global -> project -> local JSON configuration precedence. An explicit
`enabled: false` disables the plugin in that scope. Per-plugin component settings
are keyed maps so omission does not replace a whole component list. Preserve the
existing behavior of unrelated arrays and standalone component configuration.

The installed registry keeps a default activation for each local plugin ID.
An optional scoped activation pin overrides it. Applying sync advances the
default; it does not change explicit project pins. Activations and IDs are
local managed state; reproducible team lockfiles and provisioning are later work.

## Names and composition

Qualified names always remain available: `/egm:egm`, `/egm:egm-review`,
and agent ID `egm:egm-design`. Short command aliases such as `/egm` are
explicit. Built-in commands cannot be replaced by plugin aliases. Reject alias
conflicts with standalone commands or other aliases; never resolve a plugin
collision by filesystem enumeration order. Existing standalone precedence stays
unchanged. Internal profile references resolve to qualified components.

MCP server ownership must survive projection into provider-safe function names.
Current punctuation replacement and 64-character truncation can make different
qualified names collide. Build a deterministic collision-checked mapping, using
a digest suffix when needed, and retain the original server/tool identity for
dispatch. Do not solve this by exposing ambiguous function names.

Configuration overrides cannot remove a required restriction merely by selecting
a different model. A user who wants broader behavior must make an explicit
profile change that is visible in the activation diff. Never inherit provider
credentials or model defaults from a foreign harness installation.

## Paths, tools, and context

Expose the physical bundle root and skill directory in loaded skill instructions.
Support defined plugin-root placeholders, including `${CLAUDE_PLUGIN_ROOT}`
for compatible content, without pretending that the host is Claude. Expand only
documented placeholders in supported locations, never arbitrary shell variables.
Include small, truthful Xarness capability guidance when the skill loads.
Only names/descriptions appear in the system catalog; do not eagerly load all
plugin instructions or all profiles into every conversation.

Do not change ordinary lexical tool path resolution. During installation,
validate package/profile references and symlinks for containment and refuse
escaping resource references. Installed bundles are read-only to plugin-managed
operations; ordinary external path reads still follow existing approval checks.
Version one adds no blanket approval exemption for plugin directories. A future
bounded bundle-resource API can reduce repeated approvals as a separate change.

Agent tool mappings must express actual capabilities. `Read` can map to
`read_file`; `Glob` is not identical to `list_dir`. An unknown restriction must
not become an unrestricted agent. Profiles may provide an explicit supported
projection with a diagnostic about differences. An empty allowlist means no
tools; a missing allowlist retains existing semantics only when no required
restriction was declared.

Add an enforceable agent read-only setting and context policy in Xarness.
Effective permissions intersect the parent access mode, agent restrictions,
and tool allowlist. Read-only agents must not receive mutating MCP tools merely
because built-in tools were filtered. Explicit reviewer allowlists must exclude
shell, writes, MCP, skill catalogs, and delegation unless required by the task.

Fresh conversation history and host-instruction exclusion are different claims.
The host already starts children without parent turns. A policy that excludes
project instructions must suppress them in the child prompt; repository-map and
skill-catalog injection are separate policy switches. Apply these policies for
both the default directory and an explicit `dir`. A Claude `omitClaudeMd`
requirement cannot be advertised as honored before this is enforced and tested.
Filesystem visibility is still governed by tool checks, not conversational
isolation. Do not claim that a reviewer is in a separate filesystem sandbox.

## MCP activation

Translate supported MCP connection declarations into existing MCP configuration.
User settings supply credentials, OAuth configuration, and approval policy;
credentials do not enter source snapshots or synchronization diffs. Unsupported
required user-config interpolation blocks connection with a precise diagnostic.

Enablement makes the server eligible for normal startup connection. Installation,
inspection, and sync validation do not connect or execute it. A connection error
is shown through existing MCP status and does not remove unrelated plugin skills.
Plugin-owned server IDs must also work in `xarness mcp status/login/logout`.
These commands and the TUI use the same composed inventory and OAuth identity.
Changing a server's endpoint or identity requires re-evaluating stored auth scope;
do not attach an old credential to an unrelated replacement server.

## Storage, synchronization, and local changes

Proposed global layout under `~/.config/xarness/plugins/`:

```text
registry.json
snapshots/<snapshot-id>/source/...
activations/<activation-id>/activation.json
activations/<activation-id>/profile/...
candidates/<candidate-id>/...
```

Record source and profile digests, selected parser/normalization version, and
checksums. Validate all staged content before activation; publish the registry
change atomically under a package-manager lock. Reject a stale candidate if its
base activation or user profile inputs changed after preparation. Failed copies,
validation, and activation must not leave the current pointer half-updated.

If the user adapts a plugin, edit the profile rather than its source snapshot.
An upstream update retains the profile and user overrides but revalidates their
references, restrictions, and assumptions. A removed agent or changed required
capability is a compatibility issue even when there is no textual conflict.

Unexpected source edits are detected by checksum and block ordinary sync.
Preserve the edited tree; offer an explicit local fork or extraction into a
profile. General three-way Markdown merging is deferred. This narrows the earlier
discussion: separate adaptation first, explicit forks when needed, no automatic
merge engine in the first version. Detaching preserves a local plugin and removes
its upstream update relation.

Keep installed activations needed by current sessions or saved-session references.
Do not automatically garbage-collect them in version one. Removing/disabling a
plugin affects future activations; it does not delete files a running session uses.

## Session consistency

Build an inventory once before skill/agent registration and initial MCP discovery.
Its source, profile, aliases, and effective settings remain fixed for the session.
Existing initial MCP discovery remains the permitted tool-schema startup change.
Sync cannot mutate a running session's tools or skill bodies behind its inventory.

Persist a versioned inventory fingerprint and sufficient non-secret effective
plugin settings to reconstruct that inventory, separately from model messages.
`/resume` compares the recorded inventory with what is available. An exact match
can resume normally. Missing versions or changed effective policy require an
explicit choice before further model requests; do not silently substitute the
latest plugin. Legacy sessions without this record remain resumable with an
explicit statement that their plugin environment was not recorded.

No live child transcripts or reasoning are added to persistence. Preserve atomic
tool-call/result commits, foreground run IDs, separate background channels,
between-turn report delivery, and existing clear/resume cancellation boundaries.

## Acceptance examples

| Example | Required observable behavior |
| --- | --- |
| Frontend Design | Install from a package subdirectory, expose the skill catalog entry without loading its body, invoke it through qualified command and explicit alias, disable it per project |
| EGM | Discover nine shared skills and complete resources; route `/egm` within the same activation; dispatch restricted reviewers directly; preserve readiness/section gates; create artifacts in the chosen project location |
| Context7 | Install an MCP-only plugin; connect only after enablement/startup; expose tools through the existing client; support status/auth and show failures without inventing a skill |

The EGM profile supplies host guidance for `agent`, qualified reviewer mappings,
resource paths, direct dispatch without nesting, and optional additional Lite and
bootstrap reviewer definitions. It excludes child orchestrators requiring nested
delegation and assigns orchestration/report writing to the parent. Router-selected
skills are read as instructions within the user's workflow; model invocation flags
must not be discarded to make routing work.

Verify native EGM brainstorm, draft, and review through the installed activation.
Record Xarness version, package commit, profile digest, installation/discovery,
actual tool reads and child completion, parent-only marker isolation, separate
project-instruction/repository-map exclusion probes, and read-only enforcement.
Missing reads, failures, or truncated child reports are incomplete reviews.

## Implementation boundaries and sequence

1. Define normalized types, provenance, diagnostics, and capability requirements.
   Add format-reader fixtures for all three examples, including overlapping manifests.
2. Implement local/Git snapshots, registry, candidate sync, activation, rollback,
   and checksums. No package code executes during installation.
3. Compose plugin skills/agents with existing standalone discovery. Add qualified
   names, explicit aliases, bundle paths, and enforced child context/access settings.
4. Compose plugin MCP servers for both CLI and TUI, with checked tool naming.
5. Add CLI management, `/plugins` inspection, session inventory recording/resume,
   and focused integration tests before claiming the package system usable.
6. Ship the built-in declarative EGM profile and run the three native acceptance
   scenarios. Document unsupported features and checks that were not run.

Expected code touchpoints: new package types in `src/domain/`, format/source
readers in `src/adapters/`, a package management/composition module, and focused
changes to `src/main.rs`, `src/config.rs`, `src/skills.rs`, `src/subagents.rs`,
`src/agent.rs`, `src/tools/`, `src/adapters/mcp.rs`, `src/session.rs`, and TUI
startup/commands/inspection. Select exact new module filenames during implementation.
Both README languages must describe the final user-facing commands.

## Validation plan

Use local fixture repositories and fake MCP servers for automated tests. Cover
subdirectory installs, traversal/symlink escapes, unsupported requirements,
duplicate names, deterministic MCP name mapping, access intersection, parent-marker
and injected-context isolation, failed/interrupted updates, stale candidates,
rollback, source edits, scoped pins, and resume after an update.

Assert observable behavior rather than generated-file snapshots alone. Prove that
install/list/sync never start an MCP child process or hook; prove that normal
startup does connect an enabled fake server. Native external-server checks require
separate authentication/network access and do not replace offline tests.

Run the repository's Rust formatting, tests, and clippy for implementation work.
This document-only change does not require builds. Current verification:

| Check | Result |
| --- | --- |
| Existing Xarness source and instructions inspected | Yes; working tree includes unrelated changes that must be preserved |
| Package mechanism implemented | Not run / not implemented |
| Native Frontend Design, EGM, Context7 acceptance through package mechanism | Not run |
| Author scenario review | Completed in this document; proposed contracts only |
| Independent architecture review | Not run |

## Scenario-based architecture review

Reviewed on 2026-12-13 against this draft and the current configuration loader.
This is an author review of the proposed contracts, not an independent review
or execution of the scenarios. The architecture is viable, but the refinements
below are proposals to resolve gaps before implementation.

### Scenario matrix

| Scenario | Required outcome | Assessment |
| --- | --- | --- |
| Fresh Git or local install | Snapshot source and profile, validate exports, leave disabled; no MCP connection or package execution | Covered; source acquisition must also avoid package-supplied Git hooks/filters, automatic submodule execution, or installer helpers |
| Install the same plugin twice | Same identity and content is idempotent; another source cannot replace an occupied ID implicitly | Specify idempotency; an ID collision is an error with an explicit alternative ID/source-change path |
| Install while offline or with an invalid manifest | No new registered installation; temporary unreferenced files may remain for diagnosis | Covered by staging; distinguish fetch, parse, compatibility, and publication failures |
| Enable in a project with an existing global setting | Change only the selected JSON layer; show resulting effective state and configuration provenance | Needs explicit mutation semantics; do not flatten the merged configuration back into a file |
| Disable globally while a project explicitly enables the plugin | Project override remains effective under existing precedence | Show this outcome; a global setting is not an emergency revocation mechanism |
| Prepare and apply an ordinary update | Inspect exact source/profile/export changes, publish one validated activation, retain the previous one | Covered; application must be possible from the prepared candidate without another fetch |
| Apply after another process updates the same plugin | Reject stale candidate; do not overwrite the intervening activation | Covered; compare the base under the publication lock |
| Apply after configuration changes | Revalidate current effective configuration; do not silently reuse a prior validation result | Gap: candidate binds activation inputs, while settings are separately owned and may change |
| Upstream removes an agent used by a profile or override | Profile reference prevents activation; invalid project override prevents that project's inventory from starting | Gap: structural validity and project composition validity are different checks |
| Custom adaptation diverges from upstream | Preserve custom profile; report incompatible references; never substitute a built-in profile implicitly | Covered; changing profile origin or selection must be explicit |
| Managed source or profile files are edited | Detect tampering before startup/resume or a resource load; preserve edits and refuse to claim the original activation identity | Gap: checking only during sync cannot support the session consistency promise |
| Update fails or process crashes | Registry selects either the complete old activation or complete new activation, never partially staged files | Covered conceptually; durable publication and recovery ordering need implementation tests |
| Roll back after changing overrides or credentials | Select a retained activation, revalidate against current host/settings, keep user configuration and credentials | Gap: rollback must not imply a rollback of the whole environment |
| Roll back while sessions are running or a project is pinned | Existing inventories and explicit pins remain unchanged; only future default selection changes | Covered in principle; target/history semantics need an explicit contract |
| Context7 cannot connect | Show server failure and allow unrelated components to function; no automatic retry against a previous endpoint | Covered; runtime failure is not package rollback |
| Resume a session after sync, disablement, or a host upgrade | Use retained exact content only if current policy allows it and the host can honor it; otherwise stop before a model request and explain choices | Gap: saved settings cannot grant permissions revoked by current policy |
| Plugin declares hooks or another unsupported requirement | Report affected components as unavailable; no execution and no full-support claim | Covered diagnostics; partial enablement still needs a product decision |

### Proposed contract refinements

1. **Separate package publication from scoped composition.** A candidate binds
   the base activation, source digest, profile digest, selected reader version,
   and normalization result. Application rechecks these inputs under the lock.
   Validation in the invoking scope uses the current effective configuration;
   if that configuration changed, show the changed validation result and require
   a newly reviewed candidate rather than silently accepting changed semantics.
   Global publication cannot promise compatibility with every undiscovered
   project. Every new session validates its composed inventory before a model
   request or MCP startup. Report invalid component references and collisions
   with their configuration origin; do not silently drop them or choose an older
   activation. Project pins provide explicit isolation from default updates.

2. **Make configuration edits local to their layer.** Enable/disable commands
   modify only the plugin entry in the chosen global or project JSON document,
   atomically and with a concurrent-change check. Preserve unrelated settings.
   Report when a higher-precedence layer overrides the requested setting. Treat
   enablement and installation as separate operations: a failed enable preserves
   the installed package and the previous configuration state. Do not combine a
   registry update and a config edit into an undocumented cross-file transaction.

3. **Define rollback as activation selection.** Inspect retained activation IDs
   and allow an explicit target. The no-target shorthand selects the predecessor
   of the current default; applying a rollback does not rewrite activation
   ancestry, so repeated rollback can walk backward instead of toggling between
   two versions. Keep a separate registry operation log if needed. Validate the
   target's integrity, supported host capabilities, and current scope composition
   before moving the default pointer. Rollback restores source plus adaptation;
   it does not restore JSON overrides, secrets, OAuth grants, remote services,
   or artifacts generated by workflows. It does not fetch missing history.
   Stale-target publication uses the same locking rules as sync.

4. **Enforce the integrity implied by frozen inventories.** Check both source
   and profile snapshots at startup/resume; verify resource bytes against their
   recorded digests when loading them. Registered skill and agent definitions
   derive from verified content, not mutable paths reinterpreted later. Detect
   edits and deletions rather than assigning modified bytes the old identity.
   This is accidental-change detection, not a sandbox against the account owner.
   Extraction into a custom profile/fork preserves the edited tree; ordinary
   sync/rollback never repairs it by overwriting it silently.

5. **Keep current policy authoritative on resume.** A saved inventory records
   what was used, not authority to bypass current disablement, access checks, or
   removed grants. If the recorded activation and current effective policy agree,
   restore it using retained snapshots rather than the latest default. If they
   disagree, stop and offer explicit migration to a newly validated environment
   or cancellation; never silently re-enable a disabled plugin. Record an accepted
   environment change as diagnostic metadata. Reader/capability version changes
   must be checked, not merely compared by package version. Credential values
   remain external; exact remote tool behavior is not guaranteed by a content
   fingerprint, and an incompatible discovered tool set needs a clear diagnostic.

6. **Keep failure boundaries distinct.** Source/manifest/profile failure blocks
   publication. Invalid scoped composition blocks session inventory startup.
   Unsupported optional components follow an explicitly selected compatibility
   policy. A later MCP connection failure produces runtime status without
   rewriting activation pointers. None of these errors automatically rolls back
   a package or widens an agent's tool permissions.

### Result and remaining decisions

No scenario requires a plugin-specific runtime or a dependency on installed
Claude/Codex state. Immutable source plus versioned adaptation, explicit candidate
publication, and one composed session inventory remain a consistent foundation.
The refinements above close contract gaps; they are not implemented or separately
approved. In particular, choose the partial-compatibility enablement policy and
resume migration interaction before coding their UI. No automatic fallback,
configuration rollback, or general merge engine is introduced by this review.

## Alternatives and remaining decisions

* Skill-only copying fails EGM's sibling-resource and reviewer requirements.
* A live link to another harness's cache conflicts with explicit synchronization
  and independent version retention. Registry import can later create a snapshot.
* A new Xarness-only manifest immediately would burden existing packages before
  the missing capabilities are known. Normalize current formats first.
* An EGM-specific runtime adapter would couple the host to one workflow. Use
  generic capabilities and a declarative package profile.
* Automatically merging modified Markdown can preserve syntax while changing
  workflow meaning. Preserve snapshots and make local forks explicit.

Before implementation, review explicit format selection for multi-format
packages, alias policy, conservative external resource approvals, partial
compatibility policy, and exact resume-environment behavior. Confirmed scope
decisions are recorded above. Other detailed contracts and implementation have
not been approved.

## References

* [Claude plugin manifest reference](https://code.claude.com/docs/en/plugins/manifest-reference)
* [OpenAI package format](https://developers.openai.com/plugins/build/plugins)
* [Frontend Design](https://github.com/anthropics/claude-plugins-official/tree/main/plugins/frontend-design)
* [EGM](https://github.com/google/elephant-goldfish-model)
* [Context7 plugin](https://github.com/anthropics/claude-plugins-official/tree/main/external_plugins/context7)

Package documentation and example manifests were inspected on 2026-12-13.
Pin fixture revisions when implementing readers; these external links can change.
