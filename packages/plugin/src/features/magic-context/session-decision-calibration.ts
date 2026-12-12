import { AsyncLocalStorage } from "node:async_hooks";
import {
    calibrationForModelKey,
    type DecisionCalibration,
    resolveDecisionCalibration,
} from "../../hooks/magic-context/decision-calibration";
import { piModelRefToCanonical } from "../../shared/harness-provider-map";
import type { Database } from "../../shared/sqlite";

const CALIBRATION_STATE_KEY = "magicContextTokenizerCalibration";
export const HYGIENE_PROVIDER_UNITS_VERSION = 2;

export interface FrozenSessionDecisionCalibration {
    revision: string;
    providerId: string;
    modelId: string;
    systemRatio: number;
    toolsRatio: number;
    proseRatio: number;
    source: DecisionCalibration["source"];
    modelIdFallbackAccepted?: true;
}

interface CalibrationStateNamespace {
    active?: FrozenSessionDecisionCalibration;
    hygieneUnitsVersion?: number;
}

export interface SessionCalibrationSnapshot {
    model_key: string | null;
    deferred_execute_state: string | null;
}

interface SessionCalibrationRow extends SessionCalibrationSnapshot {
    last_nudge_undropped?: number | null;
    last_nudge_level?: string | null;
}

export interface SessionDecisionCalibrationPass {
    bustPermitted: boolean;
    modelKey?: string | null;
    adoptOnModelSwitch?: boolean;
    bustReason?: string;
    onAdopt?: (message: string) => void;
    /** Pi admission already read the session row under its writer lock. */
    admissionSnapshot?: SessionCalibrationSnapshot;
}

interface RequestOnlyCalibrationScope {
    sessionId: string;
    modelKey: string | null;
    open: boolean;
}

// A request that is not the session's next one (an Oh My Pi side turn) is
// sized for its own model but must leave the session's frozen calibration as
// it is: the session's next request would otherwise find another model's
// ratios and write its own back. The scope follows the request's async work,
// so a concurrent pass of the same session outside it is unaffected.
const requestOnlyCalibrationScope = new AsyncLocalStorage<RequestOnlyCalibrationScope>();

function canonicalRequestModelKey(modelKey: string | null | undefined): string | null {
    return modelKey ? piModelRefToCanonical(modelKey).toLowerCase() : null;
}

/**
 * Run one request that is not the session's next one. Every calibration read
 * for `sessionId` inside `run` returns the ratios `modelKey` would adopt, and
 * nothing is written or logged; the scope closes when `run` settles, so work
 * it scheduled for later reads the stored calibration again.
 */
export async function runWithRequestOnlyCalibration<T>(
    sessionId: string,
    modelKey: string | null | undefined,
    run: () => Promise<T>,
): Promise<T> {
    const scope: RequestOnlyCalibrationScope = {
        sessionId,
        modelKey: canonicalRequestModelKey(modelKey),
        open: true,
    };
    try {
        return await requestOnlyCalibrationScope.run(scope, run);
    } finally {
        scope.open = false;
    }
}

function finitePositive(value: unknown): value is number {
    return typeof value === "number" && Number.isFinite(value) && value > 0;
}

function parseFrozenCalibration(value: unknown): FrozenSessionDecisionCalibration | null {
    if (typeof value !== "object" || value === null || Array.isArray(value)) return null;
    const candidate = value as Partial<FrozenSessionDecisionCalibration>;
    const { source } = candidate;
    // Older releases stored model-name matches but ignored them when loading frozen calibration.
    // Leave those entries unread until the normal adoption pass writes a new one.
    const markedModelId = source === "model-id" && candidate.modelIdFallbackAccepted === true;
    if (
        typeof candidate.revision !== "string" ||
        candidate.revision.length === 0 ||
        typeof candidate.providerId !== "string" ||
        typeof candidate.modelId !== "string" ||
        !finitePositive(candidate.systemRatio) ||
        !finitePositive(candidate.toolsRatio) ||
        !finitePositive(candidate.proseRatio) ||
        (source !== "seed" && source !== "family-fallback" && !markedModelId)
    ) {
        return null;
    }
    return {
        revision: candidate.revision,
        providerId: candidate.providerId,
        modelId: candidate.modelId,
        systemRatio: candidate.systemRatio,
        toolsRatio: candidate.toolsRatio,
        proseRatio: candidate.proseRatio,
        source,
        ...(markedModelId ? { modelIdFallbackAccepted: true } : {}),
    };
}

function parseStateRoot(raw: string | null | undefined): Record<string, unknown> {
    if (!raw) return {};
    try {
        const parsed = JSON.parse(raw) as unknown;
        return typeof parsed === "object" && parsed !== null && !Array.isArray(parsed)
            ? { ...(parsed as Record<string, unknown>) }
            : {};
    } catch {
        return {};
    }
}

function parseNamespace(root: Record<string, unknown>): CalibrationStateNamespace {
    const value = root[CALIBRATION_STATE_KEY];
    if (typeof value !== "object" || value === null || Array.isArray(value)) return {};
    const namespace = value as Record<string, unknown>;
    const active = parseFrozenCalibration(namespace.active);
    return {
        active: active ?? undefined,
        hygieneUnitsVersion:
            typeof namespace.hygieneUnitsVersion === "number" &&
            Number.isFinite(namespace.hygieneUnitsVersion)
                ? Math.max(0, Math.floor(namespace.hygieneUnitsVersion))
                : undefined,
    };
}

function readSessionRow(db: Database, sessionId: string): SessionCalibrationRow | undefined {
    try {
        return db
            .prepare(
                "SELECT COALESCE(NULLIF(cached_m0_model_key, ''), last_observed_model_key) AS model_key, deferred_execute_state, last_nudge_undropped, last_nudge_level FROM session_meta WHERE session_id = ?",
            )
            .get(sessionId) as SessionCalibrationRow | undefined;
    } catch {
        try {
            return db
                .prepare(
                    "SELECT COALESCE(NULLIF(cached_m0_model_key, ''), last_observed_model_key) AS model_key, deferred_execute_state FROM session_meta WHERE session_id = ?",
                )
                .get(sessionId) as SessionCalibrationRow | undefined;
        } catch {
            return undefined;
        }
    }
}

function splitCanonicalModelKey(modelKey: string): { providerId: string; modelId: string } {
    const slash = modelKey.indexOf("/");
    return slash > 0
        ? { providerId: modelKey.slice(0, slash), modelId: modelKey.slice(slash + 1) }
        : { providerId: "unknown", modelId: "unknown" };
}

function freezeCalibration(calibration: DecisionCalibration): FrozenSessionDecisionCalibration {
    const identity = splitCanonicalModelKey(calibration.modelKey);
    return {
        revision: calibration.revision,
        providerId: identity.providerId,
        modelId: identity.modelId,
        systemRatio: calibration.systemRatio,
        toolsRatio: calibration.toolsRatio,
        proseRatio: calibration.proseRatio,
        source: calibration.source,
        ...(calibration.source === "model-id" ? { modelIdFallbackAccepted: true } : {}),
    };
}

function thawCalibration(frozen: FrozenSessionDecisionCalibration): DecisionCalibration {
    const seeded =
        frozen.source === "family-fallback" ||
        frozen.systemRatio !== 1 ||
        frozen.toolsRatio !== 1 ||
        frozen.proseRatio !== 1;
    return Object.freeze({
        modelKey: `${frozen.providerId}/${frozen.modelId}`.toLowerCase(),
        revision: frozen.revision,
        seeded,
        source: frozen.source,
        systemRatio: frozen.systemRatio,
        toolsRatio: frozen.toolsRatio,
        proseRatio: frozen.proseRatio,
    });
}

function sameCalibration(
    left: FrozenSessionDecisionCalibration,
    right: FrozenSessionDecisionCalibration,
): boolean {
    return (
        left.revision === right.revision &&
        left.providerId === right.providerId &&
        left.modelId === right.modelId &&
        left.systemRatio === right.systemRatio &&
        left.toolsRatio === right.toolsRatio &&
        left.proseRatio === right.proseRatio &&
        left.source === right.source
    );
}

function persistNamespace(
    db: Database,
    sessionId: string,
    observedState: string | null | undefined,
    root: Record<string, unknown>,
    namespace: CalibrationStateNamespace,
): void {
    // Keep the historical JSON.stringify form for an unchanged document. When
    // another writer changed it, patch the live document instead of replaying
    // the snapshot: other namespaces may have been added or cleared.
    const observed = observedState ?? null;
    try {
        const update = db
            .prepare(`UPDATE session_meta SET deferred_execute_state = json_set(
        CASE
            WHEN deferred_execute_state IS ? THEN ?
            WHEN json_type(deferred_execute_state) = 'object' THEN deferred_execute_state
            ELSE '{}'
        END, '$.${CALIBRATION_STATE_KEY}', json(?))
        WHERE session_id = ? AND (deferred_execute_state IS ? OR json_valid(deferred_execute_state))`)
            .run(observed, JSON.stringify(root), JSON.stringify(namespace), sessionId, observed);
        if (update.changes > 0) return;
    } catch (error) {
        if (!(error instanceof Error) || !/malformed JSON/i.test(error.message)) throw error;
    }
    // JavaScript can read legacy documents that exceed SQLite's nesting limit.
    // If SQLite cannot patch the snapshot or the row changed to unparseable
    // JSON, reread under a writer lock before serializing the root as before.
    db.transaction(() => {
        const current = db
            .prepare("SELECT deferred_execute_state FROM session_meta WHERE session_id = ?")
            .get(sessionId) as SessionCalibrationRow | undefined;
        if (!current) return;
        const latestRoot = parseStateRoot(current.deferred_execute_state);
        latestRoot[CALIBRATION_STATE_KEY] = namespace;
        db.prepare("UPDATE session_meta SET deferred_execute_state = ? WHERE session_id = ?").run(
            JSON.stringify(latestRoot),
            sessionId,
        );
    }).immediate();
}

/**
 * Read the calibration frozen with the active session generation. A new table is
 * adopted only when the caller already has permission to replace cached decisions
 * or the request goes to a different model. A switch updates accounting, not
 * permission to edit the request.
 */
export function sessionDecisionCalibration(
    db: Database,
    sessionId: string,
    pass?: SessionDecisionCalibrationPass,
): DecisionCalibration {
    const row = pass?.admissionSnapshot ?? readSessionRow(db, sessionId);
    const root = parseStateRoot(row?.deferred_execute_state);
    const namespace = parseNamespace(root);
    const active = namespace.active ? thawCalibration(namespace.active) : undefined;
    const requestOnly = requestOnlyCalibrationScope.getStore();
    if (requestOnly?.open && requestOnly.sessionId === sessionId) {
        // The same answer a model-switch adoption would give, kept in memory.
        // Without a frozen table there is nothing to switch from, as below.
        if (!active) return resolveDecisionCalibration(undefined, undefined);
        if (requestOnly.modelKey === null || requestOnly.modelKey === active.modelKey) {
            return active;
        }
        return thawCalibration(freezeCalibration(calibrationForModelKey(requestOnly.modelKey)));
    }
    const requestKey = canonicalRequestModelKey(pass?.modelKey);
    const modelSwitched =
        pass?.adoptOnModelSwitch === true &&
        requestKey !== null &&
        active !== undefined &&
        active.modelKey !== requestKey;
    if (!pass || (!pass.bustPermitted && !modelSwitched)) {
        return active ?? resolveDecisionCalibration(undefined, undefined);
    }

    const key = requestKey ?? piModelRefToCanonical(row?.model_key ?? "");
    const calibration = calibrationForModelKey(key);
    const candidate = freezeCalibration(calibration);
    if (!namespace.active || !sameCalibration(namespace.active, candidate)) {
        const previousRevision = namespace.active?.revision ?? "unfrozen";
        persistNamespace(db, sessionId, row?.deferred_execute_state, root, {
            ...namespace,
            active: candidate,
        });
        if (namespace.active || calibration.seeded) {
            pass.onAdopt?.(
                `calibration revision ${previousRevision} → ${candidate.revision} adopted (bust=${pass.bustReason ?? "unknown"})`,
            );
        }
    }
    return thawCalibration(candidate);
}

/** Return the durable hygiene unit version without changing session state. */
export function sessionHygieneUnitsVersion(db: Database, sessionId: string): number {
    const row = readSessionRow(db, sessionId);
    return parseNamespace(parseStateRoot(row?.deferred_execute_state)).hygieneUnitsVersion ?? 1;
}

function parseNudgeLevelState(raw: string | null | undefined): Record<string, unknown> | null {
    if (!raw) return null;
    try {
        const parsed = JSON.parse(raw) as unknown;
        return typeof parsed === "object" && parsed !== null && !Array.isArray(parsed)
            ? { ...(parsed as Record<string, unknown>) }
            : null;
    } catch {
        return null;
    }
}

function scaledWatermark(value: unknown, ratio: number): number | null {
    return typeof value === "number" && Number.isFinite(value)
        ? Math.max(0, Math.round(value * ratio))
        : null;
}

/**
 * Convert persisted Channel-1 U watermarks exactly once when provider hygiene
 * units first become active. Defer passes leave both the stamp and old arithmetic untouched.
 */
export function transitionSessionHygieneUnits(
    db: Database,
    sessionId: string,
    bustPermitted: boolean,
    calibration: DecisionCalibration,
): number {
    const before = sessionHygieneUnitsVersion(db, sessionId);
    if (before >= HYGIENE_PROVIDER_UNITS_VERSION || !bustPermitted) return before;

    return db
        .transaction(() => {
            const row = readSessionRow(db, sessionId);
            const root = parseStateRoot(row?.deferred_execute_state);
            const namespace = parseNamespace(root);
            if ((namespace.hygieneUnitsVersion ?? 1) >= HYGIENE_PROVIDER_UNITS_VERSION) {
                return HYGIENE_PROVIDER_UNITS_VERSION;
            }

            const lastNudge = scaledWatermark(row?.last_nudge_undropped, calibration.toolsRatio);
            const nudgeLevel = parseNudgeLevelState(row?.last_nudge_level);
            if (nudgeLevel) {
                const grace = scaledWatermark(
                    nudgeLevel.postReduceGraceBaselineU,
                    calibration.toolsRatio,
                );
                if (grace !== null) nudgeLevel.postReduceGraceBaselineU = grace;
            }
            db.prepare(
                "UPDATE session_meta SET last_nudge_undropped = COALESCE(?, last_nudge_undropped), last_nudge_level = COALESCE(?, last_nudge_level) WHERE session_id = ?",
            ).run(lastNudge, nudgeLevel ? JSON.stringify(nudgeLevel) : null, sessionId);
            persistNamespace(db, sessionId, row?.deferred_execute_state, root, {
                ...namespace,
                hygieneUnitsVersion: HYGIENE_PROVIDER_UNITS_VERSION,
            });
            return HYGIENE_PROVIDER_UNITS_VERSION;
        })
        .immediate();
}
