import type { MessagePort } from "node:worker_threads";
import { setHarness } from "../../shared/harness";
import { Database } from "../../shared/sqlite";
import { configureContextDatabasePragmas } from "../../shared/sqlite-context-pragmas";
import { exitOnWorkerClose, isWorkerCloseMessage } from "../../shared/worker-shutdown";
import type { V2StoreReaderPool } from "../../v2/store-reader";
import type { ChunkEmbeddingWorkerRequest } from "./chunk-embedding-writer";
import { tryInstallChunkScopeRepairTriggers } from "./chunk-scope-repair-revision";
import {
    countUnembeddedSessionCompartments,
    loadUnembeddedSessionChunkCandidates,
    recordChunkEmbedBackoff,
    replaceCompartmentChunkEmbeddings,
} from "./compartment-chunk-embedding";
import {
    acquireGitSweepLease,
    releaseGitSweepLease,
    renewGitSweepLease,
} from "./git-commits/sweep-coordinator";
import type {
    ReconcilePageInput,
    ReconcilePageObserver,
    SweepPageInput,
    UndoneRemovalInput,
} from "./message-index-reconcile-worker";
import { recordSessionProjectIdentity } from "./session-project-storage";
import { enforceSchemaFence, LATEST_SUPPORTED_VERSION } from "./storage-db";

export interface WriterJob {
    path: string;
    harness: Parameters<typeof setHarness>[0];
    timeout: number;
    job?: string;
}

type WriterRequest =
    | ChunkEmbeddingWorkerRequest
    | { kind: "reconcile"; input: ReconcilePageInput }
    | { kind: "remove-undone"; input: UndoneRemovalInput }
    | { kind: "sweep"; input: SweepPageInput };

export function runChunkEmbeddingWriter(
    workerData: WriterJob,
    port: MessagePort,
    observe?: (input: ReconcilePageInput) => ReconcilePageObserver,
): void {
    setHarness(workerData.harness);
    const db = new Database(workerData.path);
    if (!enforceSchemaFence(db, workerData.path, LATEST_SUPPORTED_VERSION)) {
        db.close();
        throw new Error("chunk embedding writer rejected an unsupported store schema");
    }
    // A SQLite wait would hold the permit and block a foreground pass.
    const timeout =
        workerData.job === "fts-reconciliation" ? 0 : Math.max(0, Math.floor(workerData.timeout));
    db.exec(`PRAGMA busy_timeout=${timeout}; PRAGMA foreign_keys=ON`);
    configureContextDatabasePragmas(db);
    if (!workerData.job) tryInstallChunkScopeRepairTriggers(db);
    // Close this writable connection before the thread ends; see worker-shutdown.ts.
    let readers: V2StoreReaderPool | undefined;
    let activeReconcile: Int32Array<SharedArrayBuffer> | undefined;
    let closing = false;
    const finishClose = () => {
        readers?.close();
        db.close();
    };
    const { closePort } = exitOnWorkerClose(port, finishClose, false, false);
    const close = () => {
        try {
            finishClose();
        } finally {
            closePort();
        }
    };
    port.on("message", async (input: WriterRequest) => {
        if (isWorkerCloseMessage(input)) {
            if (closing) return;
            closing = true;
            if (activeReconcile) Atomics.store(activeReconcile, 0, 1);
            else close();
            return;
        }
        if (closing) return;
        try {
            let value: unknown;
            switch (input.kind) {
                case "reconcile": {
                    activeReconcile = new Int32Array(input.input.cancelled);
                    const { createReconciliationReaderPool, reconcileFtsPage } = await import(
                        "./message-index-reconcile-worker"
                    );
                    readers ??= createReconciliationReaderPool();
                    value = await reconcileFtsPage(
                        db,
                        input.input,
                        observe?.(input.input),
                        readers,
                    );
                    break;
                }
                case "remove-undone": {
                    activeReconcile = new Int32Array(input.input.cancelled);
                    const { removeUndoneFtsRows } = await import(
                        "./message-index-reconcile-worker"
                    );
                    value = await removeUndoneFtsRows(db, input.input);
                    break;
                }
                case "sweep": {
                    activeReconcile = new Int32Array(input.input.cancelled);
                    const { createReconciliationReaderPool, sweepFtsPage } = await import(
                        "./message-index-reconcile-worker"
                    );
                    readers ??= createReconciliationReaderPool();
                    value = await sweepFtsPage(db, input.input, readers);
                    break;
                }
                case "replace":
                    replaceCompartmentChunkEmbeddings(db, input.rows, input.sourceKey);
                    break;
                case "project":
                    recordSessionProjectIdentity(db, input.session, input.project);
                    break;
                case "count":
                    value = countUnembeddedSessionCompartments(
                        db,
                        input.project,
                        input.session,
                        input.model,
                        input.tokens,
                    );
                    break;
                case "candidates":
                    value = loadUnembeddedSessionChunkCandidates(
                        db,
                        input.project,
                        input.session,
                        input.model,
                        input.limit,
                        input.excluded,
                        input.tokens,
                        true,
                    );
                    break;
                case "backoff":
                    recordChunkEmbedBackoff(db, input.candidate, input.project, input.model);
                    break;
                case "acquire":
                    value = acquireGitSweepLease(db, input.project, input.holder, {
                        ignoreCooldown: true,
                    });
                    break;
                case "renew":
                    value = renewGitSweepLease(db, input.project, input.holder);
                    break;
                case "release":
                    releaseGitSweepLease(db, input.project, input.holder);
                    break;
            }
            port.postMessage({ value });
        } catch (error) {
            port.postMessage({ error: error instanceof Error ? error.message : String(error) });
        } finally {
            if (
                input.kind === "reconcile" ||
                input.kind === "remove-undone" ||
                input.kind === "sweep"
            ) {
                activeReconcile = undefined;
                if (closing) close();
            }
        }
    });
}
