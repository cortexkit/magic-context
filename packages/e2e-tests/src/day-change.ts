/**
 * OpenCode 2 adds a "Today's date is now: <day>" developer message to the
 * first request it sends on a new calendar day. Two requests compared byte for
 * byte (from two host runs, or from turns of one run) then differ only because
 * midnight passed between them. A test wraps the part that produces both sides
 * of such a comparison in `repeatIfDayChanged`, so a run that crosses midnight
 * is repeated, and the comparison reads the repeat, whose sides all ran on one
 * day.
 *
 * The block must be repeatable: each run has to start from the same state, for
 * example by restoring saved stores before it starts a host.
 */

/** The local calendar day of `now()`, as `Date.prototype.toDateString` names it. */
function localDay(now: () => Date): string {
    return now().toDateString();
}

/**
 * Runs `block` and returns its result. When the local calendar day at the end
 * of the run differs from the day at its start, runs `block` once more and
 * returns that result instead. Midnight can pass at most once during a test,
 * so a day change during the second run too throws.
 *
 * A block may also throw, for example when it compares bytes inline. If it
 * throws and the day changed during it, the second run's outcome (its result
 * or its error) is the helper's outcome. If it throws and the day did not
 * change, the error is rethrown unchanged without a second run. A second run
 * that throws is rethrown as it is, whether or not the day changed again: its
 * own error says more than the day-change error would.
 *
 * `now` is the clock; tests of this helper inject one.
 */
export async function repeatIfDayChanged<T>(
    block: () => Promise<T>,
    now: () => Date = () => new Date(),
): Promise<T> {
    for (let attempt = 1; attempt <= 2; attempt += 1) {
        const day = localDay(now);
        let result: T;
        try {
            result = await block();
        } catch (error) {
            if (attempt === 2 || localDay(now) === day) throw error;
            continue;
        }
        if (localDay(now) === day) return result;
    }
    throw new Error(
        "the local calendar day changed during both runs of a block that runs again after midnight; midnight passes only once in a test",
    );
}
