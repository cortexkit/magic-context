/// <reference types="bun-types" />

import { expect } from "bun:test";
import { hostTest } from "../src/host-test";
import { spawnSync } from "node:child_process";
import { dirname, sep } from "node:path";
import { TestHarness } from "../src/harness";
import { historianRangeInRequest } from "../src/mock-historian";
import { historianTurnInRequest } from "../src/mock-provider/historian-protocol";
import { OpenCode2TestHarness } from "../src/opencode2-harness";
import { createScenarioHarness, forEachHost } from "../src/scenario-hosts";

const facts = [
    "Release tags must be signed.",
    "The lint configuration must include fixtures.",
    "Generated schemas must be reviewed.",
];

// By default, the historian records selected facts as candidates for a second turn.
// When the second turn is off, it promotes those facts to memories at once.
forEachHost(import.meta.url, "historian facts from retained summaries", (host) => {
    for (const destination of ["promoted memories", "pending candidates"] as const)
    hostTest(`stores the first two facts as ${destination} when the third summary is discarded`, async () => {
        const h = await createScenarioHarness(host, {
            magicContextConfig: {
                execute_threshold_percentage: 40,
                memory: { enabled: true, auto_promote: true },
                ...(destination === "promoted memories" ? { historian: { turn_two: "off" } } : {}),
            },
        });
        const holdTurnTwo = Promise.withResolvers<void>();
        try {
            h.mock.addMatcher((body) =>
                historianTurnInRequest(body) === "turn_two" ? { until: holdTurnTwo.promise } : null,
            );
            let answered = false;
            h.mock.addMatcher((body) => {
                const range = historianRangeInRequest(body);
                if (!range || range.end - range.start < 2 || answered) return null;
                answered = true;
                const bounds = [range.start - 1, range.start, range.start + 1, range.end];
                const compartments = facts
                    .map(
                        (_, i) =>
                            `<compartment start="${bounds[i] + 1}" end="${bounds[i + 1]}" title="History ${i + 1}" importance="50" episode_type="feature"><p1>History summary ${i + 1}.</p1><p2>History ${i + 1}.</p2><p3>Summary ${i + 1}.</p3><p4/></compartment>`,
                    )
                    .join("\n");
                const bullets = facts
                    .map(
                        (fact, i) =>
                            `* [at_compartment=${i + 1} messages=${bounds[i] + 1}] ${fact}`,
                    )
                    .join("\n");
                return {
                    text: `<output><compartments>${compartments}</compartments><facts><PROJECT_RULES>\n${bullets}\n</PROJECT_RULES></facts><unprocessed_from>${range.end + 1}</unprocessed_from></output>`,
                    usage: { input_tokens: 500, output_tokens: 200 },
                };
            });
            const setUsage = (input_tokens: number) =>
                h.mock.setDefault({
                    text: "Acknowledged.",
                    usage: {
                        input_tokens,
                        output_tokens: 20,
                        cache_creation_input_tokens: input_tokens,
                        cache_read_input_tokens: 0,
                    },
                });
            setUsage(1_000);
            const sessionId = await h.createSession();
            for (let i = 1; i <= 10; i++) {
                await h.sendPrompt(sessionId, `Turn ${i}: ${h.ballast(3_000)}`);
            }
            setUsage(90_000);
            await h.sendPrompt(sessionId, "Trigger the historian on the older turns.");
            setUsage(500);
            await h.sendPrompt(sessionId, "Let the pending historian start.");

            const db = h.contextDb();
            await h.waitFor(
                () =>
                    db
                        .prepare(
                            "SELECT discarded_last FROM historian_runs WHERE session_id = ? AND discarded_last = 1",
                        )
                        .get(sessionId),
                {
                    timeoutMs: 30_000,
                    label: "historian completed after discarding its last summary",
                },
            );

            expect(answered).toBe(true);
            expect(
                db
                    .prepare(
                        "SELECT title FROM compartments WHERE session_id = ? ORDER BY sequence",
                    )
                    .all(sessionId),
            ).toEqual([{ title: "History 1" }, { title: "History 2" }]);
            const memories = db
                .prepare("SELECT content FROM memories WHERE source_session_id = ? ORDER BY id")
                .all(sessionId);
            if (destination === "promoted memories") {
                expect(memories).toEqual(facts.slice(0, 2).map((content) => ({ content })));
            } else {
                const candidates = db.prepare(`
                    SELECT f.content, f.state IN ('retryable', 'in_flight') AS pending
                    FROM memory_pending_facts f
                    JOIN memory_publications p ON p.publication_id = f.publication_id
                    WHERE p.source_session_id = ? ORDER BY p.commit_order, f.fact_index
                `).all(sessionId);
                expect(candidates).toEqual(facts.slice(0, 2).map((content) => ({ content, pending: 1 })));
                expect(memories).toEqual([]);
            }

            let pid: number | undefined;
            let root: string;
            if (h instanceof TestHarness) {
                pid = h.opencode.pid;
                root = dirname(h.opencode.env.configDir);
            } else if (h instanceof OpenCode2TestHarness) {
                pid = h.opencode.pid;
                root = h.opencode.root;
            } else {
                throw new Error(`Unexpected host for OpenCode test: ${host}`);
            }
            if (pid === undefined) throw new Error(`No PID reported by ${host}`);
            const lsof = spawnSync("lsof", ["-p", String(pid), "-Fn"], { encoding: "utf8" });
            expect(lsof.status, lsof.stderr).toBe(0);
            const dbPaths = lsof.stdout
                .split("\n")
                .filter((line) => /^n\/.*\.db(?:-(?:wal|shm))?$/.test(line))
                .map((line) => line.slice(1));
            expect(dbPaths).toContain(h.contextDbPath());
            expect(dbPaths.some((path) => /\/opencode\/[^/]+\.db$/.test(path))).toBe(true);
            expect(dbPaths.every((path) => path.startsWith(`${root}${sep}`))).toBe(true);
            console.log(`[${host}] lsof -p ${pid}: ${[...new Set(dbPaths)].join(", ")}`);
        } finally {
            try {
                await h.dispose();
            } finally {
                holdTurnTwo.resolve();
            }
        }
    }, 120_000);
});
