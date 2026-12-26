import { statSync } from "node:fs";
import {
	cortexKitProjectConfigBasePath,
	cortexKitUserConfigBasePath,
} from "@magic-context/core/config/migrate-config-location";
import {
	type EmbeddingFeatures,
	registerProjectEmbedding,
	registerProjectShadowEmbedding,
	unregisterProjectEmbedding,
	unregisterProjectShadowEmbedding,
} from "@magic-context/core/features/magic-context/memory/embedding";
import { preflightLocalEmbeddingPooling } from "@magic-context/core/features/magic-context/memory/local-embedding-pooling";
import { resolveProjectIdentityForSession } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	awaitEmbeddingProviderDisposals,
	drainProjectEmbeddingIdentityMaintenance,
} from "@magic-context/core/features/magic-context/project-embedding-registry";
import type { ContextDatabase } from "@magic-context/core/features/magic-context/storage";
import {
	handleUntrustedLoad,
	isConfigLoadUntrusted,
} from "@magic-context/core/plugin/embedding-bootstrap-helpers";
import { resolveEmbeddingRouting } from "@magic-context/core/plugin/embedding-routing";
import { log } from "@magic-context/core/shared/logger";

import { loadPiConfigDetailed } from "./config";

interface RegistrationFingerprint {
	paths: string[];
	fingerprint: string;
	/** When the model has to be looked up again, for one that a local engine offers. */
	expiresAt: number;
}

/**
 * CortexKit's engine can refuse the model that it offered, or offer another
 * one after an update, and nothing tells us. OpenCode asks as often: with each
 * round of its background timer.
 */
const ENGINE_MODEL_LIFETIME_MS = 15 * 60 * 1000;

const registrationFingerprintsByDatabase = new WeakMap<
	object,
	Map<string, RegistrationFingerprint>
>();
const registeredIdentitiesByDatabase = new WeakMap<object, Set<string>>();

function configCandidatePaths(
	directory: string,
	loadedPaths: readonly string[],
): string[] {
	const projectBase = cortexKitProjectConfigBasePath(directory);
	const userBase = cortexKitUserConfigBasePath();
	return [
		`${projectBase}.jsonc`,
		`${projectBase}.json`,
		`${userBase}.jsonc`,
		`${userBase}.json`,
		...loadedPaths,
	].filter((path, index, paths) => paths.indexOf(path) === index);
}

function configFingerprint(paths: readonly string[]): string {
	return paths
		.map((path) => {
			try {
				const stat = statSync(path);
				return `${path}:${stat.size}:${stat.mtimeMs}`;
			} catch {
				return `${path}:missing`;
			}
		})
		.join("|");
}

/**
 * Unregister every project this database registered and dispose their
 * providers. The registry is cleared at once; the returned promise settles when
 * the providers are disposed, which for a local model means its worker thread
 * has finished any running inference and exited.
 */
export function unregisterPiProjectEmbeddings(
	db: ContextDatabase,
): Promise<void> {
	const disposals = [...(registeredIdentitiesByDatabase.get(db) ?? [])].map(
		(identity) => unregisterProjectEmbedding(identity),
	);
	registeredIdentitiesByDatabase.delete(db);
	registrationFingerprintsByDatabase.get(db)?.clear();
	return Promise.all(disposals).then(() => {});
}

/**
 * Unregister this database's projects and wait until every embedding provider
 * disposal has settled, including providers that a configuration change or
 * observation mode retired earlier and that no registration reaches any more.
 */
export function shutdownPiProjectEmbeddings(
	db: ContextDatabase,
): Promise<void> {
	return Promise.all([
		unregisterPiProjectEmbeddings(db),
		awaitEmbeddingProviderDisposals(),
	]).then(() => {});
}

export async function ensureProjectRegisteredFromPiDirectory(
	directory: string,
	db: ContextDatabase,
	options: { preflightLocalPooling?: boolean } = {},
): Promise<void> {
	const detailed = loadPiConfigDetailed({ cwd: directory });
	const projectIdentity = resolveProjectIdentityForSession(
		directory,
		detailed.config.allow_home_project,
	);
	if (!projectIdentity) return;
	let registrationFingerprints = registrationFingerprintsByDatabase.get(db);
	if (!registrationFingerprints) {
		registrationFingerprints = new Map();
		registrationFingerprintsByDatabase.set(db, registrationFingerprints);
	}
	const cached = registrationFingerprints.get(projectIdentity);
	// Pooling metadata can become available without a configuration change.
	if (
		!options.preflightLocalPooling &&
		cached &&
		Date.now() < cached.expiresAt &&
		configFingerprint(cached.paths) === cached.fingerprint
	) {
		// Config caching must not cache away resumable database maintenance.
		await drainProjectEmbeddingIdentityMaintenance(db, projectIdentity);
		return;
	}

	if (isConfigLoadUntrusted(detailed)) {
		handleUntrustedLoad(db, projectIdentity, directory, detailed);
		return;
	}

	const routing = await resolveEmbeddingRouting({
		config: detailed.config,
		projectRoot: directory,
		session: `bootstrap:${projectIdentity}`,
	});
	for (const warning of routing.warnings) {
		log(`[magic-context] ${warning}`);
	}

	const features: EmbeddingFeatures = {
		memoryEnabled: detailed.config.memory.enabled,
		gitCommitEnabled: detailed.config.memory.git_commit_indexing.enabled,
	};
	if (options.preflightLocalPooling && routing.primary.provider === "local") {
		await preflightLocalEmbeddingPooling(
			routing.primary.model ?? "Xenova/all-MiniLM-L6-v2",
		);
	}
	let registered = registeredIdentitiesByDatabase.get(db);
	if (!registered) {
		registered = new Set();
		registeredIdentitiesByDatabase.set(db, registered);
	}
	registered.add(projectIdentity);
	registerProjectEmbedding(
		db,
		projectIdentity,
		routing.primary,
		features,
		directory,
	);
	if (routing.shadow) {
		registerProjectShadowEmbedding(
			db,
			projectIdentity,
			routing.shadow,
			directory,
		);
	} else {
		unregisterProjectShadowEmbedding(projectIdentity);
	}
	// Only what the daemon answers can change without a configuration change.
	const configuredProvider = detailed.config.embedding.provider;
	const canDiscover =
		Boolean(detailed.config.subc) &&
		(configuredProvider === "synapse"
			? Boolean(detailed.config.embedding.fallback_provider)
			: configuredProvider !== "off" &&
				detailed.config.shadow_embedding?.enabled === true);
	const discoveryFailed =
		canDiscover &&
		(configuredProvider === "synapse"
			? routing.primary.provider !== "synapse"
			: routing.shadow === null);
	if (!discoveryFailed) {
		const fingerprintPaths = configCandidatePaths(
			directory,
			detailed.loadedFromPaths,
		);
		registrationFingerprints.set(projectIdentity, {
			paths: fingerprintPaths,
			fingerprint: configFingerprint(fingerprintPaths),
			expiresAt: canDiscover
				? Date.now() + ENGINE_MODEL_LIFETIME_MS
				: Number.POSITIVE_INFINITY,
		});
	} else {
		registrationFingerprints.delete(projectIdentity);
	}
}
