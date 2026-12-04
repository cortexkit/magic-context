import { Database as NativeDatabase, type SQLQueryBindings } from "bun:sqlite";

type Method = "exec" | "prepare" | "run" | "get" | "all" | "values" | "iterate.next";

/**
 * Install before opening the connection: the router captures the native methods
 * when it opens. Match only the SQL under test. Each matched native call sees a
 * zero timeout so the real lock can return BUSY immediately; `timeouts` records
 * the policy value before that change. Restore the spy after closing the fixture.
 */
export function observeSqliteBusy(
    matches: (sql: string, method: Method, db: NativeDatabase) => boolean,
    onAttempt?: (timeout: number, sql: string) => void,
    onBusy?: (timeout: number, sql: string) => void,
) {
    const timeouts: number[] = [];
    const errors: unknown[] = [];
    const prototype = NativeDatabase.prototype;
    const { exec, prepare } = prototype;
    const execProperty = Object.getOwnPropertyDescriptor(prototype, "exec");
    const prepareProperty = Object.getOwnPropertyDescriptor(prototype, "prepare");
    if (!execProperty || !prepareProperty) throw new Error("Missing native SQLite methods");
    let active = true;
    function probe<T>(db: NativeDatabase, sql: string, operation: () => T): T {
        if (!active) return operation();
        const pragma = prepare.call(db, "PRAGMA busy_timeout");
        const { timeout } = pragma.get() as { timeout: number };
        pragma.finalize();
        timeouts.push(timeout);
        onAttempt?.(timeout, sql);
        if (timeout !== 0) exec.call(db, "PRAGMA busy_timeout=0");
        try {
            return operation();
        } catch (error) {
            // Some callers catch a busy error themselves and answer with
            // something else (a "not written" value, or the previous request
            // sent again). Keep every native error, and report a busy or
            // locked one at once, so a test sees it before it is translated.
            errors.push(error);
            const code = (error as { code?: unknown })?.code;
            if (
                typeof code === "string" &&
                (code.startsWith("SQLITE_BUSY") || code.startsWith("SQLITE_LOCKED"))
            )
                onBusy?.(timeout, sql);
            throw error;
        } finally {
            if (timeout !== 0) exec.call(db, `PRAGMA busy_timeout=${timeout}`);
        }
    }
    const testExec: typeof exec = function (this: NativeDatabase, sql, ...params) {
        const operation = () => exec.call(this, sql, ...params);
        return matches(sql, "exec", this) ? probe(this, sql, operation) : operation();
    };
    const testPrepare: typeof prepare = function <
        Row,
        Params extends SQLQueryBindings | SQLQueryBindings[],
    >(this: NativeDatabase, sql: string, params?: Params) {
        const native = prepare.bind(this) as typeof prepare;
        const operation = () => native<Row, Params>(sql, params);
        if (!active) return operation();
        const statement = matches(sql, "prepare", this) ? probe(this, sql, operation) : operation();
        for (const method of ["run", "get", "all", "values"] as const) {
            if (!matches(sql, method, this)) continue;
            const execute = statement[method].bind(statement);
            Object.defineProperty(statement, method, {
                configurable: true,
                value: (...args: Parameters<typeof execute>) =>
                    probe(this, sql, () => execute(...args)),
            });
        }
        if (matches(sql, "iterate.next", this)) {
            const iterate = statement.iterate.bind(statement);
            Object.defineProperty(statement, "iterate", {
                configurable: true,
                value: (...args: Parameters<typeof iterate>) => {
                    const iterator = iterate(...args);
                    const next = iterator.next.bind(iterator);
                    iterator.next = () => probe(this, sql, next);
                    return iterator;
                },
            });
        }
        return statement;
    };
    // Connections opened by the caller may retain the bound wrappers after
    // restoration. Keep those wrappers callable, but stop observing them.
    Object.defineProperty(prototype, "exec", { ...execProperty, value: testExec });
    Object.defineProperty(prototype, "prepare", { ...prepareProperty, value: testPrepare });
    return {
        timeouts,
        errors,
        restore() {
            active = false;
            Object.defineProperty(prototype, "prepare", prepareProperty);
            Object.defineProperty(prototype, "exec", execProperty);
        },
    };
}

/** Freeze the monotonic clock and advance retry timers one boundary at a time. */
export function startSqliteRetryClock(onSchedule?: (delay: number) => void) {
    // Load the test runner only for the clock. Real worker entry fixtures can
    // install the SQLite probe without running inside `bun test` themselves.
    const { spyOn } = require("bun:test") as typeof import("bun:test");
    let now = 0;
    let nextId = 0;
    const pending = new Map<number, { due: number; fire: () => void }>();
    const monotonic = spyOn(performance, "now").mockImplementation(() => now);
    const schedule = spyOn(globalThis, "setTimeout").mockImplementation(((
        callback: (...args: unknown[]) => void,
        delay = 0,
        ...args: unknown[]
    ) => {
        const id = ++nextId;
        pending.set(id, { due: now + delay, fire: () => callback(...args) });
        onSchedule?.(delay);
        // A virtual timer never keeps the process alive. Keep the handle methods
        // used by callers that unref their real background timers.
        return {
            [Symbol.toPrimitive]: () => id,
            ref() {
                return this;
            },
            unref() {
                return this;
            },
        };
    }) as unknown as typeof setTimeout);
    const cancel = spyOn(globalThis, "clearTimeout").mockImplementation((id) => {
        pending.delete(Number(id));
    });
    return {
        // Synchronous work can cross a deadline without letting its timer run.
        elapse(ms: number) {
            now += ms;
        },
        async advance(ms: number) {
            now += ms;
            for (const [id, timer] of [...pending]) {
                if (timer.due > now || !pending.delete(id)) continue;
                timer.fire();
            }
            // A retry can itself suspend before scheduling the following timer.
            await Promise.resolve();
        },
        restore() {
            cancel.mockRestore();
            schedule.mockRestore();
            monotonic.mockRestore();
            pending.clear();
        },
    };
}
