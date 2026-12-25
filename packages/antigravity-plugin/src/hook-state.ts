/**
 * Per-conversation watermark state for Antigravity lifecycle hooks.
 *
 * Stored inside the conversation's `artifactDirectoryPath/scratch/.mc_hook_state.json`
 * (or under the Antigravity temp dir when artifactDirectoryPath is absent) so
 * SessionStart, PreInvocation, and Stop hooks stay fast and idempotent across
 * invocations without mutating earlier trajectory turns.
 */

import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { getMagicContextTempDir } from "@magic-context/core/shared/data-path";

export interface AntigravityHookState {
	version: 1;
	conversationId: string;
	projectIdentity: string;
	projectDir: string;
	m0Injected: boolean;
	maxMemoryId: number;
	maxMemoryMutationId: number;
	injectedMemoryIds: number[];
	lastCompartmentSeq: number;
	surfacedNoteIds: number[];
	lastIndexedStepIndex: number;
	lastHistorianStepIndex: number;
	lastHistorianSpawnAt: number;
	updatedAt: number;
}

/**
 * Pointer to the user's most recent live Antigravity conversation so the
 * long-lived MCP server (whose own cwd is the plugin folder and whose env may
 * omit `ANTIGRAVITY_CONVERSATION_ID`) can resolve the active session and
 * workspace when the side-pane or global MCP App calls `ctx_panel({})`.
 */
export interface ActiveSessionPointer {
	conversationId: string;
	cwd: string;
	workspacePaths?: string[];
	transcriptPath?: string;
	artifactDirectoryPath?: string;
	updatedAt: number;
}

export function resolveActiveSessionPointerPath(): string {
	const override = process.env.MC_AGY_ACTIVE_SESSION_FILE?.trim();
	if (override) return override;
	return join(getMagicContextTempDir("antigravity"), "active-session.json");
}

export function writeActiveSessionPointer(pointer: ActiveSessionPointer): void {
	const filePath = resolveActiveSessionPointerPath();
	mkdirSync(dirname(filePath), { recursive: true, mode: 0o700 });
	const tmpPath = `${filePath}.${process.pid}.tmp`;
	const next: ActiveSessionPointer = {
		...pointer,
		updatedAt: Number.isFinite(pointer.updatedAt) ? pointer.updatedAt : Date.now(),
	};
	writeFileSync(tmpPath, JSON.stringify(next, null, 2), { mode: 0o600 });
	renameSync(tmpPath, filePath);
}

export function readActiveSessionPointer(): ActiveSessionPointer | null {
	try {
		const filePath = resolveActiveSessionPointerPath();
		if (!existsSync(filePath)) return null;
		const parsed = JSON.parse(readFileSync(filePath, "utf8")) as Partial<ActiveSessionPointer>;
		const conversationId =
			typeof parsed.conversationId === "string" ? parsed.conversationId.trim() : "";
		const cwd = typeof parsed.cwd === "string" ? parsed.cwd.trim() : "";
		if (!conversationId || !cwd) return null;
		return {
			conversationId,
			cwd,
			...(Array.isArray(parsed.workspacePaths)
				? {
						workspacePaths: parsed.workspacePaths.filter(
							(p): p is string => typeof p === "string" && p.trim().length > 0,
						),
					}
				: {}),
			...(typeof parsed.transcriptPath === "string" && parsed.transcriptPath.trim()
				? { transcriptPath: parsed.transcriptPath.trim() }
				: {}),
			...(typeof parsed.artifactDirectoryPath === "string" && parsed.artifactDirectoryPath.trim()
				? { artifactDirectoryPath: parsed.artifactDirectoryPath.trim() }
				: {}),
			updatedAt:
				typeof parsed.updatedAt === "number" && Number.isFinite(parsed.updatedAt)
					? parsed.updatedAt
					: Date.now(),
		};
	} catch {
		return null;
	}
}

export function createEmptyHookState(
	conversationId: string,
	projectIdentity: string,
	projectDir: string,
): AntigravityHookState {
	return {
		version: 1,
		conversationId,
		projectIdentity,
		projectDir,
		m0Injected: false,
		maxMemoryId: 0,
		maxMemoryMutationId: 0,
		injectedMemoryIds: [],
		lastCompartmentSeq: 0,
		surfacedNoteIds: [],
		lastIndexedStepIndex: -1,
		lastHistorianStepIndex: -1,
		lastHistorianSpawnAt: 0,
		updatedAt: Date.now(),
	};
}

export function resolveHookStatePath(
	conversationId: string,
	artifactDirectoryPath?: string,
): string {
	if (artifactDirectoryPath?.trim()) {
		return join(artifactDirectoryPath.trim(), "scratch", ".mc_hook_state.json");
	}
	const safeId = conversationId.replace(/[^a-zA-Z0-9._-]/g, "-") || "unknown";
	return join(getMagicContextTempDir("antigravity"), "hook-state", `${safeId}.json`);
}

export function loadHookState(
	conversationId: string,
	projectIdentity: string,
	projectDir: string,
	artifactDirectoryPath?: string,
): AntigravityHookState {
	const filePath = resolveHookStatePath(conversationId, artifactDirectoryPath);
	try {
		if (!existsSync(filePath)) {
			return createEmptyHookState(conversationId, projectIdentity, projectDir);
		}
		const parsed = JSON.parse(readFileSync(filePath, "utf8")) as Partial<AntigravityHookState>;
		if (parsed.version !== 1 || parsed.conversationId !== conversationId) {
			return createEmptyHookState(conversationId, projectIdentity, projectDir);
		}
		return {
			version: 1,
			conversationId,
			projectIdentity:
				typeof parsed.projectIdentity === "string" && parsed.projectIdentity
					? parsed.projectIdentity
					: projectIdentity,
			projectDir:
				typeof parsed.projectDir === "string" && parsed.projectDir ? parsed.projectDir : projectDir,
			m0Injected: Boolean(parsed.m0Injected),
			maxMemoryId: Number.isFinite(parsed.maxMemoryId) ? Number(parsed.maxMemoryId) : 0,
			maxMemoryMutationId: Number.isFinite(parsed.maxMemoryMutationId)
				? Number(parsed.maxMemoryMutationId)
				: 0,
			injectedMemoryIds: Array.isArray(parsed.injectedMemoryIds)
				? parsed.injectedMemoryIds.filter((n): n is number => typeof n === "number")
				: [],
			lastCompartmentSeq: Number.isFinite(parsed.lastCompartmentSeq)
				? Number(parsed.lastCompartmentSeq)
				: 0,
			surfacedNoteIds: Array.isArray(parsed.surfacedNoteIds)
				? parsed.surfacedNoteIds.filter((n): n is number => typeof n === "number")
				: [],
			lastIndexedStepIndex: Number.isFinite(parsed.lastIndexedStepIndex)
				? Number(parsed.lastIndexedStepIndex)
				: -1,
			lastHistorianStepIndex: Number.isFinite(parsed.lastHistorianStepIndex)
				? Number(parsed.lastHistorianStepIndex)
				: -1,
			lastHistorianSpawnAt: Number.isFinite(parsed.lastHistorianSpawnAt)
				? Number(parsed.lastHistorianSpawnAt)
				: 0,
			updatedAt: Number.isFinite(parsed.updatedAt) ? Number(parsed.updatedAt) : Date.now(),
		};
	} catch {
		return createEmptyHookState(conversationId, projectIdentity, projectDir);
	}
}

export function saveHookState(state: AntigravityHookState, artifactDirectoryPath?: string): void {
	const filePath = resolveHookStatePath(state.conversationId, artifactDirectoryPath);
	const dir = dirname(filePath);
	mkdirSync(dir, { recursive: true, mode: 0o700 });
	const tmpPath = `${filePath}.${process.pid}.tmp`;
	const next: AntigravityHookState = { ...state, updatedAt: Date.now() };
	writeFileSync(tmpPath, JSON.stringify(next, null, 2), { mode: 0o600 });
	renameSync(tmpPath, filePath);
}
