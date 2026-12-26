# @cortexkit/opencode-magic-context-e2e

End-to-end test harness for the Magic Context plugins (OpenCode and Pi). Spawns
a real `opencode serve` subprocess (or a Pi child process) pointed at a local
mock provider and drives sessions through the appropriate harness.

> Note: the package name retains its original `-e2e` suffix from when this only
> covered OpenCode; Pi e2e coverage was added alongside under `tests/pi-*.test.ts`.

## Running

The preflight gate type-checks this package with `tsconfig.ci.json`. It extends
`tsconfig.json` without overrides, so editors and CI check the same files with
the same compiler options, including the shared gate scripts.

```bash
# From repo root
bun run test:e2e

# Or directly in this package
cd packages/e2e-tests && bun test
```

## Native runner coverage

The OpenCode plugin no longer sends the complete message array to Rust for
compaction. The replay that compared the Rust and TypeScript provider requests
for that plugin path is retired. The runner-hosted module has its own scenarios
and daemon wire tests under `crates/mc-module/tests/`; see
[Native Rust tests in CI](../../.github/RUST_E2E_CI.md).

### Fixture contract

`fixtures/parity-hunt-14-session-shape.json` is schema 2. Its top level contains
capture provenance plus `provider_arms`. Each arm declares a stable `id`, the
OpenCode `provider_id` / `model_id`, its AI SDK `provider_api`, its wire family,
and its own ordered passes. A pass contains a synthetic user byte length and one
response or a `sequence` of responses. Sequences let one user turn consume multiple
scripted provider responses when the scenario requires them. An arm may also declare
`setup` to create a real OpenCode tool arc before its measured passes. The Responses
arm uses the companion Anthropic mock for that setup, then replaces the synthetic
empty tool result with the expected non-Anthropic `[dropped]` sentinel in the isolated
session database. The measured requests still go through the selected Responses API;
setup exists only to reproduce the sanitized pre-pass session shape deterministically.

Anthropic responses use `blocks` with text/thinking byte lengths, dropped-marker
class, and signature length. OpenAI Responses responses use `items`: assistant
messages, reasoning items (summary and encrypted-content lengths), and function
calls with synthetic arguments. Fixtures must retain only structure, byte lengths,
and categorical markers from a capture; never copy captured prose, paths, session
ids, tool arguments, or signatures. Synthetic arguments may be added solely to
drive deterministic harness behavior.

The former replay compared the following parts of each provider request:

- empty string/array content shapes;
- isolated or embedded `[dropped]` placeholders;
- signed/unsigned reasoning item positions; and
- paired, missing, or orphaned tool calls/results.

Raw byte counts, first differing byte, and role/item structure are diagnostic. They
do not make a run fail by themselves because provider adapters can add harmless
metadata. A value-space mismatch increments `divergence_count`. An adjudication
removes it from `unadjudicated_divergence_count` only when the pass, axis, complete
`ts_only` set, and complete `rust_only` set match exactly. Use adjudications only
for reviewed provider-safety differences; never use one to bless an unexplained
shape or a changing subset. The CLI exit code is based on the unadjudicated count.

## Architecture

- **`src/mock-provider/server.ts`** — local Anthropic Messages and OpenAI Responses
  mock HTTP server. Accepts POST `/messages` and `/responses`, supports SSE streaming
  (default for OpenCode) and single-shot JSON, lets tests script responses with
  precise control over token usage, and captures every request body for assertions.

- **`src/opencode-runner/spawn.ts`** — Subprocess runner that launches `opencode serve`
  with an isolated config/data/cache directory, a configurable local provider pointed
  at the mock, and the magic-context plugin loaded from local source via
  `file://` spec. No npm install required; the plugin is loaded directly from
  `packages/plugin/src/index.ts`.

- **`src/pi-runner/`** + **`src/pi-harness.ts`** — Pi-flavored counterpart to the
  OpenCode runner. Spawns a real Pi child process pointed at the same mock
  Anthropic server and loads the Pi plugin from local source.

### Pi RPC harness

Pi e2e tests run through `pi --mode rpc`, not `pi --print --mode json`. Each
`PiTestHarness` owns one persistent Pi subprocess for its lifetime and talks to
it over strict JSONL on stdio: commands are newline-delimited JSON objects on
stdin, while stdout interleaves `type: "response"` command replies with async
agent events such as `agent_start`, `message_end`, and `agent_end`.

`harness.sendPrompt()` sends a `prompt` RPC command, collects the event slice
from `agent_start` through `agent_end`, and returns the historical
`PiRunResult` shape. Because the Pi process remains alive after each turn,
`exitCode` and `signalCode` are `null` until `harness.dispose()` shuts the
worker down. Multi-turn tests do not need `--continue`; the existing
`continueSession` option is accepted as a compatibility no-op.

The harness also exposes thin RPC helpers for tests that need persistent-process
state directly: `getState()`, `getMessages()`, `getSessionStats()`,
`compactNow()`, and `newSession()`.

RPC mode is available in the installed Pi peer range. The current peer is
`@earendil-works/pi-coding-agent@^0.71.0`; the lockfile resolves `0.71.1`, whose
packaged docs specify the JSONL RPC protocol, and the changelog shows the
current JSON protocol was introduced in `0.16.0`.

- **`tests/*.test.ts`** — Test suites. OpenCode-flavored suites use `harness.ts` /
  `opencode-runner`; Pi-flavored suites (`tests/pi-*.test.ts`) use `pi-harness.ts` /
  `pi-runner`. Each test creates a session, sends prompts, and asserts against
  SQLite state, log output, and captured mock requests.

**Pressure technique (load-bearing apparatus rule):** scenarios reach high fill
by SHRINKING the context limit against REAL message bytes, never by inflating
reported usage. The two techniques are not interchangeable: inflated usage moves
only fill-keyed conditions (execute thresholds, force bands) while every
real-byte-keyed condition (reclaimable-tail pressure, tail-size trigger floors,
chunk substance) stays silently unreachable — a harness built that way passes
every fill-keyed test honestly while structurally unable to exercise the other
axis, with nothing announcing the gap. (Observed live 2026-08-14 in a peer
gateway's drive container: 44 passes, fill 80→86%, `eligible_chunk_tokens`
pinned at exactly 0.0 the whole time.) If a scenario needs a shortcut, shrink
the window; if you must inflate, document which asserted conditions become
unreachable.

## Requirements

- `opencode` CLI available on PATH for OpenCode suites (`which opencode`).
- Pi CLI installed for Pi suites (see `packages/pi-plugin/README.md`).
- Bun.
- No `OPENCODE_SERVER_PASSWORD` required — the spawner explicitly strips it so the
  test server runs unsecured on a random localhost port.

## Writing a test

```ts
import { MockProvider } from "../src/mock-provider/server";
import { spawnOpencode } from "../src/opencode-runner/spawn";

const mock = new MockProvider();
const { baseURL } = await mock.start();
const opencode = await spawnOpencode({ mockProviderURL: baseURL });

// Script exactly what the main agent should return on each turn.
mock.script([
    { text: "response 1", usage: { input_tokens: 10_000, output_tokens: 50 } },
    { text: "response 2", usage: { input_tokens: 50_000, output_tokens: 50, cache_read_input_tokens: 10_000 } },
]);

// Drive the session via the SDK.
const { createOpencodeClient } = await import("@opencode-ai/sdk");
const client = createOpencodeClient({ baseUrl: opencode.url });
const { data: session } = await client.session.create({ query: { directory: opencode.env.workdir } });
await client.session.prompt({
    path: { id: session!.id },
    body: {
        model: { providerID: "mock-anthropic", modelID: "mock-sonnet" },
        parts: [{ type: "text", text: "turn 1" }],
    },
});

// Assert against captured requests and plugin state.
expect(mock.requests().length).toBe(1);

await opencode.kill();
await mock.stop();
```
