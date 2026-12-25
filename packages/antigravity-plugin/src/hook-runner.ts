#!/usr/bin/env bun
/**
 * Antigravity lifecycle hook runner for Magic Context.
 *
 * Invoked by Antigravity from `hooks.json`:
 *   bun ./dist/hook-runner.js SessionStart
 *   bun ./dist/hook-runner.js PreInvocation
 *   bun ./dist/hook-runner.js Stop
 *
 * Strict protojson contract:
 *   - Reads camelCase JSON payload from stdin.
 *   - Writes ONLY valid camelCase protojson to stdout (`{}` or `{ "injectSteps": [...] }`).
 *   - Always exits 0 (fail-open) so a hook issue never blocks the user's turn.
 *   - Immediately exits `{}` when `MAGIC_CONTEXT_SUBAGENT=1` (prevents recursion).
 *   - Immediately exits `{}` on `PreInvocation` when `invocationNum > 0` (zero
 *     latency overhead during tool-call loops).
 */

import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { getCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import { log } from "@magic-context/core/shared/logger";
import { resolveHistorianModel } from "@magic-context/core/shared/model-resolution";
import { renderAntigravityM0, renderAntigravityM1Delta } from "./context-renderer";
import { DEFAULT_MIN_NEW_MESSAGES, DEFAULT_PROTECTED_TAIL_MESSAGES } from "./historian-worker";
import { loadHookState, saveHookState, writeActiveSessionPointer } from "./hook-state";
import { bootAntigravityRuntime, shutdownAntigravityRuntime } from "./runtime";
import { indexAntigravityTranscript, resolveTranscriptPath } from "./transcript";

export interface AntigravityHookInput {
	conversationId?: string;
	workspacePaths?: string[];
	transcriptPath?: string;
	artifactDirectoryPath?: string;
	modelName?: string;
	lastUserInput?: string;
	hookEventName?: string;
	cwd?: string;
	invocationNum?: number;
	initialNumSteps?: number;
	executionNum?: number;
	terminationReason?: string;
	fullyIdle?: boolean;
	continuationActive?: boolean;
}

export interface AntigravityHookOutput {
	injectSteps?: Array<{
		systemMessage: {
			systemMessage: string;
		};
	}>;
}

const HISTORIAN_SPAWN_COOLDOWN_MS = 60_000;

function resolveProjectDir(input: AntigravityHookInput): string {
	const cwd = input.cwd?.trim();
	if (cwd && existsSync(cwd)) return cwd;
	const firstWs = input.workspacePaths?.find((p) => p?.trim() && existsSync(p.trim()));
	if (firstWs) return firstWs.trim();
	return process.cwd();
}

function resolveWorkerScriptPath(): string {
	const here = dirname(fileURLToPath(import.meta.url));
	const jsPath = join(here, "historian-worker.js");
	if (existsSync(jsPath)) return jsPath;
	return join(here, "historian-worker.ts");
}

function spawnDetachedHistorianWorker(args: {
	sessionId: string;
	transcriptPath: string;
	cwd: string;
}): void {
	const workerPath = resolveWorkerScriptPath();
	if (!existsSync(workerPath)) return;
	const runtimeBin = process.execPath || "bun";
	try {
		const child = spawn(
			runtimeBin,
			[
				workerPath,
				"--session",
				args.sessionId,
				"--transcript",
				args.transcriptPath,
				"--cwd",
				args.cwd,
			],
			{
				cwd: args.cwd,
				detached: true,
				stdio: "ignore",
				env: {
					...process.env,
					MAGIC_CONTEXT_SUBAGENT: "1",
				},
			},
		);
		child.unref();
	} catch (error) {
		log("[magic-context][antigravity] failed to spawn background historian", error);
	}
}

export async function handleAntigravityHook(
	eventArg: string | undefined,
	input: AntigravityHookInput,
	options: { dbPath?: string; spawnHistorian?: boolean } = {},
): Promise<AntigravityHookOutput> {
	if (process.env.MAGIC_CONTEXT_SUBAGENT === "1") {
		return {};
	}

	const event = eventArg ?? input.hookEventName ?? "";
	if (
		event === "PreInvocation" &&
		typeof input.invocationNum === "number" &&
		input.invocationNum > 0
	) {
		return {};
	}

	const conversationId = input.conversationId?.trim();
	if (!conversationId) {
		return {};
	}

	const projectDir = resolveProjectDir(input);
	const needsEmbeddings = event === "PreInvocation";

	const runtime = await bootAntigravityRuntime({
		projectDir,
		sessionId: conversationId,
		registerEmbeddings: needsEmbeddings,
		dbPath: options.dbPath,
	});
	if (!runtime?.projectIdentity) {
		return {};
	}

	const { db, config, projectIdentity } = runtime;
	const state = loadHookState(
		conversationId,
		projectIdentity,
		projectDir,
		input.artifactDirectoryPath,
	);

	if (
		projectDir.trim() &&
		(event === "SessionStart" || event === "PreInvocation" || event === "Stop")
	) {
		try {
			const pointerTranscriptPath =
				input.transcriptPath?.trim() ||
				resolveTranscriptPath(conversationId, input.transcriptPath) ||
				undefined;
			writeActiveSessionPointer({
				conversationId,
				cwd: projectDir,
				...(input.workspacePaths?.length
					? {
							workspacePaths: input.workspacePaths.filter(
								(p): p is string => typeof p === "string" && p.trim().length > 0,
							),
						}
					: {}),
				...(pointerTranscriptPath ? { transcriptPath: pointerTranscriptPath } : {}),
				...(input.artifactDirectoryPath?.trim()
					? { artifactDirectoryPath: input.artifactDirectoryPath.trim() }
					: {}),
				updatedAt: Date.now(),
			});
		} catch (error) {
			log("[magic-context][antigravity] failed to write active session pointer", error);
		}
	}

	try {
		if (event === "SessionStart") {
			const m0 = renderAntigravityM0({
				db,
				projectIdentity,
				projectDir,
				sessionId: conversationId,
				config,
			});
			saveHookState(
				{
					...state,
					projectIdentity,
					projectDir,
					m0Injected: true,
					maxMemoryId: m0.maxMemoryId,
					maxMemoryMutationId: m0.maxMemoryMutationId,
					injectedMemoryIds: m0.injectedMemoryIds,
					lastCompartmentSeq: m0.lastCompartmentSeq,
					surfacedNoteIds: m0.surfacedNoteIds,
				},
				input.artifactDirectoryPath,
			);
			if (!m0.text) return {};
			return {
				injectSteps: [{ systemMessage: { systemMessage: m0.text } }],
			};
		}

		if (event === "PreInvocation") {
			if (!state.m0Injected) {
				const m0 = renderAntigravityM0({
					db,
					projectIdentity,
					projectDir,
					sessionId: conversationId,
					config,
				});
				saveHookState(
					{
						...state,
						projectIdentity,
						projectDir,
						m0Injected: true,
						maxMemoryId: m0.maxMemoryId,
						maxMemoryMutationId: m0.maxMemoryMutationId,
						injectedMemoryIds: m0.injectedMemoryIds,
						lastCompartmentSeq: m0.lastCompartmentSeq,
						surfacedNoteIds: m0.surfacedNoteIds,
					},
					input.artifactDirectoryPath,
				);
				if (!m0.text) return {};
				return {
					injectSteps: [{ systemMessage: { systemMessage: m0.text } }],
				};
			}

			const delta = await renderAntigravityM1Delta({
				db,
				projectIdentity,
				sessionId: conversationId,
				state,
				lastUserInput: input.lastUserInput,
				config,
			});
			saveHookState(delta.nextState, input.artifactDirectoryPath);
			if (!delta.text) return {};
			return {
				injectSteps: [{ systemMessage: { systemMessage: delta.text } }],
			};
		}

		if (event === "Stop") {
			const transcriptPath = resolveTranscriptPath(conversationId, input.transcriptPath);
			if (!transcriptPath) return {};

			const indexed = indexAntigravityTranscript(db, conversationId, transcriptPath);
			let nextState = {
				...state,
				lastIndexedStepIndex: Math.max(state.lastIndexedStepIndex, indexed.maxStepIndex),
			};

			// Trigger background Historian if configured and enough unsummarized turns accumulated.
			const resolvedHistorian = resolveHistorianModel(config, "antigravity");
			const canSpawn =
				options.spawnHistorian !== false &&
				Boolean(resolvedHistorian.primary) &&
				Date.now() - state.lastHistorianSpawnAt >= HISTORIAN_SPAWN_COOLDOWN_MS;

			if (canSpawn && indexed.totalMessages > DEFAULT_PROTECTED_TAIL_MESSAGES) {
				const compartments = getCompartments(db, conversationId);
				const lastEnd =
					compartments.length > 0 ? (compartments[compartments.length - 1]?.endMessage ?? 0) : 0;
				const eligibleCount = indexed.totalMessages - DEFAULT_PROTECTED_TAIL_MESSAGES - lastEnd;
				if (eligibleCount >= DEFAULT_MIN_NEW_MESSAGES) {
					spawnDetachedHistorianWorker({
						sessionId: conversationId,
						transcriptPath,
						cwd: projectDir,
					});
					nextState = {
						...nextState,
						lastHistorianStepIndex: indexed.maxStepIndex,
						lastHistorianSpawnAt: Date.now(),
					};
				}
			}

			saveHookState(nextState, input.artifactDirectoryPath);
			return {};
		}

		return {};
	} catch (error) {
		log(`[magic-context][antigravity] hook ${event} failed (fail-open)`, error);
		return {};
	} finally {
		await shutdownAntigravityRuntime({ closeDb: false });
	}
}

async function readStdinText(): Promise<string> {
	const chunks: Buffer[] = [];
	for await (const chunk of process.stdin) {
		chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
	}
	return Buffer.concat(chunks).toString("utf8");
}

async function main(): Promise<void> {
	if (process.env.MAGIC_CONTEXT_SUBAGENT === "1") {
		process.stdout.write("{}\n");
		return;
	}

	const eventArg = process.argv[2];
	let input: AntigravityHookInput = {};
	try {
		const raw = (await readStdinText()).trim();
		if (raw) {
			input = JSON.parse(raw) as AntigravityHookInput;
		}
	} catch {
		process.stdout.write("{}\n");
		return;
	}

	try {
		const result = await handleAntigravityHook(eventArg, input);
		process.stdout.write(`${JSON.stringify(result)}\n`);
	} catch (error) {
		log("[magic-context][antigravity] unhandled hook error", error);
		process.stdout.write("{}\n");
	}
}

if (import.meta.main) {
	void main();
}
