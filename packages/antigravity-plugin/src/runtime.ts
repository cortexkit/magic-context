/**
 * Shared runtime bootstrap for the Antigravity Magic Context plugin.
 *
 * Sets the harness to `"antigravity"`, loads the shared CortexKit config
 * (`~/.config/cortexkit/magic-context.jsonc` + `<project>/.cortexkit/magic-context.jsonc`),
 * opens the shared SQLite database (`~/.local/share/cortexkit/magic-context/context.db`),
 * resolves stable project identities, and registers project embeddings.
 */

import { statSync } from "node:fs";
import {
	type LoadResultDetailed,
	loadPluginConfigDetailed,
	type MagicContextPluginConfig,
} from "@magic-context/core/config";
import {
	cortexKitProjectConfigBasePath,
	cortexKitUserConfigBasePath,
} from "@magic-context/core/config/migrate-config-location";
import {
	type EmbeddingFeatures,
	registerProjectEmbedding,
	unregisterProjectEmbedding,
} from "@magic-context/core/features/magic-context/memory/embedding";
import {
	resolveProjectIdentityForSession,
	setHomeProjectPermission,
} from "@magic-context/core/features/magic-context/memory/project-identity";
import { awaitEmbeddingProviderDisposals } from "@magic-context/core/features/magic-context/project-embedding-registry";
import { recordSessionProjectIdentity } from "@magic-context/core/features/magic-context/session-project-storage";
import {
	closeDatabase,
	openDatabaseAsync,
} from "@magic-context/core/features/magic-context/storage-db";
import { resolveEmbeddingRouting } from "@magic-context/core/plugin/embedding-routing";
import { setHarness } from "@magic-context/core/shared/harness";
import { recordHostSqliteRuntime } from "@magic-context/core/shared/host-sqlite-runtime";
import { flushLogger, log } from "@magic-context/core/shared/logger";
import type { Database } from "@magic-context/core/shared/sqlite";

export interface AntigravityRuntime {
	db: Database;
	config: MagicContextPluginConfig;
	detailedConfig: LoadResultDetailed;
	projectDir: string;
	projectIdentity: string | undefined;
}

const registeredEmbeddings = new Map<string, string>();

let harnessInitialized = false;

export function ensureAntigravityHarness(): void {
	if (harnessInitialized) return;
	setHarness("antigravity");
	harnessInitialized = true;
}

function fingerprintPaths(paths: readonly string[]): string {
	return paths
		.map((p) => {
			try {
				const st = statSync(p);
				return `${p}:${st.size}:${st.mtimeMs}`;
			} catch {
				return `${p}:missing`;
			}
		})
		.join("|");
}

function candidateConfigPaths(projectDir: string): string[] {
	const projectBase = cortexKitProjectConfigBasePath(projectDir);
	const userBase = cortexKitUserConfigBasePath();
	return [`${projectBase}.jsonc`, `${projectBase}.json`, `${userBase}.jsonc`, `${userBase}.json`];
}

export async function ensureAntigravityEmbeddingsRegistered(
	db: Database,
	projectDir: string,
	projectIdentity: string,
	detailed: LoadResultDetailed,
): Promise<void> {
	const fp = fingerprintPaths(candidateConfigPaths(projectDir));
	if (registeredEmbeddings.get(projectIdentity) === fp) return;

	try {
		const routing = await resolveEmbeddingRouting({
			config: detailed.config,
			projectRoot: projectDir,
			session: `antigravity:${projectIdentity}`,
		});
		const features: EmbeddingFeatures = {
			memoryEnabled: detailed.config.memory.enabled,
			gitCommitEnabled: detailed.config.memory.git_commit_indexing.enabled,
		};
		registerProjectEmbedding(db, projectIdentity, routing.primary, features, projectDir);
		registeredEmbeddings.set(projectIdentity, fp);
	} catch (error) {
		log("[magic-context][antigravity] embedding registration failed", error);
	}
}

export async function bootAntigravityRuntime(options: {
	projectDir: string;
	sessionId?: string;
	registerEmbeddings?: boolean;
	dbPath?: string;
}): Promise<AntigravityRuntime | null> {
	ensureAntigravityHarness();
	const projectDir = options.projectDir || process.cwd();
	const detailed = loadPluginConfigDetailed(projectDir, true);
	setHomeProjectPermission(detailed.config.allow_home_project);

	const db = await openDatabaseAsync(options.dbPath ? { dbPath: options.dbPath } : undefined);
	if (!db) {
		log("[magic-context][antigravity] failed to open shared SQLite database");
		return null;
	}
	recordHostSqliteRuntime(db, "antigravity");

	const projectIdentity = resolveProjectIdentityForSession(
		projectDir,
		detailed.config.allow_home_project,
	);

	if (options.sessionId && projectIdentity) {
		try {
			recordSessionProjectIdentity(db, options.sessionId, projectIdentity);
		} catch (error) {
			log("[magic-context][antigravity] failed to record session project identity", error);
		}
	}

	if (options.registerEmbeddings && projectIdentity) {
		await ensureAntigravityEmbeddingsRegistered(db, projectDir, projectIdentity, detailed);
	}

	return {
		db,
		config: detailed.config,
		detailedConfig: detailed,
		projectDir,
		projectIdentity,
	};
}

export async function shutdownAntigravityRuntime(
	options: { closeDb?: boolean } = {},
): Promise<void> {
	const keys = [...registeredEmbeddings.keys()];
	registeredEmbeddings.clear();
	await Promise.all(keys.map((id) => unregisterProjectEmbedding(id)));
	await awaitEmbeddingProviderDisposals();
	if (options.closeDb) {
		await closeDatabase();
	}
	flushLogger();
}
