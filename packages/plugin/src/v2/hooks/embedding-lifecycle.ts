import { retainProjectEmbedding } from "../../features/magic-context/project-embedding-registry";
import { ensureProjectRegisteredFromOpenCodeDirectory } from "../../plugin/embedding-bootstrap";
import type { Database } from "../../shared/sqlite";

/** Retain each project's embeddings once per context and release them when the context is disposed. */
export function createV2EmbeddingScope(initialProject?: string) {
    const releases = new Map<string, () => void>();
    const pending = new Set<Promise<void>>();
    const registrationStop = new AbortController();
    let disposed = false;
    let disposal: Promise<void> | undefined;
    const claim = (project: string) => {
        if (!releases.has(project)) releases.set(project, retainProjectEmbedding(project));
    };
    if (initialProject) claim(initialProject);
    return {
        ensureRegistered(
            directory: string,
            db: Database,
            options?: { preflightLocalPooling?: boolean },
        ): Promise<void> {
            if (disposed) return Promise.resolve();
            const registration = ensureProjectRegisteredFromOpenCodeDirectory(directory, db, {
                ...options,
                onRegistered: claim,
                signal: registrationStop.signal,
            });
            pending.add(registration);
            return registration.finally(() => pending.delete(registration));
        },
        dispose(): Promise<void> {
            disposed = true;
            registrationStop.abort();
            disposal ??= (async () => {
                // Keep ownership until any pending registration has stopped.
                await Promise.allSettled([...pending]);
                for (const release of releases.values()) release();
                releases.clear();
            })();
            return disposal;
        },
    };
}
