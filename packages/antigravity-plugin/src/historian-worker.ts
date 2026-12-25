#!/usr/bin/env bun
/**
 * Antigravity Historian worker — compartmentalizes older turns of an Antigravity
 * conversation and lifts durable knowledge into shared project memories.
 *
 * Can run both:
 *   1. As a detached background CLI process spawned by the Stop hook:
 *        bun historian-worker.js --session <id> --transcript <path> --cwd <dir>
 *   2. Directly via `runAntigravityHistorian(...)` from `ctx_historian` MCP tool
 *      or unit/integration tests.
 */

import { DEFAULT_HISTORIAN_TIMEOUT_MS } from "@magic-context/core/config/schema/magic-context";
import { embedAndStoreCompartmentChunks } from "@magic-context/core/features/magic-context/compartment-embedding";
import { insertCompartmentEvents } from "@magic-context/core/features/magic-context/compartment-events";
import {
	appendCompartments,
	getCompartments,
} from "@magic-context/core/features/magic-context/compartment-storage";
import {
	embedPromotedFacts,
	promoteSessionFactsDurable,
} from "@magic-context/core/features/magic-context/memory";
import { getMemoriesByProject } from "@magic-context/core/features/magic-context/memory/storage-memory";
import {
	recordHistorianRun,
	summarizeImportance,
	tallyFactsByCategory,
} from "@magic-context/core/features/magic-context/storage-historian-runs";
import { insertPrimerCandidates } from "@magic-context/core/features/magic-context/storage-primers";
import { getLatestHistorianInvocationId } from "@magic-context/core/features/magic-context/storage-subagent-invocations";
import { insertUserMemoryCandidates } from "@magic-context/core/features/magic-context/user-memory/storage-user-memory";
import {
	buildCompartmentAgentPrompt,
	COMPARTMENT_AGENT_SYSTEM_PROMPT,
	COMPARTMENT_STRUCTURAL_SYSTEM_PROMPT,
} from "@magic-context/core/hooks/magic-context/compartment-prompt";
import {
	buildHistorianRepairPrompt,
	validateHistorianOutput,
} from "@magic-context/core/hooks/magic-context/compartment-runner-validation";
import type { RawMessage } from "@magic-context/core/hooks/magic-context/read-session-raw";
import { sessionLog } from "@magic-context/core/shared/logger";
import { resolveHistorianModel } from "@magic-context/core/shared/model-resolution";
import type { Database } from "@magic-context/core/shared/sqlite";
import type { SubagentRunner } from "@magic-context/core/shared/subagent-runner";
import { bootAntigravityRuntime, shutdownAntigravityRuntime } from "./runtime";
import { AntigravitySubagentRunner } from "./subagent-runner";
import {
	formatRawMessageTranscript,
	indexAntigravityTranscript,
	parseAntigravityTranscript,
} from "./transcript";

export const DEFAULT_MIN_NEW_MESSAGES = 8;
export const DEFAULT_PROTECTED_TAIL_MESSAGES = 4;

export interface RunAntigravityHistorianOptions {
	db: Database;
	sessionId: string;
	projectIdentity: string;
	projectDir: string;
	transcriptPath: string;
	config: import("@magic-context/core/config").MagicContextPluginConfig;
	runner?: SubagentRunner;
	/** Structural rebuild mode (/ctx-recomp): extraction-free. */
	extractionFree?: boolean;
	/** Override protected tail message count (e.g. /ctx-wrapup). */
	keepTailMessages?: number;
	/** Force run even if fewer than DEFAULT_MIN_NEW_MESSAGES unsummarized messages exist. */
	force?: boolean;
}

export interface AntigravityHistorianResult {
	ok: boolean;
	skipped?: boolean;
	reason?: string;
	compartmentsAdded: number;
	factsPromoted: number;
	range?: { start: number; end: number };
}

function formatChunkSource(messages: RawMessage[]): string {
	if (messages.length === 0) return "";
	const first = messages[0]?.ordinal ?? 1;
	const last = messages[messages.length - 1]?.ordinal ?? first;
	const body = messages.map((msg) => formatRawMessageTranscript(msg)).join("\n\n");
	return `Messages ${first}-${last}:\n\n${body}`;
}

function formatExistingMemoriesForDedup(db: Database, projectIdentity: string): string {
	const active = getMemoriesByProject(db, projectIdentity).filter((m) => m.status === "active");
	if (active.length === 0) return "";
	const lines = active
		.slice(0, 60)
		.map((m) => `- [${m.category}] #${m.id}: ${m.content.replace(/\s+/g, " ").trim()}`);
	return `<project-memory>\n${lines.join("\n")}\n</project-memory>`;
}

export async function runAntigravityHistorian(
	options: RunAntigravityHistorianOptions,
): Promise<AntigravityHistorianResult> {
	const { db, sessionId, projectIdentity, projectDir, transcriptPath, config } = options;

	const resolvedModels = resolveHistorianModel(config, "antigravity");
	if (!resolvedModels.primary) {
		return {
			ok: false,
			skipped: true,
			reason: "No historian.antigravity.model configured in magic-context.jsonc.",
			compartmentsAdded: 0,
			factsPromoted: 0,
		};
	}

	// Ensure transcript messages are indexed before compartmentalizing.
	indexAntigravityTranscript(db, sessionId, transcriptPath);
	const parsed = parseAntigravityTranscript(transcriptPath);
	const allMessages = parsed.messages;
	if (allMessages.length === 0) {
		return {
			ok: true,
			skipped: true,
			reason: "Transcript has no messages yet.",
			compartmentsAdded: 0,
			factsPromoted: 0,
		};
	}

	const existing = getCompartments(db, sessionId);
	const lastCoveredEnd = existing.length > 0 ? (existing[existing.length - 1]?.endMessage ?? 0) : 0;
	const keepTail = Math.max(0, options.keepTailMessages ?? DEFAULT_PROTECTED_TAIL_MESSAGES);
	const eligibleEnd = allMessages.length - keepTail;
	const startOrdinal = lastCoveredEnd + 1;

	if (eligibleEnd < startOrdinal) {
		return {
			ok: true,
			skipped: true,
			reason: "All messages outside protected tail are already compartmentalized.",
			compartmentsAdded: 0,
			factsPromoted: 0,
		};
	}

	const slice = allMessages.filter((m) => m.ordinal >= startOrdinal && m.ordinal <= eligibleEnd);
	if (!options.force && slice.length < DEFAULT_MIN_NEW_MESSAGES) {
		return {
			ok: true,
			skipped: true,
			reason: `Only ${slice.length} unsummarized messages (threshold ${DEFAULT_MIN_NEW_MESSAGES}).`,
			compartmentsAdded: 0,
			factsPromoted: 0,
		};
	}

	const inputSource = formatChunkSource(slice);
	const projectMemory =
		config.memory.enabled && !options.extractionFree
			? formatExistingMemoriesForDedup(db, projectIdentity)
			: "";

	const systemPrompt = options.extractionFree
		? COMPARTMENT_STRUCTURAL_SYSTEM_PROMPT
		: COMPARTMENT_AGENT_SYSTEM_PROMPT;

	const userPrompt = buildCompartmentAgentPrompt({
		seedExamples: "",
		sessionReferences: "",
		projectMemory,
		inputSource,
		memoryEnabled: config.memory.enabled,
		userObservationsRequested: config.dreamer?.disable !== true,
		extractionFree: options.extractionFree,
	});

	const runner = options.runner ?? new AntigravitySubagentRunner({ db });
	const runResult = await runner.run({
		agent: "historian",
		systemPrompt,
		userMessage: userPrompt,
		model: resolvedModels.primary.model,
		thinkingLevel: resolvedModels.primary.qualifier,
		fallbackModels: resolvedModels.fallbacks,
		timeoutMs: DEFAULT_HISTORIAN_TIMEOUT_MS,
		cwd: projectDir,
		accountingSessionId: sessionId,
		accountingModelConfigKey: resolvedModels.primary.sourceConfigKey,
		accountingSubagent: options.extractionFree ? "recomp" : "historian",
	});

	if (!runResult.ok) {
		sessionLog(sessionId, `antigravity historian failed: ${runResult.error}`);
		return {
			ok: false,
			reason: runResult.error,
			compartmentsAdded: 0,
			factsPromoted: 0,
		};
	}

	const validationChunk = {
		startIndex: startOrdinal,
		endIndex: eligibleEnd,
		lines: slice.map((m) => ({ ordinal: m.ordinal, messageId: m.id })),
	};
	const priorRanges = existing.map((c) => ({
		startMessage: c.startMessage,
		endMessage: c.endMessage,
	}));
	const sequenceOffset = existing.length;

	let validation = validateHistorianOutput(
		runResult.assistantText,
		sessionId,
		validationChunk,
		priorRanges,
		sequenceOffset,
	);
	if (!validation.ok) {
		const repairPrompt = buildHistorianRepairPrompt(
			userPrompt,
			runResult.assistantText,
			validation.error,
		);
		const repairResult = await runner.run({
			agent: "historian",
			systemPrompt,
			userMessage: repairPrompt,
			model: resolvedModels.primary.model,
			thinkingLevel: resolvedModels.primary.qualifier,
			fallbackModels: resolvedModels.fallbacks,
			timeoutMs: 120_000,
			cwd: projectDir,
			accountingSessionId: sessionId,
			accountingModelConfigKey: resolvedModels.primary.sourceConfigKey,
			accountingSubagent: options.extractionFree ? "recomp" : "historian",
		});
		if (repairResult.ok) {
			validation = validateHistorianOutput(
				repairResult.assistantText,
				sessionId,
				validationChunk,
				priorRanges,
				sequenceOffset,
			);
		}
	}

	if (!validation.ok) {
		sessionLog(sessionId, `antigravity historian validation failed: ${validation.error}`);
		return {
			ok: false,
			reason: `Historian output failed validation: ${validation.error}`,
			compartmentsAdded: 0,
			factsPromoted: 0,
		};
	}

	const {
		compartments,
		facts,
		events = [],
		userObservations = [],
		primerCandidates = [],
	} = validation;
	const msgByOrdinal = new Map(allMessages.map((m) => [m.ordinal, m]));

	appendCompartments(
		db,
		sessionId,
		compartments.map((c) => ({
			...c,
			startMessageId: c.startMessageId ?? msgByOrdinal.get(c.startMessage)?.id ?? null,
			endMessageId: c.endMessageId ?? msgByOrdinal.get(c.endMessage)?.id ?? null,
		})),
	);

	const persistedAfter = getCompartments(db, sessionId);
	const newlyPersisted = persistedAfter.slice(existing.length);

	if (events.length > 0 && newlyPersisted.length > 0) {
		try {
			const compartmentIds = newlyPersisted.map((c) => c.id);
			insertCompartmentEvents(db, sessionId, events, compartmentIds);
		} catch {
			// Best-effort event logging.
		}
	}

	let factsPromoted = 0;
	if (!options.extractionFree && config.memory.enabled && facts.length > 0) {
		try {
			const promoted = promoteSessionFactsDurable(
				db,
				sessionId,
				projectIdentity,
				facts.map((f) => ({
					category: f.category,
					content: f.content,
				})),
			);
			factsPromoted = promoted.factsPromoted;
			if (promoted.newMemoryRefs.length > 0) {
				await embedPromotedFacts(db, sessionId, projectIdentity, promoted.newMemoryRefs);
			}
		} catch (error) {
			sessionLog(sessionId, `antigravity fact promotion error: ${String(error)}`);
		}
	}

	if (!options.extractionFree && userObservations.length > 0) {
		try {
			insertUserMemoryCandidates(
				db,
				userObservations.map((content) => ({
					content,
					sessionId,
					sourceCompartmentStart: startOrdinal,
					sourceCompartmentEnd: eligibleEnd,
				})),
			);
		} catch {
			// Best-effort user memory candidate capture.
		}
	}

	if (!options.extractionFree && primerCandidates.length > 0) {
		try {
			insertPrimerCandidates(
				db,
				primerCandidates.map((cand) => ({
					projectPath: projectIdentity,
					harness: "antigravity",
					sessionId,
					question: cand.question,
					sourceStartMessageId: msgByOrdinal.get(startOrdinal)?.id ?? "",
					sourceEndMessageId: msgByOrdinal.get(eligibleEnd)?.id ?? "",
					sourceStartOrdinal: startOrdinal,
					sourceEndOrdinal: eligibleEnd,
					sourceMessageTime: msgByOrdinal.get(eligibleEnd)?.createdAt ?? Date.now(),
				})),
			);
		} catch {
			// Best-effort primer candidate capture.
		}
	}

	// Best-effort compartment chunk embedding for semantic history search.
	if (newlyPersisted.length > 0) {
		try {
			await embedAndStoreCompartmentChunks(
				db,
				sessionId,
				projectIdentity,
				newlyPersisted.map((c) => ({
					id: c.id,
					sequence: c.sequence,
					startMessage: c.startMessage,
					endMessage: c.endMessage,
					title: c.title,
					p1: c.p1,
				})),
			);
		} catch {
			// Embeddings are best-effort; FTS remains active.
		}
	}

	try {
		const importance = summarizeImportance(
			compartments
				.map((c) => c.importance)
				.filter((n): n is number => typeof n === "number" && Number.isFinite(n)),
		);
		const invocationId = getLatestHistorianInvocationId(db, sessionId);
		recordHistorianRun(db, {
			sessionId,
			harness: "antigravity",
			subagentInvocationId: invocationId,
			runKind: options.extractionFree ? "recomp" : "incremental",
			status: "success",
			chunkStartOrdinal: startOrdinal,
			chunkEndOrdinal: eligibleEnd,
			compartmentsProduced: newlyPersisted.length,
			compartmentIdMin: newlyPersisted[0]?.id ?? null,
			compartmentIdMax: newlyPersisted[newlyPersisted.length - 1]?.id ?? null,
			factsEmitted: facts.length,
			factsByCategory: tallyFactsByCategory(facts),
			importanceMin: importance.min,
			importanceMax: importance.max,
			importanceAvg: importance.avg,
		});
	} catch {
		// Telemetry recording is best-effort.
	}

	return {
		ok: true,
		compartmentsAdded: newlyPersisted.length,
		factsPromoted,
		range: { start: startOrdinal, end: eligibleEnd },
	};
}

// CLI entrypoint when spawned detached by the Stop hook.
async function main(): Promise<void> {
	const args = process.argv.slice(2);
	const getArg = (flag: string): string | undefined => {
		const idx = args.indexOf(flag);
		return idx >= 0 ? args[idx + 1] : undefined;
	};
	const sessionId = getArg("--session");
	const transcriptPath = getArg("--transcript");
	const cwd = getArg("--cwd") ?? process.cwd();
	const force = args.includes("--force");

	if (!sessionId || !transcriptPath) {
		process.exit(0);
	}

	const runtime = await bootAntigravityRuntime({
		projectDir: cwd,
		sessionId,
		registerEmbeddings: true,
	});
	if (!runtime?.projectIdentity) {
		process.exit(0);
	}

	try {
		await runAntigravityHistorian({
			db: runtime.db,
			sessionId,
			projectIdentity: runtime.projectIdentity,
			projectDir: runtime.projectDir,
			transcriptPath,
			config: runtime.config,
			force,
		});
	} finally {
		await shutdownAntigravityRuntime({ closeDb: true });
	}
}

if (import.meta.main) {
	void main();
}
