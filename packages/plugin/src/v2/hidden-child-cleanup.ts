import type { Database } from "../shared/sqlite";
import { isSessionNotFound } from "./hidden-child-native";

const PREFIX = "opencode2_hidden_children:";
const COMPLETE = "opencode2_hidden_children_cleanup_complete";
const PAGE_SIZE = 25;
const UNREADABLE_LOG_LIMIT = 25;
// Decoding invalid UTF-8 can turn different byte sequences into the same text.
const BYTE_COLUMNS = "hex(key) AS keyBytes, hex(value) AS valueBytes";

type RecordBytes = { keyBytes: string; valueBytes: string };
type CleanupRow = RecordBytes & { key: string; value: string };

type LegacyRecord = {
    active?: Record<string, { id: string }>;
    retired_children?: Array<{ id: string }>;
};

/** Drain old bookkeeping through the host, never by editing the host database. */
export async function cleanupLegacyHiddenChildren(
    db: Database,
    remove: (input: { sessionID: string }) => Promise<void>,
    log: (message: string) => void,
    options: { limit?: number; timeoutMs?: number; budgetMs?: number; now?: () => number } = {},
): Promise<void> {
    const now = options.now ?? (() => performance.now());
    // Check the limit before each page and each removal. A read can continue after the deadline.
    // For a complete pass on 10,000 unreadable records, the cleanup reads 401 small pages.
    // The full-prefix check is one more read. It can start at the deadline.
    const deadline = now() + (options.budgetMs ?? 2000);
    if (db.prepare("SELECT 1 FROM schema_migrations_meta WHERE key = ?").get(COMPLETE)) return;
    const pattern = `${PREFIX}*`;
    const page = db.prepare(
        `SELECT key, value, ${BYTE_COLUMNS} FROM schema_migrations_meta WHERE key GLOB ? AND key > ? ORDER BY key LIMIT ?`,
    );
    const unreadable = new Map<string, string>();
    let unreadableCount = 0;
    let remaining = options.limit ?? 25;
    let retainedReadable = false;

    const cleanRecord = async (row: CleanupRow): Promise<boolean> => {
        let record: LegacyRecord;
        try {
            record = JSON.parse(row.value) as LegacyRecord;
            if (
                !record ||
                typeof record !== "object" ||
                (record.active !== undefined &&
                    (!record.active ||
                        typeof record.active !== "object" ||
                        Array.isArray(record.active))) ||
                (record.retired_children !== undefined && !Array.isArray(record.retired_children))
            )
                throw new Error("invalid record");
        } catch {
            unreadable.set(row.keyBytes, row.valueBytes);
            unreadableCount++;
            if (unreadableCount <= UNREADABLE_LOG_LIMIT)
                log(`[magic-context] legacy hidden-child cleanup cannot read ${row.key}`);
            return true;
        }
        const children = [
            ...Object.values(record.active ?? {}),
            ...(record.retired_children ?? []),
        ];
        for (const child of children) {
            if (remaining <= 0 || now() >= deadline) return false;
            remaining--;
            if (typeof child?.id !== "string") {
                log(
                    `[magic-context] legacy hidden-child cleanup has an invalid child in ${row.key}`,
                );
                continue;
            }
            let timer: ReturnType<typeof setTimeout> | undefined;
            try {
                try {
                    await Promise.race([
                        remove({ sessionID: child.id }),
                        new Promise<never>((_, reject) => {
                            timer = setTimeout(
                                () => reject(new Error("session.remove timed out")),
                                Math.min(options.timeoutMs ?? 1000, Math.max(1, deadline - now())),
                            );
                        }),
                    ]);
                    log(`[magic-context] legacy hidden child ${child.id} removed`);
                } catch (error) {
                    if (!isSessionNotFound(error)) throw error;
                }
                // Persist after each removal so interruption only retries idempotent host calls.
                record.active = Object.fromEntries(
                    Object.entries(record.active ?? {}).filter(
                        ([, entry]) => entry.id !== child.id,
                    ),
                );
                record.retired_children = (record.retired_children ?? []).filter(
                    (entry) => entry.id !== child.id,
                );
                db.prepare("UPDATE schema_migrations_meta SET value = ? WHERE key = ?").run(
                    JSON.stringify(record),
                    row.key,
                );
            } catch (error) {
                log(
                    `[magic-context] legacy hidden child ${child.id} cleanup deferred: ${String(error)}`,
                );
            } finally {
                if (timer) clearTimeout(timer);
            }
        }
        if (Object.keys(record.active ?? {}).length || (record.retired_children ?? []).length) {
            retainedReadable = true;
        } else {
            db.prepare("DELETE FROM schema_migrations_meta WHERE key = ?").run(row.key);
        }
        return true;
    };

    try {
        let after = "";
        for (;;) {
            if (now() >= deadline) return;
            if (remaining <= 0) {
                // Check the index without reading values after the last removal.
                if (
                    db
                        .prepare(
                            "SELECT 1 FROM schema_migrations_meta WHERE key GLOB ? AND key > ? ORDER BY key LIMIT 1",
                        )
                        .get(pattern, after)
                )
                    return;
                break;
            }
            const rows = page.all(pattern, after, PAGE_SIZE) as CleanupRow[];
            for (const row of rows) {
                if (now() >= deadline) return;
                if (!(await cleanRecord(row))) return;
                after = row.key;
            }
            if (rows.length < PAGE_SIZE) break;
        }
    } finally {
        const skipped = unreadableCount - UNREADABLE_LOG_LIMIT;
        if (skipped > 0)
            log(
                `[magic-context] legacy hidden-child cleanup skipped ${skipped} more unreadable records`,
            );
    }

    if (retainedReadable) return;
    db.transaction(() => {
        const rows = db
            .prepare(`SELECT ${BYTE_COLUMNS} FROM schema_migrations_meta WHERE key GLOB ?`)
            .all(pattern) as RecordBytes[];
        if (
            rows.length !== unreadable.size ||
            rows.some(({ keyBytes, valueBytes }) => unreadable.get(keyBytes) !== valueBytes)
        )
            return;
        db.prepare(
            "INSERT OR IGNORE INTO schema_migrations_meta (key, value) VALUES (?, 'true')",
        ).run(COMPLETE);
    }).immediate();
}
