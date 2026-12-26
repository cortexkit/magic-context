import {
    formatUnresolvedOpenCode2RelabelDoctorLines,
    readUnresolvedOpenCode2Relabel,
} from "@magic-context/core/features/magic-context/opencode2-relabel";
import type { Database } from "@magic-context/core/shared/sqlite";

/**
 * Report sessions whose OpenCode harness label could not be verified.
 *
 * Migration v87 decides each session's label from the OpenCode session store.
 * When that store could not be read at migration time it changes nothing and
 * records the sessions it skipped; without this line those sessions would keep
 * whatever label they had (possibly the one migration v85 rewrote) with no
 * visible trace. Returns true when a warning was emitted.
 */
export function reportUnresolvedHarnessRelabel(args: {
    db: Pick<Database, "prepare" | "exec">;
    warn: (message: string) => void;
    detail: (message: string) => void;
}): boolean {
    const state = readUnresolvedOpenCode2Relabel(args.db);
    if (!state || state.sessionIds.length === 0) return false;
    const [headline, ...rest] = formatUnresolvedOpenCode2RelabelDoctorLines(state);
    if (headline === undefined) return false;
    args.warn(headline);
    for (const line of rest) args.detail(line);
    return true;
}

const MIGRATED_HISTORY_TABLES = ["compartments", "session_facts"] as const;

/**
 * Oh My Pi chats whose copied history carries Pi's label. `doctor migrate --to omp`
 * once stored it that way, and search by meaning only reads history whose label
 * matches the harness that opened the chat. `session_projects` records that
 * harness. A chat that Pi has opened too is left alone, because its rows can be
 * Pi's own.
 */
const ompChatsWithPiHistorySql = (openedByPi: boolean) => `
    SELECT sp.session_id AS id FROM session_projects sp
     WHERE sp.harness = 'omp'
       AND ${openedByPi ? "" : "NOT "}EXISTS (
           SELECT 1 FROM session_projects other
            WHERE other.session_id = sp.session_id AND other.harness = 'pi'
       )
       AND (${MIGRATED_HISTORY_TABLES.map(
           (table) =>
               `EXISTS (SELECT 1 FROM ${table} t WHERE t.session_id = sp.session_id AND t.harness = 'pi')`,
       ).join(" OR ")})`;

/**
 * Give the history of migrated Oh My Pi chats the right label when `fix` is set,
 * otherwise only report it. The summaries then get their search vectors in the
 * next background run. Also says how many chats are left alone because Pi has
 * opened them too. Returns the number of chats that are or can be repaired.
 */
export function repairMigratedOmpHistoryLabels(args: {
    db: Pick<Database, "prepare" | "exec">;
    fix: boolean;
    warn: (message: string) => void;
    info: (message: string) => void;
}): number {
    const { db } = args;
    const read = (openedByPi = false) =>
        (db.prepare(ompChatsWithPiHistorySql(openedByPi)).all() as Array<{ id: string }>).map(
            (row) => row.id,
        );
    const leftAlone = read(true).length;
    if (leftAlone > 0) {
        args.info(
            `${leftAlone} chat(s) that both Oh My Pi and Pi have opened are not repaired: their history is labelled as Pi's and can be Pi's own, so ctx_search in Oh My Pi can't find it by meaning.`,
        );
    }
    if (!args.fix) {
        const count = read().length;
        if (count > 0) {
            args.warn(
                `${count} chat(s) migrated to Oh My Pi can't be found by meaning in ctx_search, because their history is labelled as Pi's. Run doctor --fix to repair them.`,
            );
        }
        return count;
    }
    db.exec("BEGIN IMMEDIATE");
    try {
        const ids = read();
        for (const table of MIGRATED_HISTORY_TABLES) {
            const relabel = db.prepare(
                `UPDATE ${table} SET harness = 'omp' WHERE session_id = ? AND harness = 'pi'`,
            );
            for (const id of ids) relabel.run(id);
        }
        db.exec("COMMIT");
        if (ids.length > 0) {
            args.info(
                `Repaired the history label of ${ids.length} chat(s) migrated to Oh My Pi. ctx_search finds them by meaning after the next background run.`,
            );
        }
        return ids.length;
    } catch (error) {
        db.exec("ROLLBACK");
        throw error;
    }
}
