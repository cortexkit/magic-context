import { expect, test } from "bun:test";
import { generateFuzzSession, runFuzzSession } from "./__tests__/fold-replay-fuzz";

// Random sessions with instruction rows, folds, summaries, restarts and database
// errors. The seeds are fixed, so a failure names a session that shows it every
// time.
const FROM = 1;
const PER_TEST = 5;
for (let from = FROM; from < FROM + 4 * PER_TEST; from += PER_TEST)
    test(`fold fuzz, seeds ${from} to ${from + PER_TEST - 1}: a pass without permission only adds to the last request`, async () => {
        const problems: string[] = [];
        for (let seed = from; seed < from + PER_TEST; seed++)
            for (const problem of await runFuzzSession(generateFuzzSession(seed)))
                problems.push(
                    `seed ${seed}, pass ${problem.pass}: ${problem.kind} ${problem.detail}`,
                );
        expect(problems).toEqual([]);
    }, 60000);
