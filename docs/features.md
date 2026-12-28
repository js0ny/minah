# Features & Conformance Specification

> **Minah Is Not A Harness** — nor is it a mere passthrough translator. It is an application-agnostic protocol adapter and compatibility layer for heterogeneous agent harnesses.

This document defines the cross-harness behavioural contract that consumers of `minah` can rely on, records each provider's support status, and maps every normative guarantee to the offline conformance suite in `tests/conformance.rs`.

---

## 1. Design Principles

1. **Semantic Feature IDs**
   Feature IDs are stable, semantic, dot-separated identifiers (`<domain>.<feature>`, e.g. `turn.steer`, `lifecycle.crash_turn_failure`) independent of requirement levels, table ordering, and provider implementations. Once published, an ID is never reused or casually renamed.

2. **Two Requirement Levels + `Requires`**
   Features use only two levels — **`Core`** and **`Optional`** — paired with an optional **`Requires`** prerequisite:
   - **`Core` (unconditional)**: behaviour every conforming provider MUST satisfy.
   - **`Core` (with `Requires: X`)**: conditional invariant — whenever a provider supports `X`, it MUST satisfy this guarantee. Failure is a conformance bug (`BUG`), not a missing optional feature.
   - **`Optional`**: capability that consumers MAY inspect at runtime to select execution paths.

3. **Never Negotiate Correctness**
   Core guarantees must hold whenever their prerequisites are satisfied. Consumers should never need to negotiate correctness (for example, `Capabilities` must never expose flags such as `supports_retry_on_invalid` or `supports_crash_recovery`).

4. **Capabilities as Sole Runtime Truth**
   `Capabilities` (`src/contract.rs`) is the sole source of truth for runtime feature discovery in provider-agnostic consumers:
   - Provider-agnostic consumers MUST NOT branch on `provider.id()`.
   - **Sole exception**: callers explicitly invoking `session.send_extension("<provider>.*", payload)` opt into provider-specific semantics and own that coupling.
   - Provider-specific extensions live under their own namespace and do not receive global Feature IDs until multiple providers share a uniform cross-harness contract.

5. **Mechanism over Policy**
   `minah` provides mechanisms for controlling agent harnesses. Execution policies — including queuing, scheduling, retries, prioritisation, rate-limit failover, and multi-agent orchestration — belong to consumers.
   - Where an upstream harness natively provides a mechanism (such as Pi's native `follow_up`), `minah` exposes it faithfully without inventing equivalent policies on providers that lack it.

6. **Feature Emulation**
   Providers MAY implement features via native harness support or adapter-level emulation (such as parsing cold history files, flattening inline `Resource` blocks, or loading additional instruction files), subject to four hard rules:
   - **Semantic equivalence**: an emulated feature MUST satisfy the same observable contract and conformance tests as a native implementation. If semantics are not equivalent, split the feature first (e.g. `input.resource.inline` vs `input.resource.link`, or `context.additional_instructions` vs `sandbox.additional_writable_dirs`).
   - **No security weakening**: emulation MUST NOT silently weaken permission, sandbox, or isolation guarantees (never emulate permissions or writable-dir boundaries via prompts).
   - **No execution policy & no agent loop ownership**: emulation MUST NOT introduce scheduling/queuing/retry policy or take over the model/tool-calling loop.
   - **Keep `Capabilities` boolean**: the matrix distinguishes `Y` (Native) and `E` (Emulated); runtime `Capabilities` reports effective availability unless a concrete consumer genuinely needs implementation provenance.

---

## 2. Status Legend

| Code | Meaning | Scope |
|---|---|---|
| `Y` | Native full support / satisfies conformance requirements | Core & Optional |
| `E` | Emulated with equivalent observable contract | Optional (and explicitly permitted Core) |
| `P` | Partial support with documented limitations (see Notes) | Optional |
| `N` | Unsupported upstream and outside `minah`'s emulation boundary | Optional |
| `TODO` | Supported upstream, not yet implemented in `minah` | Optional |
| `D` | Depends on runtime capability negotiation (e.g. concrete ACP agent) | Optional |
| `BUG` | Core guarantee whose prerequisites hold is currently failing | Core |
| `—` | Prerequisite in `Requires` is not satisfied (Not Applicable) | Conditional rows |
| `?` | Not yet verified | Temporary |

---

## 3. Feature Matrix

> **Runtime `Capabilities` policy**:
> - Matrix rows marked *(matrix-only)* or *(deferred)* are intentionally excluded from `Capabilities` until a real consumer needs a runtime `if` branch on them.
> - `supports_interrupt` is retained as a compatibility field only: because `session.open → turn.submit → turn.interrupt` is an unconditional `Core` chain, any conforming provider always reports `true`. New consumers should call `interrupt()` directly without branching on `supports_interrupt`.

### 3.1 Session Lifecycle & Discovery

| ID | Level | Requires | Capability (`contract.rs`) | Pi | Codex | Claude | ACP | Notes |
|---|---|---|---|---|:---:|:---:|:---:|:---|
| `session.probe` | Core | — | — | Y | Y | Y | Y | Checks binary availability, version, and base capabilities |
| `session.open` | Core | — | — | Y | Y | Y | Y | Launches a live session and emits `SessionReady` + `Idle` |
| `session.list` | Optional | — | `supports_session_listing` | E | Y | E | D | Pi/Claude scan local session directories; ACP depends on agent |
| `session.resume` | Optional | — | `supports_resume` | Y | Y | Y | D | Resumes an existing session; ACP suppresses in-band history replay |
| `session.resume_preserves_id` | Core | `session.resume` | — | Y | Y | Y | Y | `SessionReady.session_id` matches the resumed session ID |
| `session.fork` | Optional | `session.open` | `supports_fork` | Y | Y | Y | D | Open a separate session at the source's latest tip |
| `session.fork_at_turn` | Optional | `session.fork` | `supports_fork_at_turn` | N | Y | N | N | Include the specified turn but omit later turns |
| `session.fork_distinct_id` | Core | `session.fork` | — | Y | Y | Y | Y | Report the new ID and leave the source session unchanged |
| `session.fork_exclusive_with_resume` | Core | `session.open` | — | Y | Y | Y | Y | Setting both sources fails with `InvalidArgument` |
| `session.history` | Optional | — | `supports_history_read` | E | Y | E | P | Antigravity reads transcripts without branch or window metadata |
| `session.history_active_branch` | Optional | `session.history` | *(matrix-only)* | E | N | E | N | Follows `parentId`/`parentUuid` to exclude abandoned branches |

### 3.2 Turn Execution & Delivery

| ID | Level | Requires | Capability (`contract.rs`) | Pi | Codex | Claude | ACP | Notes |
|---|---|---|---|---|:---:|:---:|:---:|:---|
| `turn.submit` | Core | `session.open` | — | Y | Y | Y | Y | Returns `TurnReceipt` (`Started`/`Steered`/`Queued`/`Handled`); any `turn_id` named by a receipt must be carried by events (including `TurnFinished(Failed)` on crash); `Queued`/`Handled` carry no ID |
| `turn.interrupt` | Core | `turn.submit` | `supports_interrupt` *(compat)* | Y | Y | Y | Y | Cancels an active turn while keeping the session usable; adapter idle idempotency is covered offline, whilst real upstream idle idempotency is verified only on Codex (unverified on Pi/Claude/ACP) |
| `turn.steer` | Optional | `turn.submit` | `supports_steer` | Y | Y | N | N | Pi returns `Queued` (no ID); Codex returns `Steered { turn_id }` |
| `turn.follow_up` | Optional | `turn.submit` | `supports_follow_up` | Y | N | N | N | Enqueues natively upstream and returns `Queued` |

### 3.3 Inputs & Configuration

| ID | Level | Requires | Capability (`contract.rs`) | Pi | Codex | Claude | ACP | Notes |
|---|---|---|---|---|:---:|:---:|:---:|:---|
| `input.text` | Core | `turn.submit` | — | Y | Y | Y | Y | |
| `input.image` | Optional | `turn.submit` | `supports_images` | Y | Y | Y | D | |
| `input.audio` | Optional | `turn.submit` | `supports_audio` | N | N | N | D | Pi rejects non-image blobs; Claude/Codex degrade to text notes |
| `input.resource.inline` | Optional | `turn.submit` | `supports_resources` | E | E | E | Y | Inline content resources: ACP sends native `resource` blocks; others flatten into prompt text (semantically equivalent) |
| `input.resource.link` | Optional | `turn.submit` | `supports_resources` | N | N | N | Y | Reference-only resources: ACP sends native `resource_link`; other providers only emit a text placeholder (not equivalent) |
| `context.instructions.append` | Optional | `session.open` | `supports_append_instructions` | Y | Y | Y | N | Append to the default prompt |
| `sandbox.additional_dirs` | Optional | `session.open` | `supports_additional_dirs` | N | Y | Y | N | Extra workspace directories under the active policy |
| `config.model` | Optional | `session.open` | *(deferred)* | Y | P | Y | Y | Codex applies patches on the next `turn/start` |
| `config.mode` | Optional | `session.open` | *(deferred)* | N | P | Y | D | Pi has no mode concept; Codex applies on the next `turn/start` |
| `config.thinking_level` | Optional | `session.open` | *(deferred)* | Y | P | Y | N | Matches `SessionConfigPatch.thinking_level`; Codex defers to next `turn/start`; ACP has no generic tier |
| `config.options` | Optional | `session.open` | *(deferred)* | N | N | N | D | Generic `set_config_option` key-value patches |
| `config.commands` | Optional | `session.open` | *(matrix-only)* | Y | Y | Y | D | Slash-command / skill discovery |
| `session.compact` | Optional | `config.commands` | *(matrix-only)* | Y | Y | Y | D | Submit `/compact` as normal text input; Codex does not accept custom instructions |
| `config.mcp` | Optional | `session.open` | `supports_mcp` | N | Y | Y | D | Session-scoped MCP server configuration |
| `config.env` | Core | `session.open` | — | Y | Y | Y | Y | `SessionSpec.env` is applied after `SessionSpec.env_remove` |

### 3.4 Streaming, Items & Telemetry

| ID | Level | Requires | Capability (`contract.rs`) | Pi | Codex | Claude | ACP | Notes |
|---|---|---|---|---|:---:|:---:|:---:|:---|
| `item.message` | Core | `turn.submit` | — | Y | Y | Y | Y | Streaming text output |
| `item.reasoning` | Optional | `turn.submit` | *(matrix-only)* | Y | Y | Y | Y | Started lazily; filters empty/redacted thinking blocks |
| `item.tool_call` | Optional | `turn.submit` | *(matrix-only)* | Y | Y | Y | Y | |
| `item.tool_output_stream` | Optional | `item.tool_call` | *(matrix-only)* | Y | Y | N | Y | Claude emits `tool_result` as a single block |
| `item.diff` | Optional | `item.tool_call` | *(matrix-only)* | N | P | N | Y | Codex emits `ItemDelta::Diff` for newly created files only |
| `item.subagent` | Optional | `turn.submit` | *(matrix-only)* | N | Y | P | N | Claude nests via `parent_item_id` without a `Subagent` item kind |
| `usage.tokens` | Optional | `turn.submit` | *(matrix-only)* | Y | Y | Y | Y | |
| `usage.cost` | Optional | `usage.tokens` | *(matrix-only)* | Y | N | Y | P | Codex does not report cost |
| `usage.context_window` | Optional | `session.open` | *(matrix-only)* | Y | P | Y | P | Pi/Claude include it in `ModelInfo`; Codex/ACP report it at runtime |
| `usage.context_live` | Optional | `session.open` | *(matrix-only)* | N | Y | N | D | Live `context_usage` extension events (including on resume) |

### 3.5 Interactive Approvals & Elicitations

| ID | Level | Requires | Capability (`contract.rs`) | Pi | Codex | Claude | ACP | Notes |
|---|---|---|---|---|:---:|:---:|:---:|:---|
| `interaction.permission` | Optional | `turn.submit` | `supports_interactions` | N | Y | E | D | Claude supports single-shot allow/deny; Codex/ACP support policy options |
| `interaction.elicitation` | Optional | `turn.submit` | `supports_interactions` | Y | E | E | D | Pi extension UI; Claude/Codex form-style elicitation |
| `interaction.retry_on_invalid` | Core | `interaction.permission` \| `interaction.elicitation` | — | Y | Y | Y | Y | Invalid answers leave the pending request intact (`take_reply` on Codex/Claude/ACP). Vacuous on Pi (no client-side validation); known gap: Pi does not deduplicate repeated answers (TODO: adopt `take_reply` on Pi) |
| `interaction.server_cancel` | Optional | `interaction.permission` \| `interaction.elicitation` | *(matrix-only)* | N | Y | Y | N | Server-initiated withdrawal emits `InteractionResolved` and rejects subsequent replies |

### 3.6 Reliability & Lifecycle Invariants

All rows in this section are **`Core`**.

| ID | Level | Requires | Capability | Pi | Codex | Claude | ACP | Notes |
|---|---|---|---|---|:---:|:---:|:---:|:---|
| `lifecycle.close_ends_stream` | Core | `session.open` | — | Y | Y | Y | Y | `close()`/`terminate()` emit `SessionState::Closed` as the final event and disconnect the stream even if the session handle is still held |
| `lifecycle.terminate_fast` | Core | `session.open` | — | Y | Y | Y | Y | Zero-grace force termination even if the child ignores `SIGTERM`; ACP skips `session/close` |
| `lifecycle.process_cleanup` | Core | `session.open` | — | Y | Y | Y | Y | Provider runs in its own process group; closing or dropping terminates spawned tool sub-processes with no orphans |
| `lifecycle.crash_turn_failure` | Core | `turn.submit` | — | Y | Y | Y | Y | Unexpected exit mid-turn emits `TurnFinished(Failed)` (matching the receipt's `turn_id`), an error `Notice`, `SessionState::Error` last, and disconnects the stream |
| `lifecycle.crash_fails_calls_fast` | Core | `session.open` | — | Y | Y | Y | Y | Subsequent calls after a crash fail immediately rather than blocking on a pipe held open by a child process |
| `lifecycle.credential_redaction` | Core | `session.open` | — | Y | Y | Y | Y | `DEBUG` and higher logs never leak MCP credentials or raw wire frames (raw wire frames are `TRACE` only) |
| `lifecycle.close_never_blocks` | Core | `session.open` | — | Y | Y | Y | Y | `close()`, `terminate()`, and `Drop` never block on a full or stalled stdin pipe (ACP announces `session/close` on a dedicated thread with a 250 ms budget) |
| `session.idle_means_settled` | Core | `turn.submit` | — | Y | Y | Y | Y | `TurnFinished` ends one turn; `SessionState::Idle` signals that the whole run has settled and accepts the next `Normal` input. Pi requires `pi >= 0.80.4` for `agent_settled` (older versions never return to `Idle` after the first run); separately, `TurnReceipt` `Queued`/`Handled` disposition reporting requires `pi >= 0.99` |

---

## 4. Conformance Specifications & Test Mapping

Offline conformance tests live in `tests/conformance.rs` and exercise all four providers against the checked-in protocol fixture `tests/fake-agent.sh` without network or model dependencies. Test function names map directly to semantic Feature IDs.

### `context.instructions.append` *(Optional; requires `session.open`)*

- **Contract**: On start, resume and fork, append `SessionSpec.append_instructions` (`open --append-instructions TEXT`) without replacing the default prompt. Missing or whitespace-only text is a no-op. Otherwise preserve whitespace and return `Unsupported("context.instructions.append")` if unavailable.
- **Native mapping**: Claude and Pi use a separate `--append-system-prompt` argument; Codex uses `developerInstructions`. On resume and fork with explicit instructions, Claude needs `--system-prompt-snapshot off` to avoid reusing a recorded prompt. Pi 1.11 treats a value matching an existing readable path (relative to the session cwd or absolute) as a file and uses its contents. There is no literal-only switch. Explicit append arguments also supersede Pi's automatic append-file discovery.
- **Tests**: `context_instructions_append`

### `sandbox.additional_dirs` *(Optional; requires `session.open`)*

- **Contract**: On start, resume and fork, `SessionSpec.additional_dirs` (repeatable `open --add-dir PATH`) adds directories alongside cwd. Reject empty or relative paths with `InvalidArgument` before checking capabilities. An empty list is a no-op; otherwise return `Unsupported("sandbox.additional_dirs")` if unavailable. Forward each path once in first-seen order.
- **Native mapping**: Claude uses repeated `--add-dir`; Codex uses `runtimeWorkspaceRoots` including cwd, leaving the active permissions and config intact. Read-only stays read-only. Never emulate access with prompt text. Access does not imply instruction-file discovery.
- **Tests**: `sandbox_additional_dirs`

### `config.env`
- **MUST** remove inherited variables listed in `SessionSpec.env_remove` before applying `SessionSpec.env`.
- **MUST** preserve other inherited environment variables such as `PATH`.
- **Tests**: `config_env_applied_after_removal`

### `session.resume_preserves_id` *(Requires `session.resume`)*
- **MUST** report the resumed `SessionId` in `SessionReady` when opened with `SessionSpec.resume`.
- **MUST** suppress in-band history replay flooding on ACP during `session/load`.
- **Tests**: `session_resume_preserves_id`

### `session.fork` *(Optional; requires `session.open`)*
- **MUST** use the provider's native fork when `SessionSpec.fork_from` is set. With no `at_turn_id`, the fork starts at the source's latest tip. An unsupported request **MUST** return `Unsupported` without opening a different kind of session.
- **MUST NOT** replay copied conversation items into the live event stream on open. Context usage, when reported, remains available.
- For ACP, use `probe().capabilities` for discovery. Before probing, the provider does not assume fork is supported; each live connection negotiates support independently at `initialize`.
- In `minah stdio`, pass `--fork-from <session-id>` in place of `--resume`, optionally followed by `--fork-at-turn <turn-id>`. JSONL commands after open are unchanged.
- Pi's native CLI fork requires session persistence (`--no-session` cannot be combined with it).
- **Tests**: `session_fork_distinct_id`, `session_fork_acp_capability_negotiation`

### `session.fork_at_turn` *(Optional; requires `session.fork`)*
- **MUST** interpret `at_turn_id` as the last source turn to include (inclusive). When the capability is false, **MUST** return `Unsupported`, never silently fork at the tip.
- Codex passes its native turn ID to `thread/fork` as `lastTurnId`; both live and cold-history events expose that ID.
- Pi's live IDs are generated UUIDs and its cold-history IDs are sequential. Pi RPC's `fork` takes a *user-message entry ID* and branches before that message, not after an arbitrary model/tool turn. It cannot express the inclusive turn cut reliably.
- Claude Code's `--resume-session-at` takes a persisted message UUID. Neither live IDs (generated UUIDs) nor cold-history IDs (sequential) identify the last persisted message of a turn.
- ACP's `fork: {}` does not negotiate a mapping from `TurnId` to a native fork cursor. Antigravity 1.6.3 accepted an unknown draft `cursorId` without rejecting it, so sending an ID there would not guarantee a cut.
- **Tests**: `session_fork_at_turn`

### `session.fork_distinct_id` *(Requires `session.fork`)*
- **MUST** report the new ID in `SessionReady.session_id` and on the session handle. It **MUST** differ from `fork_from.session_id`.
- **MUST NOT** modify the source session when forking.
- **Tests**: `session_fork_distinct_id`, `session_fork_rejects_reused_id`

### `session.fork_exclusive_with_resume` *(Requires `session.open`)*
- **MUST** reject `SessionSpec` with both `resume` and `fork_from` set as `InvalidArgument`, before starting a provider process or checking feature support.
- **Tests**: `session_fork_exclusive_with_resume`

### `turn.submit`
- **MUST** return a `TurnReceipt` whose `turn_id()` (when `Some`) matches the `TurnStarted` and `TurnFinished` events emitted for that input.
- **MUST NOT** invent a `turn_id` for `Queued` or `Handled` receipts.
- **MUST** handle turns that complete immediately without blocking subsequent turns.
- **Tests**: `turn_submit_pi_receipts`, `turn_submit_codex_quick_completion`, `lifecycle_crash_turn_failure`

### `turn.interrupt`
- **MUST** cancel an active turn, emit `TurnFinished { status: Cancelled }`, and leave the session usable for subsequent `Normal` turns.
- **SHOULD** be idempotent when the session is idle (returning `Ok(())` without synthesising spurious turn events).
- **Tests**: `turn_interrupt_active`, `turn_interrupt_idle_idempotent`, `turn_submit_after_interrupt`

### `turn.steer` & `turn.follow_up` *(Optional)*
- **MUST** return `Err(HarnessError::Unsupported(_))` when the provider does not support the delivery mode.
- **MUST** return `TurnReceipt::Steered { turn_id }` (Codex, preserving the active turn ID and forwarding `expectedTurnId`) or `TurnReceipt::Queued` (Pi) when supported.
- **Tests**: `turn_steer_receipts`, `turn_submit_pi_receipts`

### `interaction.retry_on_invalid` *(Requires `interaction.permission` | `interaction.elicitation`)*
- **MUST** retain the pending interaction if an answer fails validation (`Err(HarnessError::InvalidArgument(_))`), allowing a subsequent valid answer.
- **MUST** consume the pending interaction at most once under concurrent valid replies and emit a single `InteractionResolved`.
- **Tests**: `interaction_retry_on_invalid`

### `interaction.server_cancel` *(Optional)*
- **MUST** emit `InteractionResolved { id }` when the upstream server cancels a pending interaction, and reject subsequent replies for that `id`.
- **Tests**: `interaction_server_cancel`

### `lifecycle.process_cleanup`
- **MUST** terminate the provider and any descendant tool processes on both `close()` and `Drop`.
- **Tests**: `lifecycle_process_cleanup`

### `lifecycle.terminate_fast`
- **MUST** terminate promptly (< 2 s) and clean up descendant processes even when the child ignores `SIGTERM`.
- **Tests**: `lifecycle_terminate_fast`

### `lifecycle.close_ends_stream`
- **MUST** emit `SessionStateChanged { state: Closed }` as the final event and disconnect the event channel on both `close()` and `terminate()`, even while the `HarnessSession` handle is still alive.
- **Tests**: `lifecycle_close_ends_stream`

### `lifecycle.close_never_blocks`
- **MUST NOT** block indefinitely on `close()`, `terminate()`, or `Drop` when the provider stops reading and its stdin pipe is full.
- **Tests**: `lifecycle_close_never_blocks`

### `lifecycle.crash_turn_failure`
- **MUST** emit `TurnFinished { status: Failed }` matching the receipt's `turn_id`, an error `Notice`, and `SessionStateChanged { state: Error }` as the final event, then disconnect the stream when the provider crashes mid-turn.
- **Tests**: `lifecycle_crash_turn_failure`

### `lifecycle.crash_fails_calls_fast`
- **MUST** fail subsequent `send_turn` calls promptly after a crash even when a descendant tool process keeps stdin open, and clean up the process group on drop.
- **Tests**: `lifecycle_crash_fails_calls_fast`

### `lifecycle.credential_redaction`
- **MUST NOT** log MCP headers, MCP environment secrets, or raw wire frames at `DEBUG` level or above.
- **Tests**: `lifecycle_credential_redaction`

### `session.idle_means_settled`
- **MUST** transition to `SessionState::Idle` only once the run has settled (on Pi, on `agent_settled` rather than `agent_end`), and accept a new `Normal` turn afterwards.
- **Tests**: `session_idle_means_settled`
