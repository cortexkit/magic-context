import { DatabaseSync } from "node:sqlite";

/** Record the Node driver's actual acquisition policy without spending a native wait.
 * Install before opening the routed connection, which captures native exec. The
 * competing connection still owns the lock, so the BUSY result is SQLite's. */
export function observeNodeSqliteAdmission() {
	const attempts: { timeout: number; errcode: number | null }[] = [];
	const prototype = DatabaseSync.prototype;
	const { exec, prepare } = prototype;
	prototype.exec = function (sql) {
		if (sql !== "BEGIN IMMEDIATE") return exec.call(this, sql);
		const row = prepare.call(this, "PRAGMA busy_timeout").get();
		const timeout = Number(row?.timeout);
		const attempt = { timeout, errcode: null as number | null };
		attempts.push(attempt);
		exec.call(this, "PRAGMA busy_timeout=0");
		try {
			return exec.call(this, sql);
		} catch (error) {
			const code = (error as { errcode?: number }).errcode;
			if (code !== undefined) attempt.errcode = code;
			throw error;
		} finally {
			exec.call(this, `PRAGMA busy_timeout=${timeout}`);
		}
	};
	return {
		attempts,
		restore: () => {
			prototype.exec = exec;
		},
	};
}
