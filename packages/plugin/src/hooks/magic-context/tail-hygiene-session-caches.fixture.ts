import { sharedLkgEntryDigests } from "./lkg-slot";
import {
    clearTailHygieneSnapshot,
    getTailHygieneSnapshotBytesForTest,
    refreshTailHygieneBaseline,
} from "./tail-hygiene-walk";

export function seedSessionCaches(sessionId: string, opencode2 = false): void {
    const messages = [
        { info: { id: "user", role: "user" }, parts: [{ type: "text", text: "hello" }] },
    ];
    refreshTailHygieneBaseline({
        sessionId,
        opencode2,
        messages,
        tags: [],
        protectedTagNumbers: new Set(),
        cacheBusting: false,
    });
    sharedLkgEntryDigests.digests(sessionId, messages);
}

export function sessionCacheBytes(sessionId: string): { tail: number; digests: number } {
    return {
        tail: getTailHygieneSnapshotBytesForTest(sessionId),
        digests:
            sharedLkgEntryDigests
                .stats()
                .sessions.find((session) => session.sessionId === sessionId)?.bytes ?? 0,
    };
}

export function clearSeededSessionCaches(sessionId: string): void {
    clearTailHygieneSnapshot(sessionId);
    sharedLkgEntryDigests.forget(sessionId);
}
