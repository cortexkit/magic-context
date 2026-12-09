import { spyOn } from "bun:test";
import * as storage from "@magic-context/core/features/magic-context/storage";
import { Database } from "@magic-context/core/shared/sqlite";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { beginTestWriterLock } from "@magic-context/core/shared/sqlite-writer-lock-test-support";
import { observePiWriterAdmission } from "../pi-writer-admission-test-support";

/** Run a Pi pass with a second connection holding the store's writer lock. */
export async function underWriterLock<T>(
	db: Database,
	path: string,
	run: () => Promise<T>,
	{ releaseBeforeBackoff = true, lockerBusyTimeout = 0 } = {},
): Promise<T> {
	let locker: Database | undefined;
	const release = () => {
		if (!locker) return;
		try {
			if (locker.inTransaction) locker.exec("ROLLBACK");
		} finally {
			closeQuietly(locker);
			locker = undefined;
		}
	};
	let admission: ReturnType<typeof observePiWriterAdmission> | undefined;
	let busyTimeout: number | undefined;
	let restoreMeta: (() => void) | undefined;
	try {
		admission = observePiWriterAdmission(
			undefined,
			releaseBeforeBackoff ? release : undefined,
		);
		busyTimeout = (
			db.prepare("PRAGMA busy_timeout").get() as { timeout: number }
		).timeout;
		db.exec("PRAGMA busy_timeout=0");
		locker = new Database(path);
		locker.exec(`PRAGMA busy_timeout=${lockerBusyTimeout}`);
		await beginTestWriterLock(locker);
		// The fixture writes session meta before the handler tries to acquire its writer.
		const meta = spyOn(storage, "updateSessionMeta").mockImplementation(
			() => undefined as never,
		);
		restoreMeta = () => meta.mockRestore();
		return await run();
	} finally {
		restoreMeta?.();
		try {
			release();
		} finally {
			try {
				if (busyTimeout !== undefined)
					db.exec(`PRAGMA busy_timeout=${busyTimeout}`);
			} finally {
				admission?.restore();
			}
		}
	}
}
