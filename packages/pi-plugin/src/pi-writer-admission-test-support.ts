import { spyOn } from "bun:test";
import { AsyncLocalStorage } from "node:async_hooks";
import * as sqlite from "@magic-context/core/shared/sqlite";
import { observeSqliteBusy } from "../../plugin/src/shared/sqlite-busy-test-support";

/** Count BEGINs in async writer admission, not unrelated background writes
 * that can also fail with BUSY on the same connection. No SQL or errors are injected. */
export function observePiWriterAdmission(
	onAttempt?: () => void,
	beforeBackoff?: () => void,
) {
	const acquire = sqlite.withAsyncPrivilegedWriter;
	if ("mock" in acquire)
		throw new Error(
			"Leaked withAsyncPrivilegedWriter spy before Pi writer admission",
		);
	const scope = new AsyncLocalStorage<boolean>();
	const admission = spyOn(
		sqlite,
		"withAsyncPrivilegedWriter",
	).mockImplementation((db, operation, options) =>
		scope.run(true, () =>
			acquire(db, operation, {
				...options,
				beforeRetry(error) {
					// The caller's own recovery step can write on the same connection.
					// Keep those writes nonblocking under the fixture's lock, but do not
					// count them as attempts to be admitted as the writer. The recovery
					// step may also throw, which is how the Pi context handler asks to
					// send the previous request again; that error passes through.
					const recovery = scope.run(false, () =>
						options?.beforeRetry?.(error),
					);
					return recovery ? recovery.then(beforeBackoff) : beforeBackoff?.();
				},
			}),
		),
	);
	const timeouts: number[] = [];
	const busyTimeouts: number[] = [];
	const probe = observeSqliteBusy(
		(sql, method) =>
			scope.getStore() !== undefined &&
			sql === "BEGIN IMMEDIATE" &&
			method === "exec",
		(timeout) => {
			if (!scope.getStore()) return;
			timeouts.push(timeout);
			onAttempt?.();
		},
		(timeout) => {
			if (scope.getStore()) busyTimeouts.push(timeout);
		},
	);
	return {
		timeouts,
		busyTimeouts,
		restore() {
			probe.restore();
			admission.mockRestore();
		},
	};
}
