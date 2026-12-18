import {
	backfillSessionActivity,
	observeSessionActivity,
} from "@magic-context/core/features/magic-context/session-activity";
import { runSessionProjectBackfill } from "@magic-context/core/features/magic-context/session-project-backfill";
import type { Database } from "@magic-context/core/shared/sqlite";
import { asyncSessionEntries } from "./bounded-session-reader";
import { loadDefaultPiSessionApi } from "./pi-session-api";

export interface PiListedSessionLike {
	id?: unknown;
	cwd?: unknown;
	path?: unknown;
}

export type PiSessionPathsSource =
	| Map<string, string>
	| (() => Promise<Map<string, string>> | Map<string, string>);

export function observePiMessageActivity(
	db: Database,
	sessionId: string,
	timestamp?: number,
): void {
	observeSessionActivity(db, sessionId, timestamp);
}

export async function latestPiMessageTime(
	path: string,
): Promise<number | undefined> {
	let latest = 0;
	for await (const entry of asyncSessionEntries(path)) {
		const row = entry as { type?: unknown; message?: { timestamp?: unknown } };
		if (row.type === "message" && typeof row.message?.timestamp === "number")
			latest = Math.max(latest, row.message.timestamp);
	}
	return latest || undefined;
}

export async function backfillPiSessionActivity(
	db: Database,
	harness: string,
	pathsOrLoader: PiSessionPathsSource,
): Promise<void> {
	let resolvedPaths: Map<string, string> | undefined;
	let pendingPaths: Promise<Map<string, string>> | undefined;
	const getPaths = async (): Promise<Map<string, string>> => {
		if (resolvedPaths) return resolvedPaths;
		if (typeof pathsOrLoader !== "function") {
			resolvedPaths = pathsOrLoader;
			return resolvedPaths;
		}
		if (!pendingPaths) {
			pendingPaths = Promise.resolve(pathsOrLoader()).then((loaded) => {
				resolvedPaths = loaded;
				return loaded;
			});
		}
		return pendingPaths;
	};
	await backfillSessionActivity(db, harness, async (sessionId) => {
		const path = (await getPaths()).get(sessionId);
		if (!path) return undefined;
		try {
			return await latestPiMessageTime(path);
		} catch {
			// A deleted or unreadable session file has no recoverable entries.
			return undefined;
		}
	});
}

export interface PiStartupSessionBackfillOptions {
	allowHomeProject: boolean;
	listSessions?: () =>
		| Promise<readonly PiListedSessionLike[]>
		| readonly PiListedSessionLike[];
}

export async function runPiStartupSessionBackfills(
	db: Database,
	harness: string,
	options: PiStartupSessionBackfillOptions,
): Promise<void> {
	let listedSessionsPromise:
		| Promise<readonly PiListedSessionLike[]>
		| undefined;
	const getListedSessions = (): Promise<readonly PiListedSessionLike[]> => {
		if (!listedSessionsPromise) {
			listedSessionsPromise = (async () => {
				if (options.listSessions) {
					return await options.listSessions();
				}
				const api = await loadDefaultPiSessionApi();
				return (await api.listSessions()) as readonly PiListedSessionLike[];
			})();
		}
		return listedSessionsPromise;
	};

	let projectSessions:
		| Array<{ sessionId: string; directory: string }>
		| undefined;
	await runSessionProjectBackfill(
		db,
		async (afterSessionId, limit) => {
			if (!projectSessions) {
				const sessionsById = new Map<
					string,
					{ sessionId: string; directory: string }
				>();
				for (const session of await getListedSessions()) {
					const sessionId = typeof session?.id === "string" ? session.id : "";
					const directory = typeof session?.cwd === "string" ? session.cwd : "";
					if (sessionId && (!sessionsById.has(sessionId) || directory)) {
						sessionsById.set(sessionId, { sessionId, directory });
					}
				}
				projectSessions = [...sessionsById.values()];
			}
			const offset =
				afterSessionId === null
					? 0
					: projectSessions.findIndex(
							(session) => session.sessionId === afterSessionId,
						) + 1;
			return projectSessions.slice(offset, offset + limit);
		},
		{ allowHomeProject: options.allowHomeProject },
	);

	await backfillPiSessionActivity(db, harness, async () => {
		const paths = new Map<string, string>();
		for (const session of await getListedSessions()) {
			if (
				typeof session?.id === "string" &&
				typeof session?.path === "string"
			) {
				paths.set(session.id, session.path);
			}
		}
		return paths;
	});
}
