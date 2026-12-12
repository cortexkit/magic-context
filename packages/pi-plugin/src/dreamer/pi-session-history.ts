import type { Dirent, Stats } from "node:fs";
import { readdir, readFile, stat } from "node:fs/promises";
import { homedir } from "node:os";
import { basename, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { getHarness } from "@magic-context/core/shared/harness";
import { log } from "@magic-context/core/shared/logger";
import {
	asyncSessionEntries,
	asyncSessionHeaders,
} from "./bounded-session-reader";
import {
	type PiSessionApi,
	resolvePiCodingAgentModule,
} from "./pi-session-api";

const SESSION_FOLDER = "sessions";
const reportedMissingSessionDirs = new Set<string>();

function normalizePiPath(input: string): string {
	if (
		process.platform === "win32" &&
		!input.startsWith("//") &&
		!input.includes("\\")
	) {
		const drive = /^\/(?:mnt\/|cygdrive\/)?([a-z])(?:\/(.*))?$/i.exec(input);
		if (drive)
			return `${drive[1].toUpperCase()}:\\${drive[2]?.replaceAll("/", "\\") ?? ""}`;
	}
	if (input === "~") return homedir();
	if (
		input.startsWith("~/") ||
		(process.platform === "win32" && input.startsWith("~\\"))
	) {
		return join(homedir(), input.slice(2));
	}
	return input.startsWith("file://") ? fileURLToPath(input) : input;
}

function fileHistoryDirectory(sdkError: unknown): string {
	// This is the running host's history, not subagent settings. A Pi child can
	// intentionally ignore the parent's agent override; in-host discovery cannot.
	// Oh My Pi is left on the SDK alone: it keeps sessions per profile under its
	// data folder, and a file listing here was not proven to match its SDK's.
	if (getHarness() !== "pi") throw sdkError;
	const override = process.env.PI_CODING_AGENT_DIR;
	return join(
		override ? normalizePiPath(override) : join(homedir(), ".pi", "agent"),
		SESSION_FOLDER,
	);
}

async function readHistoryRoot(directory: string): Promise<Dirent[]> {
	try {
		return await readdir(directory, { withFileTypes: true });
	} catch (error) {
		const code = (error as NodeJS.ErrnoException).code ?? "UNKNOWN";
		if (code === "ENOENT") {
			log(
				"[pi-session-history] Pi history folder 'sessions' does not exist; no sessions found",
			);
			return [];
		}
		const failure = new Error(
			`Could not read Pi history folder 'sessions' (${code})`,
		);
		log("[pi-session-history] Could not read Pi history folder 'sessions'", {
			code,
		});
		throw failure;
	}
}

async function* sessionCandidates(directory: string, nested: boolean) {
	const children = await readHistoryRoot(directory);
	if (!nested) {
		for (const entry of children) {
			if (entry.name.endsWith(".jsonl")) yield join(directory, entry.name);
		}
		return;
	}
	// Pi's no-argument listing only searches the immediate project folders.
	for (const entry of children) {
		if (!entry.isDirectory() && !entry.isSymbolicLink()) continue;
		const projectDir = join(directory, entry.name);
		let names: string[];
		try {
			names = await readdir(projectDir);
		} catch {
			// A stale symlink or project folder that went away is not a session.
			continue;
		}
		for (const name of names) {
			if (name.endsWith(".jsonl")) yield join(projectDir, name);
		}
	}
}

type SessionHeader = Record<string, unknown> & { path: string; cwd: string };

function messageActivityTime(entry: Record<string, unknown>): number {
	if (entry.type !== "message") return 0;
	const message = entry.message;
	if (
		!message ||
		typeof message !== "object" ||
		!("content" in message) ||
		!("role" in message) ||
		(message.role !== "user" && message.role !== "assistant")
	)
		return 0;
	if ("timestamp" in message && typeof message.timestamp === "number")
		return message.timestamp;
	return typeof entry.timestamp === "string"
		? Date.parse(entry.timestamp) || 0
		: 0;
}

async function* fileSessionHeaders(
	directory: string,
	nested: boolean,
	includeActivity: boolean,
) {
	for await (const path of sessionCandidates(directory, nested)) {
		try {
			const stats = await stat(path);
			if (!stats.isFile()) continue;
			let header: SessionHeader | undefined;
			let activity = 0;
			for await (const raw of asyncSessionEntries(path)) {
				if (!raw) continue;
				const entry = raw as Record<string, unknown>;
				if (!header) {
					if (entry.type !== "session") break;
					header = {
						...entry,
						path,
						cwd: typeof entry.cwd === "string" ? entry.cwd : "",
					};
					if (!includeActivity) break;
				} else {
					activity = Math.max(activity, messageActivityTime(entry));
				}
			}
			if (header) yield { header, activity, stats };
		} catch {
			// Like the SDK, skip individual files that disappear or cannot be read.
		}
	}
}

/** Use the host's decision if known (null means native storage). */
export async function* piSessionHeaders(sessionDir?: string | null) {
	const explicitDir =
		sessionDir === undefined && getHarness() === "pi"
			? process.env.PI_CODING_AGENT_SESSION_DIR
			: sessionDir;
	if (explicitDir) {
		const directory = resolve(normalizePiPath(explicitDir));
		yield* asyncSessionHeaders(directory, false, (error) => {
			if (
				(error as NodeJS.ErrnoException).code === "ENOENT" &&
				!reportedMissingSessionDirs.has(directory)
			) {
				reportedMissingSessionDirs.add(directory);
				log(
					"[pi-session-history] The explicit Pi session directory does not exist; no sessions found",
				);
			}
		});
		return;
	}

	// Keep bounded header discovery for native storage even when the SDK resolves.
	let sdk: { getAgentDir?: () => string };
	try {
		sdk = (await resolvePiCodingAgentModule()) as typeof sdk;
	} catch (error) {
		for await (const { header } of fileSessionHeaders(
			fileHistoryDirectory(error),
			true,
			false,
		))
			yield header;
		return;
	}
	if (sdk.getAgentDir)
		yield* asyncSessionHeaders(join(sdk.getAgentDir(), SESSION_FOLDER), true);
}

function modifiedTime(
	header: SessionHeader,
	activity: number,
	stats: Stats,
): number {
	if (activity > 0) return activity;
	const created =
		typeof header.timestamp === "string" ? Date.parse(header.timestamp) : NaN;
	return Number.isNaN(created) ? stats.mtimeMs : created;
}

export function createFilePiSessionApi(sdkError: unknown): PiSessionApi {
	const historyRoot = fileHistoryDirectory(sdkError);
	return {
		async listSessions(sessionDir) {
			const sessions = [];
			for await (const { header, activity, stats } of fileSessionHeaders(
				sessionDir ? normalizePiPath(sessionDir) : historyRoot,
				!sessionDir,
				true,
			)) {
				sessions.push({
					...header,
					path: header.path,
					modified: modifiedTime(header, activity, stats),
					mtimeMs: stats.mtimeMs,
				});
			}
			// SDK listings use the last user/assistant activity, not the file mtime.
			// When activity ties, newer Pi versions keep the mtime/filename candidate order.
			return sessions.sort(
				(a, b) =>
					b.modified - a.modified ||
					b.mtimeMs - a.mtimeMs ||
					basename(b.path).localeCompare(basename(a.path)),
			);
		},
		async loadEntriesFromFile(path) {
			const entries: unknown[] = [];
			// This API returns full entries like Pi's parser. History scans above use
			// the bounded reader and never retain all of a transcript in memory.
			for (const line of (await readFile(path, "utf8")).trim().split("\n")) {
				try {
					entries.push(JSON.parse(line));
				} catch {
					// Pi also skips malformed and blank lines.
				}
			}
			return entries;
		},
	};
}
