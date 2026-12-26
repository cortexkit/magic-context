import { spyOn } from "bun:test";
import * as comparison from "../pi-dispatch-acceptance";

/** Observe the exact comparison without replacing its result or the request's decision. */
export function observePiComparison<T>(request: () => T) {
	const compare = comparison.piCompareDispatch;
	let difference: comparison.PiDispatchDifference | undefined;
	const spy = spyOn(comparison, "piCompareDispatch").mockImplementation(
		(...args) => {
			const result = compare(...args);
			difference = result.difference;
			return result;
		},
	);
	try {
		const result = request();
		return { result, difference };
	} finally {
		spy.mockRestore();
	}
}
