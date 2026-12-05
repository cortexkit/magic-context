import { sessionLog } from "../../shared/logger";
import {
    type Database,
    isTransientSqliteError,
    withoutSqliteTransformPass,
} from "../../shared/sqlite";
import { saveLkgSlotToDb } from "./lkg-persist";
import {
    getInMemorySlot,
    getInMemorySlotIdentity,
    holdLkgCaptureGeneration,
    type LkgSlot,
} from "./lkg-slot";

type Fence = NonNullable<Parameters<typeof saveLkgSlotToDb>[4]>;
type Publication = { fence: Fence; handledByDispose: boolean };
type Queued = { slot: LkgSlot; publication: Publication; isCurrent: () => boolean };

export function createDeferredLkgPublication(
    db: Database,
    loadedSessions: ReadonlySet<string>,
    trackForDispose: boolean | undefined,
    compactionOff: boolean | undefined,
) {
    const publications = trackForDispose ? new WeakMap<object, Publication>() : undefined;
    // Keep the callback's copy until it finishes so eviction doesn't prevent disposal from saving it.
    const queued = trackForDispose ? new Map<string, Queued>() : undefined;
    let disposed = false;

    function schedule(sessionId: string, capturedSlot: LkgSlot, identity: object, fence: Fence) {
        const publication = { fence, handledByDispose: false };
        const generation = holdLkgCaptureGeneration(sessionId);
        publications?.set(identity, publication);
        queued?.set(sessionId, {
            slot: capturedSlot,
            publication,
            isCurrent: generation.isCurrent,
        });
        const release = () => {
            generation.release();
            if (queued?.get(sessionId)?.publication === publication) queued.delete(sessionId);
        };
        // Even a brief wait for SQLite must not delay the request.
        try {
            withoutSqliteTransformPass(() =>
                setImmediate(function saveDeferredLastGood() {
                    try {
                        if (!generation.isCurrent() || publication.handledByDispose) return;
                        if (fence.requiredRevision) {
                            const latest = getInMemorySlot(sessionId);
                            if (
                                !latest ||
                                latest.capturedAt !== capturedSlot.capturedAt ||
                                latest.jsonPrefix !== capturedSlot.jsonPrefix ||
                                latest.lastInputMessageId !== capturedSlot.lastInputMessageId ||
                                latest.modelKey !== capturedSlot.modelKey ||
                                latest.providerKey !== capturedSlot.providerKey
                            )
                                return;
                        }
                        if (saveLkgSlotToDb(db, sessionId, capturedSlot, undefined, fence))
                            publications?.delete(identity);
                    } catch (error) {
                        sessionLog(
                            sessionId,
                            "Last-good deferred publication remains uncertified:",
                            error,
                        );
                    } finally {
                        release();
                    }
                }),
            );
        } catch (error) {
            release();
            throw error;
        }
    }

    return { schedule, disposeLastGood };

    function disposeLastGood(): void {
        if (!publications || disposed) return;
        disposed = true;
        const captures: { sessionId: string; slot: LkgSlot; publication: Publication }[] = [];
        for (const sessionId of loadedSessions) {
            const pending = queued?.get(sessionId);
            if (pending?.isCurrent()) {
                captures.push({ sessionId, slot: pending.slot, publication: pending.publication });
            } else {
                const identity = getInMemorySlotIdentity(sessionId);
                const publication = identity && publications.get(identity);
                if (!publication) continue;
                const slot = getInMemorySlot(sessionId);
                if (slot) captures.push({ sessionId, slot, publication });
            }
        }
        // A failed deferred save is retried only while its capture remains in memory.
        withoutSqliteTransformPass(() => {
            for (const { sessionId, slot, publication } of captures) {
                publication.handledByDispose = true;
                // A shutdown save cannot clear another writer's served certificate.
                if (!compactionOff && slot.servedCaptureId === undefined) continue;
                try {
                    saveLkgSlotToDb(db, sessionId, slot, undefined, {
                        ...publication.fence,
                        onlyIfNewer: true,
                    });
                } catch (error) {
                    sessionLog(sessionId, "Last-good dispose publication given up:", error);
                    // Stop on SQLite lock contention; other sessions can still save from their queued callbacks.
                    if (isTransientSqliteError(error)) break;
                }
            }
        });
    }
}
