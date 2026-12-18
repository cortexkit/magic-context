import { homedir } from "node:os";
import { parse, resolve } from "node:path";
import type {
	DreamerConfig,
	EmbeddingConfig,
} from "@magic-context/core/config/schema/magic-context";
import { openOpenCodeDb } from "@magic-context/core/features/magic-context/dreamer/open-opencode-db";
import {
	buildDreamTaskRuntimeConfigs,
	userMemoryCollectionEnabled,
} from "@magic-context/core/features/magic-context/dreamer/task-config";
import { createDreamTaskExecutor } from "@magic-context/core/features/magic-context/dreamer/task-executor";
import type { DreamTaskName } from "@magic-context/core/features/magic-context/dreamer/task-registry";
import type { DreamTaskRuntimeConfig } from "@magic-context/core/features/magic-context/dreamer/task-scheduler";
import {
	type ManualRunResult,
	runManualDream,
} from "@magic-context/core/features/magic-context/dreamer/task-scheduler";
import {
	DreamTokenBudgetExceeded,
	type DreamTokenBudgetState,
} from "@magic-context/core/features/magic-context/dreamer/token-budget";
import { isUsableProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import { startDreamScheduleTimer as defaultStartDreamScheduleTimer } from "@magic-context/core/plugin/dream-timer";
import { extractLatestAssistantText } from "@magic-context/core/shared/assistant-message-extractor";
import { log } from "@magic-context/core/shared/logger";
import type { ModelHarness } from "@magic-context/core/shared/model-resolution";
import {
	noteModelActivityMonitored,
	noteModelOutputReceived,
} from "@magic-context/core/shared/model-suggestion-retry";
import { isRecord } from "@magic-context/core/shared/record-type-guard";
import type {
	CompletedSubagentToolCall,
	CurateMemoryToolCall,
} from "@magic-context/core/shared/subagent-runner";
import { HiddenAgentStepLimit } from "@magic-context/core/v2/hooks/hidden-child";
import { ensureProjectRegisteredFromPiDirectory } from "../embedding-bootstrap";
import { isPiModelRegistered } from "../model-chain-health";
import { ZEN_FREE_TIER_FAILURE } from "../pi-zen-free-tier";
import { PiSubagentRunner } from "../subagent-runner";
import { piEventShowsModelOutput } from "./model-activity";
import { createPiPrimerRawProviderFactory } from "./primer-raw-provider-pi";
import { PiRetrospectiveRawProvider } from "./retrospective-raw-provider-pi";

export interface PiDreamerOptions {
	db: ContextDatabase;
	projectDir: string;
	projectIdentity: string;
	/** One stable token per full Pi extension instance. */
	registrationOwner: object;
	/** Resolved runnable DreamerConfig from loadPiConfig(). When disable=true, the caller does not register. */
	config: DreamerConfig;
	modelRegistry?: { find(provider: string, modelId: string): unknown };
	/** The host's explicit history directory; null means the native nested tree. */
	sessionDir?: string | null;
	sampleDreamRun?: () => {
		dreamerConfig?: DreamerConfig;
		mural?: { enabled: boolean };
		gitCommitIndexing?: PiDreamerOptions["gitCommitIndexing"];
	};
	/** Active Pi-compatible host used to select per-harness model configuration. */
	harness: Extract<ModelHarness, "pi" | "omp">;
	/**
	 * Dreamer needs the real embedding config so it can
	 * (a) maintain near-duplicate/stale memories using deterministic file gates and
	 * (b) re-embed memory content when it gets rewritten by `improve`.
	 * Hardcoded `{provider:"off"}` previously meant dreamer skipped both
	 * paths even when the user had a real embedding model configured.
	 */
	embeddingConfig: EmbeddingConfig;
	/**
	 * Dreamer needs the real memory.enabled gate so the
	 * memory-promotion pipeline (consolidation + improve + archive) can
	 * actually write to the project memory store. Hardcoded `false`
	 * previously made dreamer's memory tasks a no-op.
	 */
	memoryEnabled: boolean;
	retinaHandoff?: boolean;
	smartNotesEnabled?: boolean;
	mural?: { enabled: boolean };
	language?: string;
	gitCommitIndexing: {
		enabled: boolean;
		since_days: number;
		max_commits: number;
	};
	/**
	 * G5: fired after dreamer publishes content that may affect
	 * <project-docs>, <user-profile>, or <key-files>. Implementation
	 * lives in context-handler (Slice 3); when undefined, refresh is a
	 * no-op (no harm — caches just stay stale until next /ctx-flush or
	 * system-prompt hash change). Slice 3 passes
	 * `signalPiSystemPromptRefreshForProject` here.
	 */
	onAdjunctsRefreshNeeded?: (projectIdentity: string) => void;
}

type DreamTimerRegistration = Parameters<
	typeof defaultStartDreamScheduleTimer
>[0];
type DreamTimerClient = DreamTimerRegistration["client"];

interface SessionCreateArgs {
	query?: unknown;
	body?: unknown;
}

interface SessionMessagesArgs {
	path: { id: string };
}

interface SessionPromptArgs extends SessionMessagesArgs {
	tokenBudget?: number;
	body?: unknown;
	signal?: AbortSignal | null;
}

type SessionDeleteArgs = SessionMessagesArgs;
type SessionAbortArgs = SessionMessagesArgs;

interface SessionUpdateArgs extends SessionMessagesArgs {
	body?: { time?: { archived?: unknown } };
}

interface ProjectRegistration {
	/** Unique per timer build. Optional only for registrations retained across reload from older code. */
	generation?: object;
	cleanup: () => void;
	activeOwner: object;
	owners: Map<object, PiDreamerOptions>;
	/** Run dream tasks for this project IMMEDIATELY (Dreamer v2 manual path).
	 *  `task` forces one task ignoring its gate; `undefined` runs all enabled. The
	 *  registered dreamer timer also runs due tasks on its own schedule.
	 *  Keep this parameter order stable: registrations are shared across reloads. */
	runManual: (
		task: DreamTaskName | undefined,
		registrationOwner: object,
	) => Promise<ManualRunResult>;
	/** The directory this registration was built for. `resolveProjectIdentity`
	 *  is intentionally identical across worktrees/clones of one repo, so a
	 *  `/cd` into a different checkout of the SAME repo keeps the same identity
	 *  but a different directory. We track it so re-registration can detect the
	 *  switch and rebuild against the new checkout + its config instead of
	 *  silently reusing the first one. */
	projectDir: string;
	modelRegistry?: PiDreamerOptions["modelRegistry"];
}

type PiSubagentRunnerFactory = () => PiSubagentRunner;

const warnedUnknownModels = new Set<string>();
const modelAvailability = new WeakMap<object, Map<string, boolean>>();

export function validatePiDreamerModels(
	tasks: DreamTaskRuntimeConfig[],
	registry: NonNullable<PiDreamerOptions["modelRegistry"]>,
	harness: PiDreamerOptions["harness"] = "pi",
): DreamTaskRuntimeConfig[] {
	let resolved = modelAvailability.get(registry);
	if (!resolved) {
		resolved = new Map();
		modelAvailability.set(registry, resolved);
	}
	return tasks.map((task) => {
		const entries = [task.model, ...(task.fallbackModels ?? [])].filter(
			(entry): entry is NonNullable<typeof entry> => entry !== undefined,
		);
		const valid = entries.filter((entry) => {
			const model = typeof entry === "string" ? entry : entry.model;
			// OMP expands role selectors in the child CLI, not in the model registry.
			// Keep this outside the cache so Pi never inherits OMP's alias exemption.
			if (harness === "omp" && model.startsWith("@")) return true;
			let available = resolved.get(model);
			if (available === undefined) {
				available = isPiModelRegistered(model, registry, harness);
				// Positives only. OMP hydrates discovery-backed providers such as
				// `litellm` from a fire-and-forget boot refresh that the startup
				// path never awaits (config/model-registry.ts
				// `#refreshRuntimeDiscoveries`, main.ts `refreshInBackground`), and
				// extension `registerProvider` calls are themselves queued until
				// after extension loading -- so a miss during registration usually
				// means "not yet", not "absent". Remembering the miss pinned the
				// historian off for the whole process even after the model became
				// visible; OMP's own consumers re-check after awaiting instead
				// (session/agent-session.ts `#retryInactiveAdvisorAfterModelDiscovery`).
				// A genuinely absent model costs one extra `find()` per re-resolution,
				// which happens per transform pass.
				if (available) resolved.set(model, available);
			}
			if (available) return true;
			if (!warnedUnknownModels.has(model)) {
				log(`[dreamer] WARNING: dropping Pi model not found: ${model}`);
				warnedUnknownModels.add(model);
			}
			return false;
		});
		return {
			...task,
			model: valid[0],
			fallbackModels: valid.slice(1),
			modelChainUnavailable: entries.length > 0 && valid.length === 0,
		};
	});
}

interface PiDreamerSession {
	id: string;
	directory: string;
	title?: string;
	messages: unknown[];
	/** The prompt currently running in this session, so `session.abort` can stop it. */
	activeRun?: { controller: AbortController; settled: Promise<void> };
}

const PI_DREAMER_PROJECTS = Symbol.for(
	"magic-context.pi.dreamer-registered-projects",
);

function getRegisteredProjects(): Map<string, ProjectRegistration> {
	const globals = globalThis as Record<symbol, unknown>;
	const existing = globals[PI_DREAMER_PROJECTS];
	if (existing instanceof Map) {
		return existing as Map<string, ProjectRegistration>;
	}
	const projects = new Map<string, ProjectRegistration>();
	globals[PI_DREAMER_PROJECTS] = projects;
	return projects;
}

const registeredProjects = getRegisteredProjects();
const sessionsById = new Map<string, PiDreamerSession>();
const PI_DREAMER_IN_FLIGHT = Symbol.for("magic-context.pi.dreamer-in-flight");
const inFlightDreams = (() => {
	const globals = globalThis as Record<symbol, unknown>;
	const existing = globals[PI_DREAMER_IN_FLIGHT];
	if (existing instanceof Map) {
		return existing as Map<Promise<unknown>, object>;
	}
	const dreams = new Map<Promise<unknown>, object>();
	globals[PI_DREAMER_IN_FLIGHT] = dreams;
	return dreams;
})();
const dreamAbortControllers = new Map<object, Set<AbortController>>();

export function abortInFlightDreamers(registrationOwner: object): void {
	for (const controller of dreamAbortControllers.get(registrationOwner) ?? []) {
		controller.abort();
	}
}

let sessionCounter = 0;
let piSubagentRunnerFactory: PiSubagentRunnerFactory = () =>
	new PiSubagentRunner();
let startDreamScheduleTimerFn: typeof defaultStartDreamScheduleTimer =
	defaultStartDreamScheduleTimer;

/** Initialize the Pi-side dreamer integration: register this project with
 *  the singleton timer, ensure PiSubagentRunner is the active runner. */
export function registerPiDreamerProject(opts: PiDreamerOptions): void {
	const directory = resolve(opts.projectDir);
	if (
		// A directory the identity resolver refuses (home, or a folder inside a
		// dotfiles repository rooted at home) arrives with an empty identity.
		// It is not a project, so nothing may be scheduled under that key.
		!isUsableProjectIdentity(opts.projectIdentity) ||
		directory === parse(directory).root ||
		directory === homedir()
	) {
		return;
	}

	const existing = registeredProjects.get(opts.projectIdentity);
	const owners = existing?.owners ?? new Map<object, PiDreamerOptions>();
	owners.delete(opts.registrationOwner);
	owners.set(opts.registrationOwner, opts);
	const notifyOwnersOfAdjunctRefresh = (projectIdentity: string): void => {
		const callbacks = new Set(
			[...owners.values()]
				.map((owner) => owner.onAdjunctsRefreshNeeded)
				.filter((callback) => callback !== undefined),
		);
		for (const callback of callbacks) callback(projectIdentity);
	};
	if (existing) {
		// Same identity and directory genuinely reuses the timer. Registrations
		// retained by an older module have no generation and must rebuild once.
		if (
			existing.generation &&
			existing.projectDir === opts.projectDir &&
			(!opts.modelRegistry || existing.modelRegistry)
		) {
			return;
		}
		// A different checkout or legacy registration has a timer + client closure
		// pinned to stale options. Tear it down before rebuilding below.
		existing.cleanup();
		registeredProjects.delete(opts.projectIdentity);
	}

	const generation = {};
	// Build the scheduled client once. Manual runs build owner-bound clients
	// below; both paths share the same `inFlightDreams` accounting and the
	// same module-private `sessionsById` table.
	const client = createPiDreamerClient(
		opts,
		notifyOwnersOfAdjunctRefresh,
		() => {
			const current = registeredProjects.get(opts.projectIdentity);
			return (
				current?.generation === generation &&
				current.owners.get(opts.registrationOwner)?.projectDir ===
					opts.projectDir
			);
		},
		() =>
			opts.sampleDreamRun
				? opts.sampleDreamRun().dreamerConfig?.maxTokens
				: opts.config.maxTokens,
		() => opts.sampleDreamRun?.().dreamerConfig ?? opts.config,
	);

	let cleanup: (() => void) | undefined;
	let cancelled = false;
	const modelRegistry = opts.modelRegistry;
	// This owner can switch sessions without replacing the project timer.
	const scheduledSessionDir = () =>
		owners.get(opts.registrationOwner)?.sessionDir;
	void startDreamScheduleTimerFn({
		directory: opts.projectDir,
		projectIdentity: opts.projectIdentity,
		harness: opts.harness,
		client,
		dreamerConfig: opts.config,
		validateTaskModels: modelRegistry
			? (tasks) => validatePiDreamerModels(tasks, modelRegistry, opts.harness)
			: undefined,
		sampleDreamRun: opts.sampleDreamRun,
		language: opts.language,
		gitCommitIndexing: opts.gitCommitIndexing,
		memoryEnabled: opts.memoryEnabled,
		embeddingConfig: opts.embeddingConfig,
		retinaHandoff: opts.retinaHandoff,
		smartNotesEnabled: opts.smartNotesEnabled,
		mural: opts.mural,
		ensureRegistered: ensureProjectRegisteredFromPiDirectory,
		// Pi retrospectives read JSONL messages and context.db activity, not
		// OpenCode's message store. Scheduled and manual runs use this provider.
		retrospectiveRawProvider: () =>
			new PiRetrospectiveRawProvider({
				projectCwd: opts.projectDir,
				contextDb: opts.db,
				sessionDir: scheduledSessionDir(),
			}),
		// SCHEDULED refresh-primers likewise needs the Pi JSONL factory so its
		// open-book seed renders raw U:/TC: lines; without it the scheduled task
		// silently ran closed-book (the manual /ctx-dream path already wires this).
		primerRawProviderFactory: (sessionId) =>
			createPiPrimerRawProviderFactory({ sessionDir: scheduledSessionDir() })(
				sessionId,
			),
	}).then((timerCleanup) => {
		if (cancelled) {
			// A stale registration must release its timer resource even when a newer
			// A→B→A registration uses the same directory. The shared timer cleanup
			// is registration-identity-aware, so this cannot remove the replacement.
			if (
				registeredProjects.get(opts.projectIdentity)?.generation !== generation
			) {
				timerCleanup?.();
			}
			return;
		}
		cleanup = timerCleanup;
	});

	// Manual /ctx-dream (Dreamer v2): run dream tasks NOW via the per-task
	// scheduler, using an owner-bound DreamTimerClient facade (cast at the
	// boundary — it implements the session.{create,prompt,messages,delete}
	// surface the executor consumes; TS can't see structural compatibility
	// through the wrapper). Project-scoped: only this project's tasks run.
	// Scheduled runs keep using the timer's client above; binding manual runs
	// to their owner lets session_shutdown wait only for that instance's work.
	const runManual = async (
		task: DreamTaskName | undefined,
		registrationOwner: object,
	): Promise<ManualRunResult> => {
		const manualOpts = owners.get(registrationOwner);
		if (!manualOpts) {
			throw new Error(
				`Pi dreamer registration owner is no longer active for project ${opts.projectIdentity}`,
			);
		}
		const sampled = manualOpts.sampleDreamRun?.();
		const dreamerConfig = sampled?.dreamerConfig ?? manualOpts.config;
		if (dreamerConfig.disable === true) {
			throw new Error(
				`Pi dreamer is disabled for project ${opts.projectIdentity}`,
			);
		}
		const mural = sampled?.mural ?? manualOpts.mural;
		const manualClient = createPiDreamerClient(
			manualOpts,
			notifyOwnersOfAdjunctRefresh,
			() =>
				owners.get(manualOpts.registrationOwner)?.projectDir ===
				manualOpts.projectDir,
			() => dreamerConfig.maxTokens,
			() => dreamerConfig,
		);
		const manualRun = runManualDream({
			db: manualOpts.db,
			projectIdentity: manualOpts.projectIdentity,
			projectMemoryEnabled: manualOpts.memoryEnabled,
			smartNotesEnabled: manualOpts.smartNotesEnabled,
			tasks: manualOpts.modelRegistry
				? validatePiDreamerModels(
						buildDreamTaskRuntimeConfigs(
							dreamerConfig,
							manualOpts.harness,
							manualOpts.language,
							manualOpts.smartNotesEnabled,
						),
						manualOpts.modelRegistry,
						manualOpts.harness,
					)
				: buildDreamTaskRuntimeConfigs(
						dreamerConfig,
						manualOpts.harness,
						manualOpts.language,
						manualOpts.smartNotesEnabled,
					),
			executor: createDreamTaskExecutor({
				client: manualClient as never,
				sessionDirectory: manualOpts.projectDir,
				openOpenCodeDb,
				retrospectiveRawProvider: new PiRetrospectiveRawProvider({
					projectCwd: manualOpts.projectDir,
					contextDb: manualOpts.db,
					sessionDir: manualOpts.sessionDir,
				}),
				primerRawProviderFactory: createPiPrimerRawProviderFactory({
					sessionDir: manualOpts.sessionDir,
				}),
				userMemoryCollectionEnabled: userMemoryCollectionEnabled(dreamerConfig),
				ensureProjectRegistered: ensureProjectRegisteredFromPiDirectory,
				language: manualOpts.language,
				retinaHandoff: manualOpts.retinaHandoff,
				smartNotesEnabled: manualOpts.smartNotesEnabled,
				mural,
			}),
			task,
		});
		// Track the whole manual run, including lease waits before its first
		// subagent prompt, so owner-scoped shutdown cannot miss it.
		inFlightDreams.set(manualRun, manualOpts.registrationOwner);
		try {
			return await manualRun;
		} finally {
			inFlightDreams.delete(manualRun);
		}
	};

	registeredProjects.set(opts.projectIdentity, {
		generation,
		activeOwner: opts.registrationOwner,
		owners,
		cleanup: () => {
			cancelled = true;
			cleanup?.();
		},
		runManual,
		projectDir: opts.projectDir,
		modelRegistry: opts.modelRegistry,
	});
}

/**
 * Run one dream cycle IMMEDIATELY for the given project, mirroring
 * OpenCode's `/ctx-dream` behavior. Returns the run result, or `null`
 * if there's nothing to dequeue (queue empty or another worker holds
 * the lease — see `processDreamQueue` semantics). Throws if the project or
 * owner isn't registered (call `registerPiDreamerProject` first).
 *
 * The user-visible reason this exists: without it, the user types
 * `/ctx-dream` and gets "queued, the timer will run it eventually" —
 * which makes the command feel broken even though the queue entry is
 * really there. Mirroring OpenCode's behavior lets us actually drain
 * it on the same turn. The owner is required so same-directory
 * re-registration always resolves the current owner options.
 */
export async function runPiDreamForProject(
	projectIdentity: string,
	task: DreamTaskName | undefined,
	registrationOwner: object,
): Promise<ManualRunResult> {
	const registration = registeredProjects.get(projectIdentity);
	if (!registration) {
		throw new Error(
			`Pi dreamer not registered for project ${projectIdentity}; call registerPiDreamerProject() first`,
		);
	}
	return registration.runManual(task, registrationOwner);
}

/** Cleanup hook — call from session_shutdown to release this session's ownership. */
export function unregisterPiDreamerProject(opts: {
	projectIdentity: string;
	registrationOwner: object;
}): void {
	const registration = registeredProjects.get(opts.projectIdentity);
	if (!registration?.owners.delete(opts.registrationOwner)) {
		return;
	}

	if (registration.owners.size > 0) {
		if (registration.activeOwner !== opts.registrationOwner) return;
		// The active worktree owner left while sibling sessions still use this
		// project. Rebuild once from the most recently registered remaining owner
		// so the shared timer follows a live session, then retain every sibling
		// owner without repeatedly replacing the timer.
		const remaining = [...registration.owners.values()];
		const replacementOptions = remaining[remaining.length - 1];
		if (!replacementOptions) return;
		registration.cleanup();
		registeredProjects.delete(opts.projectIdentity);
		registerPiDreamerProject(replacementOptions);
		const replacement = registeredProjects.get(opts.projectIdentity);
		if (replacement) {
			for (const remainingOptions of remaining) {
				replacement.owners.set(
					remainingOptions.registrationOwner,
					remainingOptions,
				);
			}
		}
		return;
	}

	registration.cleanup();
	registeredProjects.delete(opts.projectIdentity);
}

/** Wait for any currently-running dreamer task owned by this extension
 * instance to finish gracefully. Used in `session_shutdown`; omitting the owner
 * waits for all tasks and remains available for process-exit callers and tests.
 * Same pattern as `awaitInFlightHistorians()`. */
export async function awaitInFlightDreamers(
	registrationOwner?: object,
): Promise<void> {
	const runs =
		registrationOwner === undefined
			? [...inFlightDreams.keys()]
			: [...inFlightDreams.entries()]
					.filter(([, owner]) => owner === registrationOwner)
					.map(([run]) => run);
	if (runs.length === 0) return;
	await Promise.allSettled(runs);
}

/**
 * Minutes the Pi subprocess may run past its task's own timeout. The executor's
 * abort signal ends a task at its configured timeout; the subprocess ceiling
 * sits this far above it, so the signal always fires first and the run is
 * reported as the task's timeout rather than a killed runner.
 */
const RUNNER_TIMEOUT_HEADROOM_MINUTES = 5;

/** Task timeout assumed when the dream session's task can't be identified. */
const UNKNOWN_TASK_TIMEOUT_MINUTES = 30;

function createPiDreamerClient(
	opts: PiDreamerOptions,
	onAdjunctsRefreshNeeded = opts.onAdjunctsRefreshNeeded,
	isRegistrationOwnerActive: () => boolean = () => true,
	getMaxOutputTokens: () => number | undefined = () => opts.config.maxTokens,
	getDreamerConfig: () => PiDreamerOptions["config"] = () => opts.config,
): DreamTimerClient & {
	readTokenBudget: (
		task: string,
	) => { spent: number; finalizeFired: boolean } | undefined;
	readChildTokenBudget: (
		sessionId: string,
	) => DreamTokenBudgetState | undefined;
} {
	const runner = piSubagentRunnerFactory();
	const budgetStates = new Map<
		string,
		{ spent: number; finalizeFired: boolean }
	>();
	const childBudgetStates = new Map<string, DreamTokenBudgetState>();
	const assertRegistrationOwnerActive = (): void => {
		if (!isRegistrationOwnerActive()) {
			throw new Error(
				`Pi dreamer registration is no longer active for project ${opts.projectIdentity}`,
			);
		}
	};

	const session = {
		create: async (args: SessionCreateArgs) => {
			assertRegistrationOwnerActive();
			const sessionId = `magic-context-pi-dream-${++sessionCounter}`;
			sessionsById.set(sessionId, {
				id: sessionId,
				directory: readDirectory(args) ?? opts.projectDir,
				title: readSessionTitle(args),
				messages: [],
			});
			return { id: sessionId };
		},
		// PiSubagentRunner owns accounting because it sees every message_end usage
		// payload. Keeping this list empty prevents the shared executor from writing
		// a second, synthetic invocation row for the same task.
		list: async () => ({ data: [] as Array<{ id: string }> }),
		prompt: async (args: SessionPromptArgs) => {
			const sessionId = args.path.id;
			const dreamSession = sessionsById.get(sessionId);
			if (!dreamSession) {
				throw new Error(`Pi dreamer session not found: ${sessionId}`);
			}

			assertRegistrationOwnerActive();

			const userMessage = extractUserMessage(args);
			const systemPrompt = extractSystemPrompt(args);
			// Per-task model override (Dreamer v2): the SHARED executor
			// (promptSyncWithValidatedOutputRetry) owns fallback iteration — it
			// rewrites body.model to each candidate (per-task model, then the
			// per-task fallback chain) and calls this facade once per attempt. So
			// we use body.model as the current attempt's model and pass
			// fallbackModels: undefined; passing the dreamer-level chain here would
			// double-iterate and override a task's own (possibly empty) chain.
			const perTaskModel = extractBodyModel(args);
			const requestedAgent = extractBodyAgent(args) ?? "magic-context-dreamer";
			const accountingTask = accountingTaskFromTitle(dreamSession.title);
			const taskConfig = accountingTask
				? buildDreamTaskRuntimeConfigs(getDreamerConfig(), opts.harness).find(
						(entry) => entry.task === accountingTask,
					)
				: undefined;
			const controller = new AbortController();
			let controllers = dreamAbortControllers.get(opts.registrationOwner);
			if (!controllers) {
				controllers = new Set();
				dreamAbortControllers.set(opts.registrationOwner, controllers);
			}
			controllers.add(controller);
			noteModelActivityMonitored(args.signal ?? undefined);
			const runPromise = runner.run({
				onProgress: (progress) => {
					if (
						progress.type === "raw_event" &&
						piEventShowsModelOutput(progress.event)
					)
						noteModelOutputReceived(args.signal ?? undefined);
				},
				agent: requestedAgent,
				systemPrompt,
				userMessage,
				model: perTaskModel,
				fallbackModels: undefined,
				// The executor enforces the per-task timeout via its abort signal.
				// The subprocess ceiling follows that timeout plus headroom, so it
				// never ends a task the signal would still let run.
				timeoutMs:
					((taskConfig?.timeoutMinutes ?? UNKNOWN_TASK_TIMEOUT_MINUTES) +
						RUNNER_TIMEOUT_HEADROOM_MINUTES) *
					60 *
					1000,
				cwd: dreamSession.directory,
				signal: args.signal
					? AbortSignal.any([args.signal, controller.signal])
					: controller.signal,
				// modelBodyField writes the active entry qualifier as OpenCode's
				// `variant`; the Pi facade translates that same wire field into
				// `--thinking` without letting a primary level leak to fallbacks.
				thinkingLevel: extractBodyVariant(args),
				maxOutputTokens: getMaxOutputTokens(),
				accountingSessionId: opts.projectIdentity,
				accountingSubagent: "dreamer",
				accountingTask,
				accountingModelConfigKey: taskConfig?.modelConfigKey,
				tokenBudget: args.tokenBudget ?? taskConfig?.tokenBudget,
			});
			inFlightDreams.set(runPromise, opts.registrationOwner);
			// Settles after this prompt has stored the run's result, so a caller that
			// aborts and then reads `messages` sees any partial decisions.
			let markSettled = () => {};
			const activeRun = {
				controller,
				settled: new Promise<void>((resolve) => {
					markSettled = resolve;
				}),
			};
			dreamSession.activeRun = activeRun;
			try {
				const result = await runPromise;
				const budget = result.meta?.tokenBudget as
					| DreamTokenBudgetState
					| undefined;
				// A late result from an archived or deleted session must not recreate its state.
				if (budget && sessionsById.get(sessionId) === dreamSession) {
					const prior = childBudgetStates.get(sessionId);
					childBudgetStates.set(sessionId, {
						...budget,
						budget: prior?.budget ?? budget.budget,
						spent: (prior?.spent ?? 0) + budget.spent,
						finalizeFired:
							(prior?.finalizeFired ?? false) || budget.finalizeFired,
					});
				}
				const budgetTask = accountingTaskFromTitle(dreamSession.title);
				if (budgetTask && budget && typeof budget.spent === "number") {
					const prior = budgetStates.get(budgetTask);
					budgetStates.set(budgetTask, {
						spent: (prior?.spent ?? 0) + budget.spent,
						finalizeFired:
							(prior?.finalizeFired ?? false) || budget.finalizeFired === true,
					});
				}
				assertRegistrationOwnerActive();
				const mappingMessages = result.meta?.mappingMessages;
				const isVerification =
					budgetTask === "verify" || budgetTask === "verify-broad";
				const hasMemoryDecisions =
					(budgetTask === "map-memories" || isVerification) &&
					result.meta?.failureClass !== ZEN_FREE_TIER_FAILURE &&
					Array.isArray(mappingMessages);
				if (hasMemoryDecisions) {
					// Retain decisions before raising a step/timeout error; the shared
					// mapper/verifier reads this session to bank closed decisions.
					dreamSession.messages = mappingMessages
						.filter(isRecord)
						.filter((message) => message.role === "assistant")
						.map((message) =>
							makeMessage(
								"assistant",
								Array.isArray(message.content)
									? message.content
											.filter(isRecord)
											.flatMap((part): SyntheticPart[] =>
												part.type === "text" && typeof part.text === "string"
													? [{ type: "text", text: part.text }]
													: part.type === "toolCall"
														? syntheticToolParts(1)
														: [],
											)
									: [],
							),
						);
					// Pi may retain only tool turns while its runner keeps the final text separately.
					if (
						result.ok &&
						result.assistantText?.trim() &&
						!dreamSession.messages.some((message) =>
							extractLatestAssistantText([message])?.trim(),
						)
					) {
						dreamSession.messages.push(
							makeMessage("assistant", [
								{ type: "text", text: result.assistantText },
							]),
						);
					}
				}
				if (!result.ok) {
					if (result.reason === "token_budget") {
						throw new DreamTokenBudgetExceeded(
							dreamSession.id,
							Number(
								(result.meta?.tokenBudget as { spent?: number } | undefined)
									?.spent ?? 0,
							),
						);
					}
					if (result.reason === "step_limit") {
						throw new HiddenAgentStepLimit(
							"pi-dreamer",
							Number(result.meta?.cap),
						);
					}
					const error = new Error(
						`Pi dreamer subagent failed (${result.reason}): ${result.error}`,
					);
					if (result.transient) {
						(error as Error & { transient?: boolean }).transient = true;
					}
					throw error;
				}
				if (!hasMemoryDecisions)
					dreamSession.messages = [
						makeMessage("user", [{ type: "text", text: userMessage }]),
						makeMessage("assistant", [
							// Keep result statuses so refresh can distinguish completed calls from attempts.
							...syntheticToolParts(
								result.toolCallCount ?? 0,
								result.completedToolCalls,
								accountingTask === "curate"
									? (result.curateMemoryToolCalls ?? [])
									: undefined,
							),
							...(result.assistantText
								? [{ type: "text" as const, text: result.assistantText }]
								: []),
						]),
					];
				// G5: fire conservatively after every successful dreamer task. Many
				// dreamer tasks (verify, curate, docs) don't touch the system-
				// prompt adjuncts, but improve / maintain-docs / user-memory-review
				// can update <project-docs>, <user-profile>, or <key-files>. The cost
				// of one extra disk read per session next turn is tiny compared to
				// stale adjuncts surviving until restart.
				onAdjunctsRefreshNeeded?.(opts.projectIdentity);
			} finally {
				inFlightDreams.delete(runPromise);
				controllers.delete(controller);
				if (controllers.size === 0)
					dreamAbortControllers.delete(opts.registrationOwner);
				if (dreamSession.activeRun === activeRun)
					dreamSession.activeRun = undefined;
				markSettled();
			}
		},
		// The shared timeout/abort path calls this to stop the child run, not just
		// the caller's wait on it. Waiting for the run to settle also lets a
		// map-memories or verify run store its partial decisions before the
		// caller reads them back with `messages`.
		abort: async (args: SessionAbortArgs) => {
			const activeRun = sessionsById.get(args.path.id)?.activeRun;
			if (!activeRun) return {};
			activeRun.controller.abort();
			await activeRun.settled;
			return {};
		},
		// Shared teardown archives a child whose prompt did not settle and leaves
		// it to OpenCode's age-gated sweep. Pi keeps sessions in memory and has no
		// such sweep, so archiving evicts the session here, after the caller's
		// failure path has already read its messages. Eviction does not wait for
		// the run to settle: a run that never settles must not pin the session.
		update: async (args: SessionUpdateArgs) => {
			if (typeof args.body?.time?.archived !== "number") return {};
			evictSession(args.path.id);
			return {};
		},
		messages: async (args: SessionMessagesArgs) => {
			assertRegistrationOwnerActive();
			const dreamSession = sessionsById.get(args.path.id);
			return { data: dreamSession?.messages ?? [] };
		},
		delete: async (args: SessionDeleteArgs) => {
			evictSession(args.path.id);
			return {};
		},
	};
	function evictSession(sessionId: string): void {
		sessionsById.delete(sessionId);
		childBudgetStates.delete(sessionId);
	}

	return {
		// Pi runs background tasks in --no-session subprocesses, so they never
		// appear in the user's session list and need no parent to hide them.
		backgroundSessionsAreHidden: true,
		session,
		readTokenBudget: (task: string) => budgetStates.get(task),
		readChildTokenBudget: (sessionId: string) =>
			childBudgetStates.get(sessionId),
		resetDreamTokenBudget: (task: string) => budgetStates.delete(task),
	} as unknown as DreamTimerClient & {
		readTokenBudget: (
			task: string,
		) => { spent: number; finalizeFired: boolean } | undefined;
		readChildTokenBudget: (
			sessionId: string,
		) => DreamTokenBudgetState | undefined;
		resetDreamTokenBudget: (task: string) => void;
	};
}

function readDirectory(args: { query?: unknown }): string | undefined {
	const query = args.query;
	if (typeof query !== "object" || query === null) {
		return undefined;
	}

	const directory = (query as { directory?: unknown }).directory;
	return typeof directory === "string" && directory.length > 0
		? directory
		: undefined;
}

function accountingTaskFromTitle(title: string | undefined): string | null {
	if (!title) return null;
	if (title.startsWith("magic-context-smart-note-confirm-")) {
		return "evaluate-smart-notes";
	}
	const task = title.slice("magic-context-dream-".length);
	if (!title.startsWith("magic-context-dream-") || task.length === 0)
		return null;
	// Two child titles use a shorter name than their configured task.
	if (task === "classify") return "classify-memories";
	if (task === "user-memories") return "review-user-memories";
	return task;
}

function readSessionTitle(args: { body?: unknown }): string | undefined {
	const body = args.body;
	if (typeof body !== "object" || body === null) {
		return undefined;
	}

	const title = (body as { title?: unknown }).title;
	return typeof title === "string" ? title : undefined;
}

function extractUserMessage(args: { body?: unknown }): string {
	const body = args.body;
	if (typeof body !== "object" || body === null) {
		return "";
	}

	const parts = (body as { parts?: unknown }).parts;
	if (!Array.isArray(parts)) {
		return "";
	}

	return parts
		.map((part) => {
			if (typeof part !== "object" || part === null) {
				return "";
			}
			const text = (part as { text?: unknown }).text;
			return typeof text === "string" ? text : "";
		})
		.filter((text) => text.length > 0)
		.join("\n");
}

function extractSystemPrompt(args: { body?: unknown }): string {
	const body = args.body;
	if (typeof body !== "object" || body === null) {
		return "";
	}

	const system = (body as { system?: unknown }).system;
	return typeof system === "string" ? system : "";
}

/** Read the per-task `body.model` ({ providerID, modelID }) the executor sets,
 *  back into a "provider/model" spec the PiSubagentRunner expects. */
function extractBodyModel(args: { body?: unknown }): string | undefined {
	const body = args.body;
	if (typeof body !== "object" || body === null) return undefined;
	const model = (body as { model?: unknown }).model;
	if (typeof model !== "object" || model === null) return undefined;
	const providerID = (model as { providerID?: unknown }).providerID;
	const modelID = (model as { modelID?: unknown }).modelID;
	if (typeof providerID === "string" && typeof modelID === "string") {
		return `${providerID}/${modelID}`;
	}
	return undefined;
}

function extractBodyVariant(args: { body?: unknown }): string | undefined {
	const body = args.body;
	if (typeof body !== "object" || body === null) return undefined;
	const variant = (body as { variant?: unknown }).variant;
	return typeof variant === "string" && variant.length > 0
		? variant
		: undefined;
}

function extractBodyAgent(args: { body?: unknown }): string | undefined {
	const body = args.body;
	if (typeof body !== "object" || body === null) return undefined;
	const agent = (body as { agent?: unknown }).agent;
	return typeof agent === "string" && agent.length > 0 ? agent : undefined;
}

type SyntheticPart =
	| { type: "text"; text: string }
	| {
			type: "tool";
			callID?: string;
			tool: string;
			state: {
				status?: "completed" | "pending" | "error";
				input: Record<string, unknown>;
				output?: string;
				error?: string;
			};
	  };

/**
 * Rebuild tool parts for the shared executor. Completed calls retain their
 * tool identity and result status; the remaining count becomes generic parts
 * that represent attempts, not evidence of success.
 */
function syntheticToolParts(
	count: number,
	completedCalls: readonly CompletedSubagentToolCall[] = [],
	curateCalls?: readonly CurateMemoryToolCall[],
): SyntheticPart[] {
	const calls: SyntheticPart[] = curateCalls
		? curateCalls.map((call) => ({
				type: "tool" as const,
				callID: call.id,
				tool: call.name,
				state: {
					status: call.status,
					input: call.arguments,
					...(call.output === undefined
						? {}
						: call.status === "error"
							? { error: call.output }
							: { output: call.output }),
				},
			}))
		: completedCalls.map((call, index) => ({
				type: "tool" as const,
				callID: `pi-completed-tool-${index}`,
				tool: call.name,
				state: {
					status: "completed" as const,
					input: call.arguments,
					output: "completed",
				},
			}));
	const remaining = Array.from(
		{ length: Math.max(0, Math.floor(count) - calls.length) },
		() => ({
			type: "tool" as const,
			tool: "investigation",
			state: { input: { description: "investigation step" } },
		}),
	);
	return [...calls, ...remaining];
}

function makeMessage(
	role: "user" | "assistant",
	parts: SyntheticPart[],
): unknown {
	return {
		info: {
			role,
			time: { created: Date.now() },
		},
		parts,
	};
}

export const __test = {
	accountingTaskFromTitle,
	syntheticToolParts,
	registeredProjectCount: () => registeredProjects.size,
	hasSession: (sessionId: string) => sessionsById.has(sessionId),
	clearRegistrationGeneration: (projectIdentity: string) => {
		const registration = registeredProjects.get(projectIdentity);
		if (registration) delete registration.generation;
	},
	setPiSubagentRunnerFactory: (factory: PiSubagentRunnerFactory) => {
		piSubagentRunnerFactory = factory;
	},
	setStartDreamScheduleTimerFactory: (
		factory: typeof defaultStartDreamScheduleTimer,
	) => {
		startDreamScheduleTimerFn = factory;
	},
	reset: () => {
		for (const registration of registeredProjects.values()) {
			registration.cleanup();
		}
		registeredProjects.clear();
		sessionsById.clear();
		inFlightDreams.clear();
		dreamAbortControllers.clear();
		sessionCounter = 0;
		piSubagentRunnerFactory = () => new PiSubagentRunner();
		startDreamScheduleTimerFn = defaultStartDreamScheduleTimer;
	},
};
