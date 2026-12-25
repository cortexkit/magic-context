import { getCompartments } from "../../features/magic-context/compartment-storage";
import { getMemoriesByProjects } from "../../features/magic-context/memory/storage-memory";
import { getDatabasePath } from "../../features/magic-context/storage-db";
import { getHarness } from "../../shared/harness";
import type { Database } from "../../shared/sqlite";
import { HiddenCompletionRefusal } from "./compartment-runner-types";
import { selectHistorianPromptMemories } from "./historian-prompt-fit";
import { renderHistorianMemoryBlock, resolveWorkspaceRenderContext } from "./inject-compartments";
import { runSessionWarmupWorker } from "./raw-ordinal-warmup";
import { getTokenEstimatorFingerprint } from "./read-session-formatting";
import { selectSeeds, selectSessionReferences } from "./reference-retrieval";

const HISTORIAN_START_DEADLINE_MS = 15_000;

export interface HistorianStartQuery {
    chunkStart?: number;
    projectPath?: string;
    memoryBudget?: number;
    tokenEstimator?: string;
}

export function readHistorianSummaryStamp(db: Database, sessionId: string): string {
    const row = db
        .prepare(
            "SELECT generation, version FROM compartment_history_versions WHERE session_id = ?",
        )
        .get(sessionId);
    return JSON.stringify(row ?? null);
}

export function readHistorianStartInputs(
    db: Database,
    sessionId: string,
    query: HistorianStartQuery,
) {
    return db
        .transaction(() => {
            const stamp = readHistorianSummaryStamp(db, sessionId);
            const compartments = getCompartments(db, sessionId);
            const chunkStart = Math.max(
                1,
                query.chunkStart ?? (compartments.at(-1)?.endMessage ?? 0) + 1,
            );
            const references = selectSessionReferences(
                compartments,
                selectSeeds(sessionId, chunkStart),
                sessionId,
                chunkStart,
            );
            const ranges = compartments.map(
                ({ sequence, startMessage, endMessage, endMessageId, rebaseStatus }) => ({
                    sequence,
                    startMessage,
                    endMessage,
                    endMessageId,
                    rebaseStatus,
                }),
            );
            const projectPath = query.projectPath;
            const workspace = projectPath
                ? resolveWorkspaceRenderContext({ db, projectPath })
                : undefined;
            const memories = projectPath
                ? selectHistorianPromptMemories(
                      {
                          sessionId,
                          memoryEnabled: true,
                          memoryProject: { db, projectPath },
                          memoryInjectionBudgetTokens: query.memoryBudget,
                      },
                      workspace,
                  )
                : [];
            return {
                stamp,
                chunkStart,
                references,
                ranges,
                memories,
                own: workspace?.ownIdentities ?? [],
            };
        })
        .deferred();
}

export type HistorianStartInputs = ReturnType<typeof readHistorianStartInputs>;

function readCurrentForeignMemories(db: Database, projectPath: string, ids: number[]) {
    return db
        .transaction(() => {
            const workspace = resolveWorkspaceRenderContext({ db, projectPath });
            if (!workspace.shareCategories?.length) return [];
            const peers = workspace.expandedIdentities.filter(
                (id) => !workspace.ownIdentities.includes(id),
            );
            return getMemoriesByProjects(
                db,
                peers,
                undefined,
                Date.now(),
                [],
                workspace.shareCategories,
                ids,
            );
        })
        .deferred();
}

export function createHistorianMemoryFence(
    db: Database,
    projectPath: string,
    inputs: HistorianStartInputs,
    count: number,
    fitted: string,
) {
    const rows = inputs.memories.slice(0, count);
    const own = new Set(inputs.own);
    const ids = rows.filter((row) => !own.has(row.projectPath)).map((row) => row.id);
    if (ids.length === 0) return;
    // The peer rows in the prompt that the model of the next send has seen.
    const sent = new Set<number>();
    return (carriesPriorText?: boolean) => {
        let current: ReturnType<typeof readCurrentForeignMemories> = [];
        try {
            current = readCurrentForeignMemories(db, projectPath, ids);
        } catch (error) {
            // An unreadable store cannot confirm that a peer row is still shared.
            if (carriesPriorText) throw error;
        }
        const byId = new Map(current.map((row) => [row.id, row]));
        const visible = rows.filter((row) => {
            if (own.has(row.projectPath)) return true;
            const live = byId.get(row.id);
            return live?.content === row.content && live.category === row.category;
        });
        const visibleIds = new Set(visible.map((row) => row.id));
        if (carriesPriorText && [...sent].some((id) => !visibleIds.has(id))) {
            throw new HiddenCompletionRefusal(
                "historian_visibility_changed",
                "Workspace memory visibility changed after an earlier send.",
                true,
            );
        }
        // A child without earlier text, such as a fallback model's, has seen
        // nothing yet, whatever an earlier child was sent.
        if (!carriesPriorText) sent.clear();
        for (const id of ids) if (visibleIds.has(id)) sent.add(id);
        return visible.length === rows.length
            ? fitted
            : (renderHistorianMemoryBlock(visible) ?? "");
    };
}

export async function waitForHistorianStartInputs(
    db: Database,
    sessionId: string,
    query: HistorianStartQuery,
    foreground?: AbortSignal,
    disposal?: AbortSignal,
) {
    const harness = getHarness();
    const path = getDatabasePath(db);
    if (!path || (harness !== "opencode" && harness !== "opencode2")) return;
    if (!query.projectPath && readHistorianSummaryStamp(db, sessionId) === "null") return;
    const signal = AbortSignal.any([
        AbortSignal.timeout(HISTORIAN_START_DEADLINE_MS),
        ...[foreground, disposal].filter((item) => item !== undefined),
    ]);
    if (signal.aborted) return { failure: "stopped" } as const;
    let stop!: () => void;
    const cancelled = new Promise<{ failure: "stopped" | "no-result" }>((resolve) => {
        stop = () =>
            resolve({
                failure: signal.reason?.name === "TimeoutError" ? "no-result" : "stopped",
            });
        signal.addEventListener("abort", stop, { once: true });
    });
    try {
        return await Promise.race([
            runSessionWarmupWorker(
                {
                    path,
                    sessionId,
                    harness,
                    historianStart: query.projectPath
                        ? { ...query, tokenEstimator: getTokenEstimatorFingerprint() }
                        : query,
                },
                {
                    signal,
                    acceptMs: HISTORIAN_START_DEADLINE_MS,
                    resultMs: HISTORIAN_START_DEADLINE_MS,
                },
            ),
            cancelled,
        ]);
    } finally {
        signal.removeEventListener("abort", stop);
    }
}
