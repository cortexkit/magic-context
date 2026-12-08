import type { RequestToolsFingerprint } from "../../features/magic-context/request-tool-definitions";
import { BoundedSessionMap } from "../../shared/bounded-session-map";

/**
 * Input-cap view of the request tools last served in a session.
 *
 * The signed-thinking release ledger in request-tools-release.ts is bounded to
 * eight models because each record protects signed thinking on a prefix-bound
 * model. Sharing that ledger would let ordinary models evict a prefix-bound
 * model's record, so the input cap keeps its own session-scoped view here.
 *
 * The view is in memory: the cache reading it guards is process-local too, and
 * a restart starts cold anyway. A missing record, a model switch, or an
 * unprovable tool identity is treated as cold; never warm.
 */
interface ServedRequestTools {
    modelKey: string;
    fingerprint: RequestToolsFingerprint;
}

const lastServed = new BoundedSessionMap<ServedRequestTools>(1_000);

export function inputCapRequestToolsChanged(
    sessionId: string,
    modelKey: string,
    fingerprint: RequestToolsFingerprint,
): boolean {
    const previous = lastServed.get(sessionId);
    if (previous === undefined) return true;
    if (previous.modelKey !== modelKey) return true;
    return !sameFingerprint(previous.fingerprint, fingerprint);
}

export function recordInputCapRequestTools(
    sessionId: string,
    modelKey: string,
    fingerprint: RequestToolsFingerprint,
): void {
    lastServed.set(sessionId, { modelKey, fingerprint });
}

function sameFingerprint(a: RequestToolsFingerprint, b: RequestToolsFingerprint): boolean {
    return a.names === b.names && a.descriptions === b.descriptions && a.schemas === b.schemas;
}
