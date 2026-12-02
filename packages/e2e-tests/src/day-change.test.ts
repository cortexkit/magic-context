import { expect, test } from "bun:test";
import { repeatIfDayChanged } from "./day-change";

// Local times, so the local calendar day is the one written here whatever the
// machine's time zone.
const beforeMidnight = () => new Date(2026, 11, 1, 23, 59, 50);
const afterMidnight = () => new Date(2026, 11, 2, 0, 0, 5);
const nextMidnight = () => new Date(2026, 11, 3, 0, 0, 5);

/**
 * A clock that reads `current`, and a block that records each run, can move
 * the clock, and throws `failures[run - 1]` when one is given for that run.
 */
function setup(moves: Array<(() => Date) | undefined>, failures: Array<Error | undefined> = []) {
    let current = beforeMidnight();
    const runs: number[] = [];
    const block = async () => {
        runs.push(runs.length + 1);
        const move = moves[runs.length - 1];
        if (move) current = move();
        const failure = failures[runs.length - 1];
        if (failure) throw failure;
        return `run ${runs.length}`;
    };
    return { runs, block, now: () => current };
}

/** The error `repeatIfDayChanged` rejects with, or undefined when it resolves. */
async function rejection(promise: Promise<unknown>): Promise<unknown> {
    try {
        await promise;
    } catch (error) {
        return error;
    }
    return undefined;
}

test("a block during which the day does not change runs once", async () => {
    const { runs, block, now } = setup([undefined, undefined]);
    expect(await repeatIfDayChanged(block, now)).toBe("run 1");
    expect(runs).toEqual([1]);
});

test("a block during which the day changes runs again and the second result is returned", async () => {
    const { runs, block, now } = setup([afterMidnight, undefined]);
    expect(await repeatIfDayChanged(block, now)).toBe("run 2");
    expect(runs).toEqual([1, 2]);
});

test("a day change during the second run too fails instead of running a third time", async () => {
    const { runs, block, now } = setup([afterMidnight, nextMidnight, undefined]);
    await expect(repeatIfDayChanged(block, now)).rejects.toThrow(
        "the local calendar day changed during both runs",
    );
    expect(runs).toEqual([1, 2]);
});

test("a block that throws while the day changes runs again and its passing result is returned", async () => {
    const { runs, block, now } = setup([afterMidnight, undefined], [new Error("bytes differ")]);
    expect(await repeatIfDayChanged(block, now)).toBe("run 2");
    expect(runs).toEqual([1, 2]);
});

test("a block that throws on one day runs once and its error is rethrown unchanged", async () => {
    const failure = new Error("bytes differ");
    const { runs, block, now } = setup([undefined, undefined], [failure]);
    expect(await rejection(repeatIfDayChanged(block, now))).toBe(failure);
    expect(runs).toEqual([1]);
});

test("a block that throws in both runs with a day change in each rethrows the second error", async () => {
    const first = new Error("first run differs");
    const second = new Error("second run differs");
    const { runs, block, now } = setup([afterMidnight, nextMidnight, undefined], [first, second]);
    expect(await rejection(repeatIfDayChanged(block, now))).toBe(second);
    expect(runs).toEqual([1, 2]);
});

test("a second run that throws on one day rethrows its own error", async () => {
    const second = new Error("second run differs");
    const { runs, block, now } = setup([afterMidnight, undefined], [undefined, second]);
    expect(await rejection(repeatIfDayChanged(block, now))).toBe(second);
    expect(runs).toEqual([1, 2]);
});

test("the default clock is the machine's local time", async () => {
    let runs = 0;
    expect(
        await repeatIfDayChanged(async () => {
            runs += 1;
            return "done";
        }),
    ).toBe("done");
    // The real clock can cross midnight during this test, which is the case
    // the helper exists for.
    expect([1, 2]).toContain(runs);
});
