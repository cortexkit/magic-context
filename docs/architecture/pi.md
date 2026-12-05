# Pi and OMP

The Pi plugin (`@cortexkit/pi-magic-context`, `packages/pi-plugin/`) runs Magic Context inside Pi and inside oh-my-pi (OMP), importing the shared core from the OpenCode package through the `@magic-context/core` alias. It must produce the same effective behaviour as OpenCode (cache stability, overflow protection, decay tiers) through Pi's different host surface; this page covers the Pi-specific machinery, and `packages/pi-plugin/PARITY.md` lists every deliberate divergence with its rationale.

Read `PARITY.md` before changing anything here that has an OpenCode counterpart. It is the authority on which differences are intentional.

## Where the code is

- `packages/pi-plugin/src/index.ts`: extension entry, boot, hook wiring.
- `packages/pi-plugin/src/context-handler.ts`: the per-pass context transform.
- `packages/pi-plugin/src/pi-harness-kind.ts`, `packages/plugin/src/shared/pi-executable.ts`: Pi versus OMP detection.
- `packages/pi-plugin/src/pi-lkg.ts`, `pi-raw-fallback.ts`: last-known-good replay and the raw fallback.
- `packages/pi-plugin/src/pi-pressure.ts`, `pi-context-limit.ts`: pressure accounting.
- `packages/pi-plugin/src/system-entry-pi.ts`, `compaction-marker-manager-pi.ts`: Pi system entries and compaction checkpoints.
- `packages/pi-plugin/src/clone-inheritance.ts`, `packages/plugin/src/features/magic-context/storage-clone.ts`: state inheritance on fork.
- `packages/pi-plugin/src/subagent-runner.ts`, `subagent-entry.ts`, `pi-historian-runner.ts`, `dreamer/`: hidden-agent execution.
- `packages/pi-plugin/src/pi-context-refusal.ts`: the refusal guard, and on Oh My Pi the request check.
- `packages/pi-plugin/src/ctx-reduce-nudge-pi.ts`, `served-array-ledger.ts`, `provider-error-recovery-pi.ts`, `pi-boot-deadline.ts`.
- `packages/plugin/src/shared/harness-provider-map.ts`: provider-id translation between OpenCode and Pi model references.

## Detection: Pi or OMP

Pi and OMP share the extension API, so the plugin decides which host it is in at boot (`resolvePiHarnessDetection`) and memoises the answer process-wide. The rungs, in order:

1. `process.title`, which both hosts set to their app name before loading extensions.
2. The host package name, found by walking the real path of the host entry (`@oh-my-pi/pi-coding-agent` for OMP; `@earendil-works/pi-coding-agent` or `@mariozechner/pi-coding-agent` for Pi).
3. Importing the host's utilities module and reading `APP_NAME`.
4. The launcher's executable name (`piHarnessKindFromExecutable`).
5. Otherwise, Pi.

The deciding rung is logged at boot. The result sets the harness id, which selects the per-harness model blocks in config (`historian.omp`, `dreamer.omp`, profile `omp` overlays alongside `opencode` and `pi`), the scratch and log directory (`${tmpdir}/pi/magic-context/` or `${tmpdir}/omp/magic-context/`), the agent config directory, and which `bin` entry subagents launch. Model references are translated between OpenCode's canonical provider prefixes and Pi's at the config read and write edges (`harness-provider-map.ts`), so one config works on every host.

Pi runs only the TypeScript transform; `transform_mode: "rust"` is accepted by the shared config but has no effect here.

## Every pass rebuilds from JSONL

Pi sessions are JSONL files, and Pi rebuilds the `AgentMessage[]` from the branch on every pass. Stable identity therefore comes from JSONL entry ids (`SessionEntry.id`), not from message objects. Tags, compartment boundaries, LKG slots and clone filters all key on those ids.

## Last-known-good replay

Both hosts persist the last successfully served representation of a session in the shared `lkg_slots` table. On Pi (`pi-lkg.ts`), each pass snapshots its inputs and their entry ids at the start. After a pass applies, the served JSON bytes are captured synchronously, while digests and the durable write are deferred to `setImmediate`; if that deferred capture fails, the next applied pass captures synchronously. A cache-busting pass drops the old slot before capturing the new one, and successful defer passes refresh it too, so the recovery prefix never goes stale.

On a transient `SQLITE_BUSY` or `SQLITE_LOCKED` failure, the handler replays the slot and appends the untouched new tail. Replay requires the exact entry-id sequence and content digests up to the slot's anchor, the same model and provider, and the same Pi system entries; any mismatch refuses the replay. Schema-fence, migration and storage-open failures are never replayed: they are loud startup refusals. When no replay is possible, `pi-raw-fallback.ts` serves the untransformed messages only if they are complete and a calibrated token count proves they fit; otherwise it throws `PiStorageBusyError` and the user is asked to resend.

## Pressure

Pi's own usage percentage includes output tokens, so the plugin computes pressure itself from the latest assistant `usage` (`computePiPressure`): prompt tokens are the smaller of input + cache read + cache write and total minus output, divided by the output-reserved safe window with any learned provider limit applied. That one snapshot drives the scheduler, historian trigger, transform logs, status and footer. A trusted absolute wall caps a reading that would exceed the real window. `PARITY.md` §9b covers how persisted pressure is floored with live forward usage.

## System entries and compaction

Newer Pi transcripts contain `role: "system"` entries carrying the prompt, named sections and tool additions or removals. `system-entry-pi.ts` treats them as protocol state that is never reclaimed, keeps the initial system entry with its tools at index 0 (where Pi's transports look for initial tool declarations), and inserts the two synthetic history messages after the leading system run.

Pi owns compaction through `session_before_compact`: Magic Context cancels native compaction, stages its own marker (`pending_pi_compaction_marker_state`) and drains it on the next materializing pass, so `getBranch()` returns the compacted tail. The model-visible trim runs every pass independently of the JSONL marker. When a compaction checkpoint is written, `adoptPiCompactionSystemSnapshot` adopts the host's persisted system state only if it matches the effective prompt and tool set Magic Context folded; on Pi versions that withhold system messages from context handlers, the host's checkpoint is adopted as is.

## Clone inheritance

Pi keeps JSONL entry ids when cloning a branch, so a fork can inherit context state. On `session_start` with reason `fork`, `handlePiCloneSessionStart` reads the source session id from the previous session file and calls `copySessionStateForClone` with a filter built from the new branch. The copy runs in one immediate transaction and refuses if the destination already has compartments, tags, notes or facts. It copies compartments whose boundaries exist in the branch (re-mapping their ordinals), tags for copied entries with their source contents and pending operations, Pi session notes and facts, and the replay-relevant `session_meta` fields (strip watermarks, frozen id sets, pending marker, synthetic todo state). A pending marker that survives the copy is signalled for the new session. Failure is logged and leaves the clone without inherited state. OpenCode's `/fork` does not inherit, because OpenCode re-mints message ids on fork.

## Hidden agents: the subagent runner

Pi has no in-process child sessions, so the historian, the `/ctx-recomp` rebuild and the dreamer run as separate processes (`subagent-runner.ts`, `pi-historian-runner.ts`, `dreamer/`). `--no-session` keeps their transcripts out of the user's session picker. Children load the lean `subagent-entry.ts`, which does not register a context hook, so a subagent cannot recurse into Magic Context. In print mode (`--print --mode json`), the runner sends the child's message on stdin and closes the stream. Budgeted plain-Pi runs that use remote procedure calls (`--mode rpc`) send the message in a JSON prompt on stdin and keep the pipe open for later commands. Neither puts message text in process arguments, which other local processes can read and the operating system limits in size. The system prompt is passed by temporary-file path. The runner resolves the host's own CLI (Pi or OMP), captures provider errors from the child's JSON output, and enforces timeouts by killing the process; there is no in-config step cap on Pi. Dreamer module resolution (`dreamer/pi-session-api.ts`) prefers the running host's own `pi-coding-agent` package.

Setting `MC_PI_HISTORIAN_TRACE=1` opts into logging full host events, which can include conversation text. Leave it unset for normal runs.

In pi-web, several sessions share one process. Startup maintenance runs once per process; dreamer registration is process-shared and tracks which instance owns each project timer, so one session's shutdown cannot stop another's. `session_shutdown` drains only that session's in-flight work.

## Refusal guard

Pi catches exceptions from context handlers and continues with the original messages, which would send an unmanaged prompt. `registerPiGuardedContext` wraps both the main context handler and the fail-closed handler: when either throws, it logs the error, appends a display-only `magic-context-turn-refused` entry asking the user to resend, and calls `ctx.abort()`. The entry is never shown to the model.

## The request check on Oh My Pi

The context hook hands the host a transformed message list, but the host builds the provider request afterwards, from that list and from state of its own. On Oh My Pi the plugin therefore looks at each request once more, just before it is sent (`before_provider_request` in `pi-context-refusal.ts`; the comparison is in `pi-dispatch-structure.ts`). It compares the request with what the transform prepared and refuses the turn on a difference, with the same `magic-context-turn-refused` entry as the refusal guard. The log line `dispatch structure refused:` names the first row that differed, with lengths and fingerprints and no message text. The check exists so that a request can never silently carry content the transform removed, or a changed version of content it kept. Plain Pi does not run this comparison.

Rows are compared in order. For each row the check compares:

- its role;
- for an assistant reply on the Responses APIs, the text of each message and its phase; a reply that the host may send in more than one correct form (replayed as stored, or rebuilt from its visible text after a model switch) is accepted in each of those forms, exactly;
- the placeholder of an assistant reply the transform dropped;
- images, where the plugin decides which images a request carries;
- the number and the ids of tool calls, and the number and the ids of tool results.

Oh My Pi moves reasoning that a model writes inside its reply into a thinking block of its own: `<think>…</think>`, `<thinking>…</thinking>`, `<scratchpad>…</scratchpad>`, a ```` ```thinking ```` fence, and three channel forms used by Gemma and Harmony models (the list is `LIFTED_REASONING_TAGS` in `lifted-reasoning-pi.ts`). The stored reply it replays to the same model keeps the original text. The check accepts that stored text only when it is exactly the reply's blocks written back out. That includes a reply with no visible text at all, such as reasoning followed directly by a tool call: its stored text must then be nothing but the reasoning of its own thinking blocks. When reasoning clearing empties those blocks, the plugin takes the reasoning out of its prepared copy of the stored reply too, and removes the stored message entirely when nothing is left, so the host sends what it sends for a reply that only called a tool. A reply that holds nothing visible, only white space, is expected to be sent as nothing to the same model, because Oh My Pi never replays it. White space before a tool call is expected as the host sends it on a cold request: the first request to a model after the session used another model or was reloaded, when the host rebuilds each message from its visible blocks instead of replaying the stored reply.

A model behind an OpenAI Responses gateway can also open such a tag in one stored message item of its reply and not close it there. Oh My Pi keeps the span open into the next message item, whose text up to the closing tag (or all of it) becomes a new thinking block, and when the provider streams a reasoning summary while the span is open, the host appends that summary to the open block, which then carries the provider's `summary` mark and, until the session is saved, its signature. The stored items keep the model's text, and every warm same-model request sends them all. The check reads such a reply only when neither of the readings above does (`matchLiftedSpanAcrossItems`): it reads the stored items in order against the reply's blocks in order and accepts only when every stored message item is read from its first character to its last, with a carried-in part equal to exactly one thinking block, and a summary at the end of a block equal, character for character, to the stored reasoning item's own summary as the host streams it (each part followed by two line feeds, or the parts joined). One message item whose span stays open into a reasoning item is read the same way. When reasoning clearing empties the blocks, the plugin takes every piece of the span out of its prepared copy, removing the items it leaves empty and keeping visible text. When a drop or old-text compression rewrites the visible text of one item of such a span, every other piece of the span leaves the prepared copy in the same pass, as the reasoning in a single rewritten item always has. The stored reasoning item stays in every case.

In these cases the turn is still refused before the request is sent, with the "could not safely prepare this turn" message:

- a reply the host turns into no block at all (only tags, an empty `<think></think>`, an opening tag with nothing after it);
- a `</think>` the host deleted outside any visible text (Oh My Pi 18.2.6 and later);
- a ```` ```thinking ```` block whose closing fence the host reads differently;
- a lone half of a UTF-16 surrogate pair in a stored reply;
- a reply with no visible text whose provider reasoning block holds text but lost its signature after a restart. On Oh My Pi 17.1.7 and 18.2.6 that block has no `summary` mark, which later versions use to tell the provider's own reasoning from a block the host made from inline text, so without its signature it looks like inline reasoning that the stored text does not hold;
- a stored reply with two message items that both hold only reasoning, unless the first leaves its span open into the second;
- a span left open across stored items on Oh My Pi before two thinking blocks appeared (16.2.7 puts the whole span and summary into one block; the first version with two blocks lies between 16.2.7 and 17.1.7);
- a span left open across two message items with anything but reasoning items between them, two reasoning items directly after the item that leaves the span open, a carried-in part that is empty, a message item that is only white space in such a reply, and a summary joined by a gateway in another way than the two the host produces (for example the Codex path that puts two line feeds only between parts);
- a span left open across stored items after a closed span in the same item (`<think>…</think><thinking>…`), when the host merges both spans and the provider's summary into one block that carries the provider's `summary` mark or signature: stopped on Oh My Pi 19.4.4 while the session runs and after it is saved, and on 18.2.6 while it runs; on 18.2.6 after a restart the block carries neither, is read, and the request is sent;
- a reply with no visible text whose stored reply also holds an empty message item;
- two replies with no visible text whose gateway reused the same item id and text, once their reasoning is cleared;
- on Oh My Pi 17.1.7, a same-model request that replays white space before a tool call and also replays another reply whose stored text stands for several visible blocks.

It does not compare the arguments of a tool call or the content of a tool result, and it compares the text of a user message only for rows the plugin wrote itself. So a tool result that carries other content than the prepared row, including the original output in place of a `[dropped §N§]` placeholder, passes the check. A stock host builds every tool result from the row the transform returned, so this takes another extension or a host fault. Skill prompts and file mentions that Oh My Pi sends as `developer` messages at the start of a Codex Responses request are matched by role and position, not by text; the transform never edits or removes those messages.

On a full request, a user, developer or custom-message row that Oh My Pi builds from the returned messages is matched by its role and its place, not by its text. For most such rows, text the transform removed cannot come back, because the host builds the row from what the transform returned; a later extension that rewrites the row's text is not noticed. One known exception: from Oh My Pi 19.4.2 the host keeps a second, rich-text copy of a user message and builds the row from that copy when it exists. The transform edits only the plain copy, so on those versions the tag label of such a message (the `§N§` number the plugin puts in front of each message so that the agent can name it) does not reach the model, and a message the agent dropped is still sent with its original text. Text is compared exactly where the host sends something other than the returned messages: assistant replies replayed from the provider's stored items, rows the plugin wrote itself, and every item of a chained continuation. When a Responses provider continues a stored response (`previous_response_id`, used for instance by the Codex provider over WebSockets), the host sends only the items added since that response, and the earlier part lives on the provider's side. The plugin then predicts each added item byte for byte, the way the running Oh My Pi version converts it (for example the notice it puts in front of a message typed while the agent works, or a custom message marked to stay out of the model's context, which Oh My Pi 19.0.0 and later do not send), and refuses the turn when an item differs or is of a kind it cannot predict.

The check also does not compare reasoning items, and on the plain Responses API the plugin does not remove them. Oh My Pi keeps the provider's output items for each assistant reply and replays them as stored while the model stays the same. Clearing old reasoning empties the reply's thinking blocks, but the stored reasoning item stays, so the host still sends it on same-model requests. It is left out only when the host rebuilds the reply from its blocks: after a model switch, or on a cold start for providers whose history is bound to a connection. This is deliberate. OpenAI asks clients to pass reasoning items back together with the tool calls they belong to, and the plugin does not break up that pairing on a provider it cannot test. On the Codex Responses API the plugin can remove older encrypted reasoning items from the copy it prepares, when the model's compatibility settings allow it (`native-replay-pi.ts`).

## The model's own tag prefix

The Magic Context prompt asks the model to open each text reply with the next tag, such as `§12§ `. The user should never see it. On Pi, two hooks remove the tag prefix; the last paragraphs of this section describe how OMP differs:

- **Saved message (Pi).** `message_end` runs `stripTagPrefixFromAssistantMessage` (`strip-tag-prefix.ts`). Pi emits `message_end` to extensions before it appends the message, so the saved reply is clean.
- **Live stream.** `message_update` runs the rewrite in `stream-tag-prefix-strip.ts`. Pi JSON and RPC mode write each `text_delta` as it arrives. The rewrite holds the start of a text block only while it can still be the tag (whitespace, `§`, digits), then drops the prefix or releases the held text unchanged. The tag often arrives split across deltas. A later `§N§` in the reply is left alone. The same event's `text_end.content`, `message` and `partial` snapshots get copies showing the same text. The provider's own message is not edited, so the saved reply comes only from the `message_end` strip, as before.

Pi's extension API offers no way to rewrite a `message_update` event. The live-stream rewrite edits the event object in place, and that reaches the JSON/RPC writer only because Pi's `AgentSession` awaits extension handlers before notifying public listeners and hands both the same objects. `stream-tag-prefix-strip-host-order.test.ts` runs a real session on Pi 0.87.1 and 1.3.0, so a Pi update that changes this order fails that test.

OMP cannot use the live-stream rewrite (the `message_update` edit described above), and the plugin does not register it there. OMP 18.12.x `AgentSession.#emitSessionEvent` notifies its listeners (RPC, TUI) of `message_update` first and queues extension handlers on a microtask afterwards, and its own type docs say text already streamed is not retracted. So on OMP, clients that build replies from deltas still see the prefix; Magic Context cannot change streamed deltas there.

The saved reply on OMP is cleaned through a different hook. OMP 18.12.x hands `message_end` handlers a detached copy of the message (`cloneMessageNotification` in `lifecycle-mirror.ts`), so the in-place `message_end` strip changes nothing there. On OMP only, the plugin registers `registerOmpAssistantMessageStrip` (`strip-tag-prefix.ts`) on OMP's `assistant_message` hook. That hook runs on the finished message before it reaches agent context, `message_end` listeners and persistence. It accepts replacement `content` whose text parts may differ only in `text`. The handler applies the same rule as the `message_end` strip (`stripPersistedAssistantText`), so OMP's session file, its `message_end` frame and its UI show the cleaned reply. Stock Pi 0.87.1 and 1.3.0 have no `assistant_message` event and keep the `message_end` strip unchanged. `strip-tag-prefix-omp-host-order.test.ts` runs a real OMP 18.12.3 session and fails if the saved reply keeps the prefix. It also fails if OMP stops detaching the `message_end` message.

## Other Pi-specific pieces

- **Channel 2 nudges** are sent with `pi.sendMessage(..., { deliverAs: "steer", triggerTurn: true })` and `display: false`. During a busy run, `steer` waits for every scheduled tool to finish and injects the nudge before the next model call; when idle, `triggerTurn` starts a turn.
- **Served-array ledger** (`served-array-ledger.ts`) records per-pass digests of what was served, for cache-bust attribution.
- **Provider error recovery** (`provider-error-recovery-pi.ts`) reads provider errors from `message_end`, including thinking-signature binding errors, and arms a one-turn reasoning strip with an LKG slot drop.
- **Boot** is bounded by a 15 s deadline (`PI_BOOT_DEADLINE_MS`, `pi-boot-deadline.ts`); a storage open that settles late is adopted rather than restarted.
- **Transient UI** uses `ctx.ui.notify` toasts and RPC dialogs instead of ignored chat rows.
