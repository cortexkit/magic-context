import { log } from "../../../shared/logger";
import type { Memory } from "../memory";
import { V2_MEMORY_CATEGORIES } from "../memory/constants";
import { isDirectiveShapedProjectRule } from "./memory-claim-safety";

const PROJECT_SCOPED_CATEGORIES: ReadonlySet<string> = new Set(V2_MEMORY_CATEGORIES);
const USER_PROFILE_REFERENCE = /\buser(?:[\s_-]+)(?:profile|preferences?)\b|\bU\d+\b/i;

export type CurateMutationVerdict = "archive" | "update" | "merge";
const CURATE_SAFETY_REFUSAL_REASONS = [
    "missing-active-same-category-successor",
    "user-profile-is-not-project-memory",
    "directive-shaped-project-rule",
    "content-loss",
] as const;
export type CurateSafetyRefusalReason = (typeof CURATE_SAFETY_REFUSAL_REASONS)[number];

const refusalReasons = new Set<string>(CURATE_SAFETY_REFUSAL_REASONS);

/** Read the reason labels for one refused call. The `refused=` field counts memories across the child session, not operations in this result. */
export function parseCurateSafetyRefusal(
    action: unknown,
    output: string,
): CurateSafetyRefusalReason[] | null {
    if (action !== "archive" && action !== "update" && action !== "merge") return null;
    // The first line carries the verdict; later lines tell the model how to proceed.
    const refusal =
        /^Skipped (archive|update|merge) for memory \[ID: -?\d+(?:, -?\d+)*\]: curate safety refusal \(([a-z,-]+)\); refused=[1-9]\d*\.$/.exec(
            output.split("\n", 1)[0] ?? "",
        );
    if (refusal?.[1] !== action || !refusal[2]) return null;
    const reasons = [...new Set(refusal[2].split(","))];
    return reasons.every((reason): reason is CurateSafetyRefusalReason =>
        refusalReasons.has(reason),
    )
        ? reasons
        : null;
}

export interface CurateSafetyRefusal {
    memoryId: number;
    verdict: CurateMutationVerdict;
    reason: CurateSafetyRefusalReason;
    originalChars?: number;
    replacementChars?: number;
}

interface RefusalCounts {
    total: number;
    byMemory: Map<number, number>;
}

const refusalCountsBySession = new Map<string, RefusalCounts>();

function isSurvivingConsolidationTarget(
    memory: Memory,
    successor: Memory | null,
    projectIdentity: (memory: Memory) => string,
): successor is Memory {
    return (
        successor !== null &&
        successor.id !== memory.id &&
        successor.status === "active" &&
        successor.supersededByMemoryId === null &&
        (successor.expiresAt === null || successor.expiresAt > Date.now()) &&
        projectIdentity(successor) === projectIdentity(memory) &&
        successor.category === memory.category
    );
}

export function assessCurateMutationSafety(
    args: { memory: Memory } & (
        | { verdict: "merge" }
        | {
              verdict: "archive" | "update";
              reason?: string;
              replacementContent?: string;
              successor: Memory | null;
              projectIdentity: (memory: Memory) => string;
          }
    ),
): CurateSafetyRefusal | null {
    const { memory, verdict } = args;
    if (verdict === "archive") {
        if (!isSurvivingConsolidationTarget(memory, args.successor, args.projectIdentity)) {
            return {
                memoryId: memory.id,
                verdict,
                reason: "missing-active-same-category-successor",
            };
        }
        if (
            PROJECT_SCOPED_CATEGORIES.has(memory.category) &&
            USER_PROFILE_REFERENCE.test(args.reason ?? "")
        ) {
            return {
                memoryId: memory.id,
                verdict,
                reason: "user-profile-is-not-project-memory",
            };
        }
    }

    if (isDirectiveShapedProjectRule(memory.category, memory.content)) {
        return {
            memoryId: memory.id,
            verdict,
            reason: "directive-shaped-project-rule",
        };
    }

    if (verdict === "update") {
        const originalChars = memory.content.trim().length;
        const replacementChars = args.replacementContent?.trim().length ?? 0;
        if (
            replacementChars * 2 < originalChars &&
            !isSurvivingConsolidationTarget(memory, args.successor, args.projectIdentity)
        ) {
            return {
                memoryId: memory.id,
                verdict,
                reason: "content-loss",
                originalChars,
                replacementChars,
            };
        }
    }

    return null;
}

export function formatCurateSafetyRefusal(
    verdict: CurateMutationVerdict,
    refusals: readonly CurateSafetyRefusal[],
    count: number,
): string {
    const memoryIds = refusals.map((refusal) => refusal.memoryId).join(", ");
    const reasons = [...new Set(refusals.map((refusal) => refusal.reason))].join(",");
    return `Skipped ${verdict} for memory [ID: ${memoryIds}]: curate safety refusal (${reasons}); refused=${count}.`;
}

export function preflightCurateMerge(sources: readonly Memory[], sessionId: string): string | null {
    // A reused canonical is still a source: merging can change its content and lineage.
    const refusals = sources.flatMap((memory) => {
        const refusal = assessCurateMutationSafety({ memory, verdict: "merge" });
        return refusal ? [refusal] : [];
    });
    if (refusals.length === 0) return null;

    let count = 0;
    const guidance: string[] = [];
    for (const refusal of refusals) {
        count = recordCurateSafetyRefusal(sessionId, refusal);
        if (curateSafetyRefusalsForMemory(sessionId, refusal.memoryId) >= 3) {
            guidance.push(
                `Memory [ID: ${refusal.memoryId}] is left as it is for this run. Do not try it again.`,
            );
        }
    }
    return [formatCurateSafetyRefusal("merge", refusals, count), ...guidance].join("\n");
}

export function recordCurateSafetyRefusal(sessionId: string, refusal: CurateSafetyRefusal): number {
    const counts = refusalCountsBySession.get(sessionId) ?? { total: 0, byMemory: new Map() };
    const forMemory = (counts.byMemory.get(refusal.memoryId) ?? 0) + 1;
    counts.byMemory.set(refusal.memoryId, forMemory);
    const count = ++counts.total;
    refusalCountsBySession.set(sessionId, counts);
    const lengths =
        refusal.originalChars === undefined
            ? ""
            : ` original_chars=${refusal.originalChars} replacement_chars=${refusal.replacementChars ?? 0}`;
    log(
        `[dreamer] curate safety refusal: session_id=${sessionId} memory_id=${refusal.memoryId} verdict=${refusal.verdict} reason=${refusal.reason}${lengths} refused=${count}`,
    );
    return count;
}

export function curateSafetyRefusalsForMemory(sessionId: string, memoryId: number): number {
    return refusalCountsBySession.get(sessionId)?.byMemory.get(memoryId) ?? 0;
}

export function takeCurateSafetyRefusalCount(sessionId: string): number {
    const count = refusalCountsBySession.get(sessionId)?.total ?? 0;
    refusalCountsBySession.delete(sessionId);
    return count;
}
