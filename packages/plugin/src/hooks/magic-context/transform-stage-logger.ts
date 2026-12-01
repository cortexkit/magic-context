import { AsyncLocalStorage } from "node:async_hooks";
import { sessionLog } from "../../shared/logger";

const SLOW_STAGE_MS = 100;
const passes = new AsyncLocalStorage<{
    sessionId?: string;
    stages: string[];
    slow: string[];
    closed: boolean;
}>();

/** Scope timings to the request, including overlapping passes and early returns. */
export async function withTransformTimingSummary<T>(run: () => Promise<T>): Promise<T> {
    const pass = {
        stages: [] as string[],
        slow: [] as string[],
        closed: false,
        sessionId: undefined as string | undefined,
    };
    return passes.run(pass, async () => {
        try {
            return await run();
        } finally {
            pass.closed = true;
            if (pass.sessionId)
                sessionLog(
                    pass.sessionId,
                    `transform stages: ${pass.stages.join(" ")} slow>=${SLOW_STAGE_MS}ms=[${pass.slow.join(",")}]`,
                );
        }
    });
}

export function logTransformElapsed(
    sessionId: string,
    stage: string,
    elapsedMs: number,
    extra?: string,
): void {
    const elapsed = elapsedMs.toFixed(1);
    const suffix = extra ? ` ${extra}` : "";
    const pass = passes.getStore();
    if (pass && !pass.closed) {
        pass.sessionId = sessionId;
        pass.stages.push(`${stage}=${elapsed}ms${extra ? `(${extra})` : ""}`);
        if (elapsedMs >= SLOW_STAGE_MS) pass.slow.push(stage);
    }
    if (elapsedMs >= SLOW_STAGE_MS)
        sessionLog(sessionId, `transform stage: stage=${stage} elapsed=${elapsed}ms${suffix}`);
}

export function logTransformTiming(
    sessionId: string,
    stage: string,
    startMs: number,
    extra?: string,
): void {
    logTransformElapsed(sessionId, stage, performance.now() - startMs, extra);
}

/** Record successive synchronous spans without opening another async timing scope. */
export function createSyncStageSummary(label: string, emit: (line: string) => void) {
    const elapsedByStage = new Map<string, number>();
    let active: string | undefined;
    let startedAt = 0;
    function advance(next?: string) {
        if (active === undefined && next === undefined) return;
        const now = performance.now();
        if (active !== undefined)
            elapsedByStage.set(active, (elapsedByStage.get(active) ?? 0) + (now - startedAt));
        active = next;
        startedAt = now;
    }
    return {
        start: (stage: string) => advance(stage),
        end: () => advance(),
        finish() {
            try {
                advance();
                const stages: string[] = [];
                const slow: string[] = [];
                for (const [stage, elapsed] of elapsedByStage) {
                    stages.push(`${stage}=${elapsed.toFixed(1)}ms`);
                    if (elapsed >= SLOW_STAGE_MS) slow.push(stage);
                }
                emit(`${label} ${stages.join(" ")} slow>=${SLOW_STAGE_MS}ms=[${slow.join(",")}]`);
            } catch {
                // A failed diagnostic must not replace the recovery result or its error.
            }
        },
    };
}
