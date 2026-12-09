import type { TurnOneLane } from "../../features/magic-context/memory/turn-one-publication";
import type { TokenTotals } from "../../features/magic-context/subagent-token-capture";
import type { PluginContext } from "../../plugin/types";
import type { HarnessId } from "../../shared/harness";
import type { ModelInput } from "../../shared/model-resolution";
import type { PromptArgs } from "../../shared/model-suggestion-retry";
import type { Database } from "../../shared/sqlite";
import type { ParsedEvent, ParsedFact } from "./compartment-parser";
import type {
    BoundarySnapshotValidationResult,
    ProtectedTailBoundarySnapshot,
} from "./protected-tail-boundary";
import type { NotificationParams } from "./send-session-notification";

/**
 * Live progress for a running recomp, surfaced in the TUI sidebar + /ctx-status
 * so users can watch a long rebuild instead of staring at a single "started"
 * toast. Lives in `LiveSessionState.recompProgressBySession`
 * (process-local, in-memory — if the process restarts mid-recomp the recomp
 * itself is interrupted, so losing the progress entry is correct).
 *
 *  - phase "recomp"    → rebuilding compartments; `processedMessages/totalMessages` drives the bar.
 *  - phase "migration" → recomp done, re-organizing project memories (indeterminate).
 *  - phase "done"      → finished successfully; `message` holds the summary. Auto-cleared after a grace period.
 *  - phase "failed"    → stopped without publishing; `message` holds the reason. Retained until next run.
 */
export interface RecompProgress {
    sessionId: string;
    /** Which user-facing flow this progress belongs to, so the sidebar/status
     *  wording follows the flow that started the run instead of hardcoding one
     *  verb for all of them (dogfood 2026-06-04: a plain recomp showed
     *  "Recomp / ✗ Upgrade failed", a self-contradiction). Optional + defaults
     *  to "recomp" so runner-emitted per-pass entries (which don't know the
     *  flow) inherit the kind set by setRecompStarting. "upgrade" is no longer
     *  produced — the session-upgrade flow is gone — and the renderers keep its
     *  arm only so an in-flight entry from an older process still labels. */
    kind?: "recomp" | "upgrade" | "embed" | "wrapup";
    /** "skipped" is a TRANSIENT non-failure outcome: the incremental historian
     *  briefly held the compartment-state lease (or another process is mutating
     *  it), so the run no-op'd. It renders neutrally with retry guidance and
     *  auto-clears, unlike red "failed" which persists. */
    phase: "recomp" | "migration" | "done" | "failed" | "skipped";
    /** Raw messages processed so far (the recomp loop's `offset`). */
    processedMessages: number;
    /** Total raw messages to reprocess (protected-tail start − 1). */
    totalMessages: number;
    /** Successful historian passes completed. */
    passCount: number;
    /** Compartments rebuilt so far this run. */
    compartmentsCreated: number;
    startedAt: number;
    updatedAt: number;
    /** Terminal summary/reason (done | failed). */
    message?: string;
    /** Transient status line for the active phase — e.g. "Starting…", "Running
     *  historian…", "Primary returned nothing — trying fallback sonnet-4.6…",
     *  "Repair retry…". Surfaced under the progress bar so a long/retrying pass
     *  shows live activity instead of a frozen bar. */
    note?: string;
}

export class HiddenCompletionRefusal extends Error {
    constructor(
        readonly code:
            | "hidden_model_unsupported"
            | "hidden_tools_unsupported"
            | "hidden_prompt_unrecognized"
            | "hidden_setup_timeout"
            | "hidden_instance_disposed"
            | "unsupported_transport",
        message: string,
        readonly terminal = false,
    ) {
        super(`${code}: ${message}`);
        this.name = "HiddenCompletionRefusal";
    }
}

export interface HiddenRunIdentity {
    parentSessionId?: string;
    parentInvocationId?: number | null;
    agent: string;
    kind: "historian" | "historian-editor" | "dreamer-task" | "rescore";
    system: string;
    model?: ModelInput;
    configuredModels?: readonly ModelInput[];
    timeoutMs: number;
    /**
     * Output cap the user configured for this run (`historian.maxTokens`), or
     * absent when they configured none. The OpenCode 2 carrier turns a present
     * value into a wire parameter, so the OpenCode 2 lane must pass the
     * configured value through unchanged instead of substituting a fallback:
     * some backends reject the parameter outright, and the chunk-sizing
     * arithmetic that reserves output room supplies its own default separately.
     */
    maxOutputTokens?: number;
    title: string;
    directory: string;
    metadata?: Record<string, unknown>;
}

export interface HiddenRunHandle {
    id: string;
    childSessionId?: string;
    attemptedModel?: string;
    modelConfigKey?: string;
}

export interface HiddenCompletion {
    text: string | null;
    /** Transport-observed tool activity, including calls refused by a guard. */
    toolActivity?: boolean;
    reasoning?: string | null;
    usage: TokenTotals & { reasoning?: number };
    lengthCapped: boolean;
    failed?: boolean;
    tokenLog?: import("../../shared/run-token-log").RunTokenLog;
    /** Original host messages are retained only by transports that expose them. */
    messages?: unknown[];
    providerId?: string;
    modelId?: string;
    attemptedModel?: string;
    modelConfigKey?: string;
    hostError?: unknown;
    /** Tool names in the context-hook draft, in sent order; absent when not observed. */
    observedToolSurface?: readonly string[];
}

export interface HiddenCompletionExecutor {
    readonly capabilities: { tools: boolean; harness: HarnessId };
    open(run: HiddenRunIdentity): Promise<HiddenRunHandle>;
    attempt(handle: HiddenRunHandle, request: PromptArgs): Promise<void>;
    /** Kept separate from prompt settlement so read failures never resend a historian prompt. */
    collect(handle: HiddenRunHandle, limit: number): Promise<HiddenCompletion>;
    /** Reads a finished durable child after restart, without placing a prompt. */
    recover?(childSessionId: string): Promise<HiddenCompletion | null>;
    recoveryState?(
        childSessionId: string,
    ): Promise<"active" | "terminal" | "unavailable" | "unknown">;
    interrupt?(childSessionId: string): Promise<void>;
    /**
     * Release the run's place in the executor's per-role queue (OpenCode 2 runs one
     * hidden historian run at a time) while its child session stays open, for a
     * historian child kept open for turn two. Executors without such a queue omit
     * this method.
     */
    detach?(handle: HiddenRunHandle): void;
    /** Read an interrupted child's output without treating it as a settled completion. */
    collectPartial?(handle: HiddenRunHandle, limit: number): Promise<HiddenCompletion>;
    close(
        handle: HiddenRunHandle | null,
        settlement: {
            promptSettled: boolean;
            /** Release local resources without deleting the durable recovery source. */
            retainForRecovery?: boolean;
            privacySensitive: boolean;
            context: string;
            log: (message: string) => void;
        },
    ): Promise<void>;
}

export interface CompartmentRunnerDeps<
    Client extends PluginContext["client"] | undefined = PluginContext["client"],
> {
    hiddenCompletionExecutor?: HiddenCompletionExecutor;
    compactionMarkerStrategy?: {
        setPending?: typeof import("../../features/magic-context/storage").setPendingCompactionMarkerState;
        publish?: typeof import("./compaction-marker-manager").updateCompactionMarkerAfterPublication;
    };
    client: Client;
    db: Database;
    sessionId: string;
    /**
     * Historian chunk budget — how much raw history historian processes per
     * call. Bounded by the HISTORIAN model's context window, not main's.
     * Derived via `deriveHistorianChunkTokens(historianContextLimit)`.
     */
    historianChunkTokens: number;
    historianTimeoutMs?: number;
    /** Immutable protected-tail boundary resolved by the trigger/force path. Tests may omit it and use the default-snapshot factory. */
    boundarySnapshot?: ProtectedTailBoundarySnapshot;
    /** Provider-overflow pressure for quota decisions, not for sizing the protected tail. */
    drainBudgetUsagePercentage?: number;
    reportDrainSkip?: import("./historian-drain-gate").HistorianDrainSkipReporter;
    /** Optional stale-snapshot refresh hook. Manual wrapup uses this so stale
     *  snapshots re-resolve with the keep-watermark override instead of falling
     *  back to normal pressure math. */
    refreshBoundarySnapshot?: (
        snapshot: ProtectedTailBoundarySnapshot,
        validation: BoundarySnapshotValidationResult,
    ) => ProtectedTailBoundarySnapshot | null;
    /** Current resolved main-model context limit used to reject stale boundary snapshots after model switches. */
    currentContextLimit?: number;
    /** Active OpenCode historian entry, including its request variant. */
    model?: ModelInput;
    /** Known context limit for the same resolved historian model. Unknown means no producer guard. */
    historianContextLimit?: number;
    /** Output reservation configured on the historian agent request. */
    historianMaxOutputTokens?: number;
    /** Resolved fallback chain for historian-family calls (historian + compressor). */
    fallbackModels?: readonly ModelInput[];
    language?: string;
    directory: string;
    /** Session decision used by injection; an explicit undefined means no project. */
    projectIdentity?: string;
    historyBudgetTokens?: number;
    fallbackModelId?: string;
    ensureProjectRegistered?: (directory: string, db: Database) => Promise<void>;
    getNotificationParams?: () => NotificationParams;
    /** When true, extract user behavior observations from historian output */
    experimentalUserMemories?: boolean;
    /** False when the dreamer is not runnable, so the historian prompt asks it
     *  to skip user observations nothing could review. Undefined counts as true. */
    userObservationsRequested?: boolean;
    /** When true, inject wall-clock dates on compartments in <session-history>. */
    experimentalTemporalAwareness?: boolean;
    /** When true, run an editor pass after successful historian output to clean
     *  low-signal U: lines and cross-compartment duplicates. */
    historianTwoPass?: boolean;
    historianExpandTools?: Record<string, string | false>;
    /** Live source for checking rebuilt input when model reads use a frozen projection. */
    readRecompPublicationInput?: import("./read-session-chunk").ReadHistorianInputRange;
    /**
     * Cross-session memory feature gate (`memory.enabled` config). When false,
     * historian/recomp must NOT promote session facts into project memories
     * and must NOT generate or store embeddings. Issue #44.
     */
    memoryEnabled?: boolean;
    memoryInjectionBudgetTokens?: number;
    /** Main session's memory identity; null means it has none. */
    memoryProjectPath?: string | null;
    /** Admission reason for recovery paths that bypass the regular trigger. */
    recoveryTriggerReason?:
        | "overflow_recovery"
        | "emergency_95"
        | "startup_recovery"
        | "recovery_chain";
    /**
     * Automatic-promotion gate (`memory.auto_promote` config). When false (and
     * memory is otherwise enabled), tools and search still work, but historian
     * does not auto-promote session facts to memories. Users can still write
     * memories explicitly via `ctx_memory write`. Issue #44.
     */
    autoPromote?: boolean;
    /** Test-only lane override; application still checks the frozen answering identity. */
    memoryLifecycleLane?: TurnOneLane;
    historianTurnTwo?: "on" | "off";
    /** Reads the current switch after asynchronous replies, including config reloads. */
    historianTurnTwoIsEnabled?: () => boolean;
    memoryLifecycleTrialAuthorization?: import("../../features/magic-context/memory/turn-two-profile").TurnTwoTrialAuthorization;
    /**
     * Historian and check model profiles (`ReportedProfile`) that a recorded replay
     * validated for turn two. None is validated yet, so on an enabled lane every
     * edit, merge and replacement is deferred (retried, then left pending) rather
     * than applied; tests pass profiles here to exercise those paths.
     */
    memoryLifecycleValidatedProfiles?: readonly import("../../features/magic-context/memory/lifecycle-gates").ReportedProfile[];
    /** Overrides the turn-two neighbour embedder (tests). */
    memoryLifecycleEmbedQuery?: import("../../features/magic-context/memory/turn-two-retrieval").TurnTwoQueryEmbedder;
    /**
     * Called after compartment state is published. The runner marks the active
     * run as published before invoking this callback.
     */
    onCompartmentStatePublished?: (sessionId: string) => void;
    /**
     * Called once an incremental run has read its chunk, with the chunk's raw
     * message ordinals. A pass that waits for the run names the chunk if the
     * wait runs out.
     */
    onChunkSelected?: (chunk: { start: number; end: number }) => void;
    /** Live recomp-phase progress callback (sidebar / status). The runner emits
     *  "recomp"-phase updates (start + each pass); the caller owns the migration
     *  and terminal (done/failed) phases. Best-effort, never throws into the loop. */
    onRecompProgress?: (progress: RecompProgress) => void;
    /**
     * When true, publication preserves the in-memory injection cache until a
     * later materializing pass consumes the deferred refresh.
     */
    preserveInjectionCacheUntilConsumed?: boolean;
    /**
     * Plan v6 §4: Called when historian/recomp publication wrote a pending
     * compaction-marker row in-transaction (deferring marker application to a
     * later materializing pass). Consumer (hook.ts) seeds
     * `liveSessionState.deferredHistoryRefreshSessions` so the next consuming
     * postprocess pass drains the pending blob and applies the marker.
     */
    onDeferredMarkerPending?: (sessionId: string) => void;
    /** Holder id for the DB-backed compartment-state lease guarding publish paths. */
    compartmentLeaseHolderId?: string;
    /**
     * Called synchronously the moment the runner commits to a REAL historian
     * pass — after every no-op early-return (stale/empty snapshot, nothing to
     * compact, drain-quota) and immediately before the first `await`. Background
     * starts reach this callback only after yielding to the transform; the
     * active-run registration includes the scheduled startup until it settles.
     */
    onHistorianRunStarted?: () => void;
    /** Manual wrapup bypasses the pressure-window quota but keeps the no-progress breaker. */
    forceDrainQuota?: boolean;
    /** Persist a weak-lookahead final compartment for coverage, but skip durable promotion. */
    forceKeepLastCompartment?: boolean;
}

export type HiddenCompartmentRunnerDeps = CompartmentRunnerDeps<
    PluginContext["client"] | undefined
> & {
    /** OpenCode 2 can reload while a pending run has not yet started reading history. */
    isHistorianInstanceDisposed?: () => boolean;
};

export interface CandidateCompartment {
    sequence: number;
    startMessage: number;
    endMessage: number;
    startMessageId: string;
    endMessageId: string;
    startBlockIndex?: number | null;
    endBlockIndex?: number | null;
    title: string;
    /** v2: P1 tier text (mirror). v1/compressor: flat content. */
    content: string;
    /** v2 paraphrase tiers (model B). Null/undefined for v1/flat compartments.
     *  Nullability matches CompartmentInput so candidates and staging rows
     *  round-trip through each other without type friction. */
    p1?: string | null;
    p2?: string | null;
    p3?: string | null;
    p4?: string | null;
    /** v2 decay-rate signal (1-100). Null/undefined for v1/flat. */
    importance?: number | null;
    /** v2 comma-separated activity types. Null/undefined for v1/flat. */
    episodeType?: string | null;
}

/**
 * A historian child kept open after a validated turn one, so turn two continues the
 * same session. Its owner must call `close` once no turn-two stage is in flight.
 */
export interface RetainedHistorianChild {
    executor: HiddenCompletionExecutor;
    handle: HiddenRunHandle;
    agent: string;
    /** The system prompt turn one ran with; its hash is the historian's profile hash. */
    system: string;
    model?: ModelInput;
    directory: string;
    /** Turn one's reply text. */
    turnOneText: string;
    /** The model the provider reported for turn one, when the carrier exposes it. */
    providerId?: string;
    modelId?: string;
    reportedProfile?: import("../../features/magic-context/memory/lifecycle-gates").ReportedProfile;
    close(): Promise<void>;
}

export interface HistorianRunResult {
    reportedProfile?: import("../../features/magic-context/memory/lifecycle-gates").ReportedProfile;
    /** Set only when the caller asked to retain the child and the run succeeded. */
    retained?: RetainedHistorianChild;
    refusal?: HiddenCompletionRefusal;
    ok: boolean;
    result?: string;
    error?: string;
    /** Select a failure reason suitable for durable storage where the source is known. */
    failureReason?: string;
    dumpPath?: string;
    invocationId?: number;
}

export type ValidatedHistorianPassResult =
    | {
          ok: true;
          compartments: CandidateCompartment[];
          facts: ParsedFact[];
          droppedFactBlocks?: number;
          droppedFacts?: number;
          userObservations?: string[];
          /** Durable standing-question candidates for Primers v1 (stored side-table only).
           *  `originCompartmentIndex` is the 1-based index into THIS publish's
           *  emitted compartments (same convention as `<events>` at_compartment);
           *  undefined → emission falls back to the chunk span. */
          primerCandidates?: Array<{ question: string; originCompartmentIndex?: number }>;
          /** v2: historian-extracted events (stored, not rendered). */
          events?: ParsedEvent[];
          /**
           * Subagent-invocation id of the model attempt that actually produced
           * this validated output (primary, repair, editor, or fallback). The
           * caller uses it as the exact `historian_runs.subagent_invocation_id`
           * FK so the telemetry row joins to the right tokens/model — a kind-
           * filtered "latest invocation" lookup mislinks recomp passes (recorded
           * under subagent='recomp') to a stale subagent='historian' row.
           */
          invocationId?: number | null;
          /** The child that produced the published reply, kept open for turn two. */
          retainedChild?: RetainedHistorianChild;
          reportedProfile?: import("../../features/magic-context/memory/lifecycle-gates").ReportedProfile;
      }
    | {
          ok: false;
          error: string;
          failureReason?: string;
          reportedProfile?: import("../../features/magic-context/memory/lifecycle-gates").ReportedProfile;
          invocationId?: number | null;
      };

export interface StoredCompartmentRange {
    startMessage: number;
    endMessage: number;
}

export interface HistorianProgressCallbacks {
    onRepairRetry?: (error: string) => Promise<void>;
    /** Fired before each fallback model attempt in `runFallbackHistorianPass`
     *  (after the primary + repair failed). `modelId` is the model about to be
     *  tried; `index`/`total` describe its position in the fallback chain. Lets
     *  the caller surface "trying fallback X…" in live progress. */
    onModelFallback?: (modelId: string, index: number, total: number) => void;
}
