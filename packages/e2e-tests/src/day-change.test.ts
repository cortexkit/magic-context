import { expect, test } from "bun:test";
import { repeatIfDayChanged } from "./day-change";

// Local times, so the local calendar day is the one written here whatever the
// machine's time zone.
const beforeMidnight = () => new Date(2026, 11, 1, 23, 59, 50);
const afterMidnight = () => new Date(2026, 11, 2, 0, 0, 5);
const nextMidnight = () => new Date(2026, 11, 3, 0, 0, 5);

/** A clock that reads `current`, and a block that records each run and can move the clock. */
function setup(moves: Array<(() => Date) | undefined>) {
    let current = beforeMidnight();
    const runs: number[] = [];
    const block = async () => {
        runs.push(runs.length + 1);
        const move = moves[runs.length - 1];
        if (move) current = move();
        return `run ${runs.length}`;
    };
    return { runs, block, now: () => current };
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
