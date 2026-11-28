import { sessionLog } from "../../shared/logger";

export function logWeakTailFactPromotion(
    sessionId: string,
    promotion: {
        reason:
            | "discarded_last"
            | "unserved_final_compartment"
            | "weak_lookahead_final_compartment";
        emitted: number;
        stored: number;
    },
): void {
    sessionLog(
        sessionId,
        `historian weak-tail fact promotion: reason=${promotion.reason} facts_stored=${promotion.stored} facts_not_stored=${promotion.emitted - promotion.stored}`,
    );
}

export function startHistorianPublishStage(
    sessionId: string,
    stage: string,
    extra?: string,
): number {
    const suffix = extra ? ` ${extra}` : "";
    sessionLog(
        sessionId,
        `historian publish stage: stage=${stage} status=started elapsed=0.0ms${suffix}`,
    );
    return performance.now();
}

export function finishHistorianPublishStage(
    sessionId: string,
    stage: string,
    startMs: number,
    status: "completed" | "discarded" | "failed" | "scheduled" = "completed",
    extra?: string,
): void {
    const elapsed = (performance.now() - startMs).toFixed(1);
    const suffix = extra ? ` ${extra}` : "";
    sessionLog(
        sessionId,
        `historian publish stage: stage=${stage} status=${status} elapsed=${elapsed}ms${suffix}`,
    );
}
