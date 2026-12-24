import type { Database } from "../../../shared/sqlite";

/**
 * Run `write` once, at the moment `db` starts its next memory INSERT: after
 * the caller looked for an existing memory and before its own row is stored.
 * With `write` on a second connection this is the write another process makes
 * between those two steps. Call it before `db` inserts its first memory,
 * because the insert statement is prepared once per connection.
 */
export function beforeNextMemoryInsert(db: Database, write: () => void): () => boolean {
    let ran = false;
    const prepare = db.prepare.bind(db);
    db.prepare = ((sql: string) => {
        const statement = prepare(sql);
        if (!sql.startsWith("INSERT INTO memories ")) return statement;
        const run = statement.run.bind(statement);
        statement.run = ((...values: Parameters<typeof run>) => {
            if (!ran) {
                ran = true;
                write();
            }
            return run(...values);
        }) as typeof statement.run;
        return statement;
    }) as typeof db.prepare;
    return () => ran;
}
