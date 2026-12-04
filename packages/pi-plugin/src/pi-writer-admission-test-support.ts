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
	const scope = new AsyncLocalStorage<boolean>();
	const acquire = sqlite.withAsyncPrivilegedWriter;
	const admission = spyOn(
		sqlite,
		"withAsyncPrivilegedWriter",
	).mockImplementation((db, operation, options) =>
		scope.run(true, () =>
			acquire(db, operation, {
				...options,
				beforeRetry(error) {
					// Recovery can attempt its own writes on the same connection. Keep
					// them nonblocking under the fixture lock, but don't count them as
					// admission. The adapter can also throw to replay the last request.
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
