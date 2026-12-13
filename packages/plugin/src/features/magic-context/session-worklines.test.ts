import { afterAll, describe, expect, it } from "bun:test";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
    applyWorkline,
    claimMemories,
    createWorklineVisibility,
    inheritWorkline,
    joinWorkline,
    leaveWorkline,
    listWorklines,
    recordMemoryAuthorship,
    releaseMemories,
    renderWorklineAddendum,
    resolveBoundWorkline,
    setWorklineStorePathForTests,
    validateWorklineCategories,
    validateWorklineName,
    WORKLINE_CATEGORY_COUNT,
    worklineOwningMemory,
    worklineProjectKey,
    worklineStoreHooks,
} from "./session-worklines";

const PROJECT = "dir:abc123"; // a project identity (the memories' project_path), never a path
const FIVE = ["ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON"];

/**
 * The store location is one process-wide pointer, so every case that touches
 * the store redirects it to a file of its own and restores it afterwards. The
 * cases run one at a time (`it.serial`) because two concurrent cases would
 * overwrite each other's pointer; pure validation cases take no store at all.
 */
const root = join(tmpdir(), `mc-worklines-${process.pid}-${Date.now()}`);
let caseIndex = 0;

function store<T>(body: (file: string) => T): () => T {
    return () => {
        const file = join(root, String(++caseIndex), "worklines.json");
        setWorklineStorePathForTests(file);
        try {
            return body(file);
        } finally {
            setWorklineStorePathForTests(null);
        }
    };
}

const lanes = (names: string[]) => names.join(" / ");

afterAll(() => {
    rmSync(root, { recursive: true, force: true });
});

describe.serial("session-worklines", () => {
    it("validateWorklineName accepts a trimmed name and rejects blank, non-string and overlong ones", () => {
        expect(validateWorklineName("  lane one  ")).toBeNull();
        expect(validateWorklineName("   ")).toContain("must not be empty");
        expect(validateWorklineName(42)).toContain("must be a string");
        expect(validateWorklineName("x".repeat(65))).toContain("at most 64");
    });

    it("validateWorklineCategories requires exactly five distinct non-empty names", () => {
        expect(validateWorklineCategories(FIVE)).toEqual(FIVE);
        expect(validateWorklineCategories(FIVE.slice(0, 4))).toContain(
            `exactly ${WORKLINE_CATEGORY_COUNT}`,
        );
        expect(validateWorklineCategories([...FIVE, "six"])).toContain(
            `exactly ${WORKLINE_CATEGORY_COUNT}`,
        );
        expect(validateWorklineCategories(["A", "A", "B", "C", "D"])).toContain("repeated");
        expect(validateWorklineCategories(["A", "", "B", "C", "D"])).toContain("must not be empty");
    });

    it("worklineProjectKey is the project identity verbatim (the memory rows' project_path)", () => {
        expect(worklineProjectKey("dir:56da0fae1a6b")).toBe("dir:56da0fae1a6b");
    });

    it.serial(
        "apply creates the lane, binds the session and writes the store",
        store((file) => {
            expect(
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "lane",
                    categories: FIVE,
                }),
            ).toContain("Created and bound");
            expect(resolveBoundWorkline(PROJECT, "s1")?.name).toBe("lane");
            expect(resolveBoundWorkline(PROJECT, "s1")?.workline.categories).toEqual(FIVE);
            expect(existsSync(file)).toBe(true);
        }),
    );

    it.serial(
        "a second apply with the same name is refused and points at join",
        store(() => {
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            const again = applyWorkline({
                projectPath: PROJECT,
                sessionId: "s2",
                name: "lane",
                categories: FIVE,
            });
            expect(again).toContain("already exists");
            expect(again).toContain('action="join"');
            expect(resolveBoundWorkline(PROJECT, "s2")).toBeNull();
        }),
    );

    it.serial(
        "join binds another session to the same lane; an unknown lane is refused",
        store(() => {
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            expect(joinWorkline({ projectPath: PROJECT, sessionId: "s2", name: "lane" })).toContain(
                "Bound this session",
            );
            expect(resolveBoundWorkline(PROJECT, "s2")?.name).toBe("lane");
            expect(joinWorkline({ projectPath: PROJECT, sessionId: "s3", name: "nope" })).toContain(
                "no workline named 'nope'",
            );
        }),
    );

    it.serial(
        "leave unbinds the session and keeps the lane and its claims",
        store((file) => {
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [7] });
            expect(leaveWorkline({ projectPath: PROJECT, sessionId: "s1" })).toContain(
                "Left workline 'lane'",
            );
            expect(resolveBoundWorkline(PROJECT, "s1")).toBeNull();
            const saved = JSON.parse(readFileSync(file, "utf8"));
            const entry = saved.projects[worklineProjectKey(PROJECT)];
            expect(entry.worklines.lane).toBeDefined();
            expect(entry.claims["7"]).toBe("lane");
            expect(leaveWorkline({ projectPath: PROJECT, sessionId: "s1" })).toContain("not bound");
        }),
    );

    it.serial(
        "lanes are keyed by the project identity, so every session that resolves to it finds the lane",
        store((file) => {
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            expect(resolveBoundWorkline(PROJECT, "s1")?.projectKey).toBe(PROJECT);
            expect(joinWorkline({ projectPath: PROJECT, sessionId: "s9", name: "lane" })).toContain(
                "Bound this session",
            );
            const saved = JSON.parse(readFileSync(file, "utf8"));
            expect(saved.projects[PROJECT].bindings.s9).toBe("lane");
        }),
    );

    it.serial(
        "another project identity is not drawn into a registered one",
        store(() => {
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            expect(resolveBoundWorkline("dir:other", "s1")).toBeNull();
        }),
    );

    it.serial(
        "claim requires a bound session and assigns ids to its lane; release hands them back",
        store((file) => {
            expect(
                applyWorkline({
                    projectPath: "  ",
                    sessionId: "s1",
                    name: "lane",
                    categories: FIVE,
                }),
            ).toContain("could not resolve the project identity");
            // Refused before any write: the store file is never created.
            expect(existsSync(file)).toBe(false);
        }),
    );

    it.serial(
        "a blank project identity is refused and leaves no store key behind",
        store((file) => {
            expect(
                applyWorkline({
                    projectPath: "  ",
                    sessionId: "s1",
                    name: "lane",
                    categories: FIVE,
                }),
            ).toContain("could not resolve the project identity");
            // Refused before any write: the store file is never created.
            expect(existsSync(file)).toBe(false);
        }),
    );

    it.serial(
        "a forked session inherits its parent's binding and authorship; a parent with neither passes nothing on",
        store((file) => {
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "parent",
                name: "lane",
                categories: FIVE,
            });
            recordMemoryAuthorship({ projectPath: PROJECT, sessionId: "parent" });
            expect(
                inheritWorkline({
                    projectPath: PROJECT,
                    parentSessionId: "parent",
                    sessionId: "child",
                }),
            ).toEqual({ workline: "lane", authored: true });
            const entry = JSON.parse(readFileSync(file, "utf8")).projects[PROJECT];
            expect(entry.bindings).toEqual({ parent: "lane", child: "lane" });
            expect(entry.authorLanes).toEqual({ parent: "lane", child: "lane" });
            // The parent leaving afterwards does not take the fork's binding with it.
            leaveWorkline({ projectPath: PROJECT, sessionId: "parent" });
            expect(resolveBoundWorkline(PROJECT, "child")?.name).toBe("lane");
            // Nothing to inherit: no binding is invented.
            expect(
                inheritWorkline({
                    projectPath: PROJECT,
                    parentSessionId: "stranger",
                    sessionId: "child2",
                }),
            ).toBeNull();
            expect(resolveBoundWorkline(PROJECT, "child2")).toBeNull();
        }),
    );

    it.serial(
        "claim requires a bound session and assigns ids to its lane; release hands them back",
        store(() => {
            expect(claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [1] })).toContain(
                "not bound",
            );
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            expect(claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [1, 2] })).toContain(
                "Assigned 2 memories to workline 'lane'",
            );
            expect(
                releaseMemories({ projectPath: PROJECT, sessionId: "s1", ids: [1, 2, 3] }),
            ).toContain("Released 2 of 3");
            expect(releaseMemories({ projectPath: PROJECT, ids: [1] })).toContain(
                "Released 0 of 1",
            );
        }),
    );

    it.serial(
        "list names every lane, its categories, the claimed count and the caller's lane",
        store(() => {
            applyWorkline({ projectPath: PROJECT, sessionId: "s1", name: "one", categories: FIVE });
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s2",
                name: "two",
                categories: ["A", "B", "C", "D", "E"],
            });
            claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [10, 11] });
            const text = listWorklines(PROJECT, "s2");
            expect(text).toContain("Worklines in this project (2)");
            expect(text).toContain(`- one: ${lanes(FIVE)} (2 claimed)`);
            expect(text).toContain(`- two: A / B / C / D / E (0 claimed)  <- this session`);
            expect(listWorklines(PROJECT, "s3")).toContain("not bound to a workline");
            expect(listWorklines("/nowhere", "s1")).toContain("no worklines yet");
        }),
    );

    const memory = (id: number, sourceSessionId: string | null) => ({ id, sourceSessionId });

    it.serial(
        "an unbound session sees every memory",
        store(() => {
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            const visible = createWorklineVisibility(resolveBoundWorkline(PROJECT, "s-other"));
            expect(visible(memory(1, "s1"))).toBe(true);
        }),
    );

    it.serial(
        "a bound session hides other lanes' memories and keeps shared and own ones",
        store(() => {
            applyWorkline({ projectPath: PROJECT, sessionId: "s1", name: "one", categories: FIVE });
            applyWorkline({ projectPath: PROJECT, sessionId: "s2", name: "two", categories: FIVE });
            claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [100] });
            const visible = createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"));
            expect(visible(memory(100, null))).toBe(false); // explicit claim → lane one
            expect(visible(memory(101, "s1"))).toBe(false); // author currently in lane one
            expect(visible(memory(102, "s2"))).toBe(true); // author currently in lane two (own)
            expect(visible(memory(103, "s-unbound"))).toBe(true); // author unbound → shared
            expect(visible(memory(104, null))).toBe(true); // no author → shared
        }),
    );

    it.serial(
        "an explicit claim outranks the author's binding",
        store(() => {
            applyWorkline({ projectPath: PROJECT, sessionId: "s1", name: "one", categories: FIVE });
            applyWorkline({ projectPath: PROJECT, sessionId: "s2", name: "two", categories: FIVE });
            claimMemories({ projectPath: PROJECT, sessionId: "s2", ids: [200] });
            expect(
                createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(memory(200, "s1")),
            ).toBe(true);
            expect(
                createWorklineVisibility(resolveBoundWorkline(PROJECT, "s1"))(memory(200, "s1")),
            ).toBe(false);
        }),
    );

    it.serial(
        "a memory whose author left its lane becomes shared again",
        store(() => {
            applyWorkline({ projectPath: PROJECT, sessionId: "s1", name: "one", categories: FIVE });
            applyWorkline({ projectPath: PROJECT, sessionId: "s2", name: "two", categories: FIVE });
            expect(
                createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(memory(300, "s1")),
            ).toBe(false);
            leaveWorkline({ projectPath: PROJECT, sessionId: "s1" });
            expect(
                createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(memory(300, "s1")),
            ).toBe(true);
        }),
    );

    it.serial(
        "renderWorklineAddendum names the lane, its categories and the withheld count with correct plurals",
        store(() => {
            applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            const bound = resolveBoundWorkline(PROJECT, "s1")!;
            const one = renderWorklineAddendum(bound, 1);
            expect(one).toContain("<memory-workline>");
            expect(one).toContain("workline 'lane'");
            expect(one).toContain("1 memory belongs to other worklines and is not shown");
            expect(one).toContain(FIVE.join(", "));
            const many = renderWorklineAddendum(bound, 3);
            expect(many).toContain("3 memories belong to other worklines and are not shown");
            expect(many).toContain("ctx_workline");
        }),
    );

    describe("fail-open", () => {
        it("resolveBoundWorkline returns null for a missing directory or session instead of throwing", () => {
            expect(resolveBoundWorkline(undefined, "s1")).toBeNull();
            expect(resolveBoundWorkline("/repo/project", undefined)).toBeNull();
            expect(resolveBoundWorkline("", "s1")).toBeNull();
        });
    });
    describe("damaged store", () => {
        it(
            "a corrupt store hides every lane for reads and refuses every write without touching the file",
            store((file) => {
                mkdirSync(dirname(file), { recursive: true });
                writeFileSync(file, "{ this is not json", "utf8");
                expect(resolveBoundWorkline(PROJECT, "s1")).toBeNull();
                expect(listWorklines(PROJECT, "s1")).toContain("no worklines yet");
                const refused = applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "lane",
                    categories: FIVE,
                });
                expect(refused).toContain("unreadable");
                expect(refused).toContain("nothing was changed");
                expect(
                    joinWorkline({ projectPath: PROJECT, sessionId: "s1", name: "lane" }),
                ).toContain("unreadable");
                expect(
                    claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [1] }),
                ).toContain("unreadable");
                expect(readFileSync(file, "utf8")).toBe("{ this is not json");
            }),
        );
    });
    describe("concurrent writers", () => {
        it(
            "a lane another process adds inside the read-write window survives this call's write",
            store((file) => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                const key = worklineProjectKey(PROJECT);
                // Act as a second Pi process that binds s3 to a new lane after this
                // call read the store and before it writes.
                worklineStoreHooks.betweenReadAndWrite = () => {
                    worklineStoreHooks.betweenReadAndWrite = undefined;
                    const fresh = JSON.parse(readFileSync(file, "utf8"));
                    fresh.projects[key].worklines.OTHER = {
                        name: "OTHER",
                        categories: FIVE,
                        createdAt: 1,
                    };
                    fresh.projects[key].bindings.s3 = "OTHER";
                    writeFileSync(file, JSON.stringify(fresh), "utf8");
                };
                expect(
                    applyWorkline({
                        projectPath: PROJECT,
                        sessionId: "s2",
                        name: "two",
                        categories: FIVE,
                    }),
                ).toContain("Created and bound workline 'two'");
                const saved = JSON.parse(readFileSync(file, "utf8")).projects[key];
                expect(Object.keys(saved.worklines).sort()).toEqual(["OTHER", "one", "two"]);
                expect(saved.bindings).toEqual({ s1: "one", s2: "two", s3: "OTHER" });
            }),
        );

        it(
            "gives up with an error instead of overwriting when the store changes on every attempt",
            store((file) => {
                let raced = 0;
                worklineStoreHooks.betweenReadAndWrite = () => {
                    raced += 1;
                    mkdirSync(dirname(file), { recursive: true });
                    writeFileSync(
                        file,
                        `${existsSync(file) ? readFileSync(file, "utf8") : ""} `,
                        "utf8",
                    );
                };
                try {
                    const result = applyWorkline({
                        projectPath: PROJECT,
                        sessionId: "s9",
                        name: "nine",
                        categories: FIVE,
                    });
                    // Either refusal is right: the file changed under us, or the
                    // siblingu0027s write made it unreadable. What matters is that
                    // this call never replaced it.
                    expect(result).toMatch(/kept changing|unreadable/);
                    expect(result).toContain("nothing was changed");
                    expect(raced).toBeGreaterThanOrEqual(1);
                } finally {
                    worklineStoreHooks.betweenReadAndWrite = undefined;
                }
                expect(listWorklines(PROJECT, "s9")).toContain("no worklines yet");
            }),
        );
    });

    describe("ownership changes and helper", () => {
        it(
            "a memory stays with the lane it was written in after its author leaves",
            store(() => {
                // Live fire exposed this: cleaning up a test session's binding
                // silently shared every memory that session had written. Ownership
                // is pinned at write time, not read from the author's current binding.
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s-author",
                    name: "front",
                    categories: FIVE,
                });
                expect(
                    recordMemoryAuthorship({ projectPath: PROJECT, sessionId: "s-author" }),
                ).toContain("Recorded authorship in workline 'front'");
                const written = memory(31, "s-author");
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s-other",
                    name: "engine",
                    categories: FIVE,
                });
                expect(
                    createWorklineVisibility(resolveBoundWorkline(PROJECT, "s-other"))(written),
                ).toBe(false);
                leaveWorkline({ projectPath: PROJECT, sessionId: "s-author" });
                expect(resolveBoundWorkline(PROJECT, "s-author")).toBeNull();
                expect(worklineOwningMemory(PROJECT, written)).toBe("front");
                expect(
                    createWorklineVisibility(resolveBoundWorkline(PROJECT, "s-other"))(written),
                ).toBe(false);
                expect(
                    createWorklineVisibility(resolveBoundWorkline(PROJECT, "s-author"))(written),
                ).toBe(true);
                // The record is not an obstacle to a deliberate hand-over: an
                // explicit claim still wins, and a shared author stays shared.
                expect(
                    recordMemoryAuthorship({ projectPath: PROJECT, sessionId: "s-shared" }),
                ).toContain("not bound");
                expect(worklineOwningMemory(PROJECT, memory(32, "s-shared"))).toBeNull();
            }),
        );
        it(
            "when the author joins another lane its earlier memories follow it",
            store((file) => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s2",
                    name: "two",
                    categories: FIVE,
                });
                joinWorkline({ projectPath: PROJECT, sessionId: "s3", name: "one" });
                const written = { id: 1, sourceSessionId: "s1" };
                const seenFromTwo = () =>
                    createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(written);
                const seenFromOne = () =>
                    createWorklineVisibility(resolveBoundWorkline(PROJECT, "s3"))(written);
                expect(seenFromTwo()).toBe(false);
                expect(seenFromOne()).toBe(true);
                joinWorkline({ projectPath: PROJECT, sessionId: "s1", name: "two" });
                expect(seenFromTwo()).toBe(true);
                expect(seenFromOne()).toBe(false);
                void file;
            }),
        );

        it(
            "worklineOwningMemory names the lane of a memory or null when shared",
            store(() => {
                expect(worklineOwningMemory(PROJECT, { id: 5, sourceSessionId: "s9" })).toBeNull();
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                expect(worklineOwningMemory(PROJECT, { id: 5, sourceSessionId: "s1" })).toBe("one");
                expect(worklineOwningMemory(PROJECT, { id: 5, sourceSessionId: null })).toBeNull();
                claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [5], workline: "one" });
                expect(worklineOwningMemory(PROJECT, { id: 5, sourceSessionId: null })).toBe("one");
                expect(worklineOwningMemory(PROJECT, { id: 5, sourceSessionId: null })).toBe("one");
            }),
        );
    });

    /**
     * Adversarial edge cases. Ownership is derived from the CURRENT bindings, so
     * these pin what actually happens when a session moves between lanes, when
     * a claim names an id that does not exist, and when the store file is valid
     * JSON but not a workline store.
     */
    describe("ownership across lane changes", () => {
        it(
            "a memory written in lane A moves to lane B when its author leaves A and joins B (ownership follows the author's current lane, not the lane at write time)",
            store(() => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "A",
                    categories: FIVE,
                });
                // Written while s1 is in A: owned by A.
                const written = memory(1, "s1");
                expect(worklineOwningMemory(PROJECT, written)).toBe("A");
                leaveWorkline({ projectPath: PROJECT, sessionId: "s1" });
                // After leave the author is unbound: the memory is shared, not "still A".
                expect(worklineOwningMemory(PROJECT, written)).toBeNull();
                expect(createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(written)).toBe(
                    true,
                );
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s2",
                    name: "B",
                    categories: FIVE,
                });
                joinWorkline({ projectPath: PROJECT, sessionId: "s1", name: "B" });
                // After joining B the same memory is owned by B: lane A no longer sees it.
                expect(worklineOwningMemory(PROJECT, written)).toBe("B");
                joinWorkline({ projectPath: PROJECT, sessionId: "s3", name: "A" });
                const seenFromA = createWorklineVisibility(resolveBoundWorkline(PROJECT, "s3"));
                expect(seenFromA(written)).toBe(false);
                expect(worklineOwningMemory(PROJECT, written)).toBe("B");
                expect(createWorklineVisibility(resolveBoundWorkline(PROJECT, "s1"))(written)).toBe(
                    true,
                );
            }),
        );

        it(
            "two sessions in different lanes each own their writes; a third unbound session sees both",
            store(() => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s2",
                    name: "two",
                    categories: FIVE,
                });
                const fromOne = memory(11, "s1");
                const fromTwo = memory(12, "s2");
                const oneSees = createWorklineVisibility(resolveBoundWorkline(PROJECT, "s1"));
                const twoSees = createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"));
                expect(oneSees(fromOne)).toBe(true);
                expect(oneSees(fromTwo)).toBe(false);
                expect(twoSees(fromOne)).toBe(false);
                expect(twoSees(fromTwo)).toBe(true);
                const unboundSees = createWorklineVisibility(resolveBoundWorkline(PROJECT, "s3"));
                expect(unboundSees(fromOne)).toBe(true);
                expect(unboundSees(fromTwo)).toBe(true);
                expect(resolveBoundWorkline(PROJECT, "s3")).toBeNull();
            }),
        );

        it(
            "an explicit claim overrides the author's lane, and releasing it falls back to the author's lane",
            store(() => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s2",
                    name: "two",
                    categories: FIVE,
                });
                const written = memory(21, "s1");
                expect(worklineOwningMemory(PROJECT, written)).toBe("one");
                expect(
                    claimMemories({ projectPath: PROJECT, sessionId: "s2", ids: [21] }),
                ).toContain("Assigned 1 memory to workline 'two'");
                expect(worklineOwningMemory(PROJECT, written)).toBe("two");
                expect(createWorklineVisibility(resolveBoundWorkline(PROJECT, "s1"))(written)).toBe(
                    false,
                );
                expect(createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(written)).toBe(
                    true,
                );
                // Only the lane holding the claim may release it: lane "one"
                // cannot free lane "two"'s claim, and an unbound session cannot either.
                expect(
                    releaseMemories({ projectPath: PROJECT, sessionId: "s1", ids: [21] }),
                ).toContain("belongs to workline 'two', not 'one'");
                expect(
                    releaseMemories({ projectPath: PROJECT, sessionId: "s-out", ids: [21] }),
                ).toContain("this session is not bound to it");
                expect(worklineOwningMemory(PROJECT, written)).toBe("two");
                expect(
                    releaseMemories({ projectPath: PROJECT, sessionId: "s2", ids: [21] }),
                ).toContain("Released 1 of 1");
                expect(worklineOwningMemory(PROJECT, written)).toBe("one");
                expect(createWorklineVisibility(resolveBoundWorkline(PROJECT, "s1"))(written)).toBe(
                    true,
                );
            }),
        );

        it(
            "claiming a memory id that does not exist records the claim but changes no visibility or list count for real memories",
            store((file) => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s2",
                    name: "two",
                    categories: FIVE,
                });
                const real = memory(31, null); // shared
                const seenFromTwoBefore = createWorklineVisibility(
                    resolveBoundWorkline(PROJECT, "s2"),
                )(real);
                expect(
                    claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [999999] }),
                ).toContain("Assigned 1 memory to workline 'one': 999999");
                const saved = JSON.parse(readFileSync(file, "utf8"));
                const entry = saved.projects[worklineProjectKey(PROJECT)];
                expect(entry.claims["999999"]).toBe("one");
                expect(Object.keys(entry.claims)).toEqual(["999999"]);
                expect(createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(real)).toBe(
                    seenFromTwoBefore,
                );
                expect(seenFromTwoBefore).toBe(true);
                const listed = listWorklines(PROJECT, "s2");
                expect(listed).toContain("- one: " + lanes(FIVE) + " (1 claimed)");
                expect(listed).toContain("- two: " + lanes(FIVE) + " (0 claimed)");
            }),
        );
    });

    describe("project identity", () => {
        it(
            "every session that resolves to the project identity shares its lanes; the store never sees paths",
            store((file) => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "lane",
                    categories: FIVE,
                });
                // A session started from a subdirectory resolves to the SAME identity,
                // so the host hands the store the identity and nothing else.
                expect(
                    joinWorkline({ projectPath: PROJECT, sessionId: "s-sub", name: "lane" }),
                ).toContain("Bound this session to workline 'lane'");
                const saved = JSON.parse(readFileSync(file, "utf8"));
                expect(Object.keys(saved.projects)).toEqual([PROJECT]);
                expect(saved.projects[PROJECT].bindings["s-sub"]).toBe("lane");
                expect(resolveBoundWorkline(PROJECT, "s-sub")?.projectKey).toBe(PROJECT);
            }),
        );

        it(
            "a session on another project cannot join its lane and leaves no entry behind",
            store((file) => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "lane",
                    categories: FIVE,
                });
                const other = "dir:unrelated";
                expect(
                    joinWorkline({ projectPath: other, sessionId: "s-other", name: "lane" }),
                ).toContain("no workline named 'lane'");
                expect(resolveBoundWorkline(other, "s-other")).toBeNull();
                expect(Object.keys(JSON.parse(readFileSync(file, "utf8")).projects)).toEqual([
                    PROJECT,
                ]);
                expect(listWorklines(other, "s-other")).toContain("no worklines yet");
            }),
        );
    });

    describe("store creation", () => {
        it(
            "apply creates the store file when it does not exist, including parent directories",
            store((file) => {
                expect(existsSync(dirname(file))).toBe(false);
                expect(existsSync(file)).toBe(false);
                expect(
                    applyWorkline({
                        projectPath: PROJECT,
                        sessionId: "s1",
                        name: "lane",
                        categories: FIVE,
                    }),
                ).toContain("Created and bound");
                expect(existsSync(file)).toBe(true);
                const saved = JSON.parse(readFileSync(file, "utf8"));
                expect(saved.version).toBe(1);
                expect(Object.keys(saved.projects)).toEqual([worklineProjectKey(PROJECT)]);
            }),
        );
    });

    describe("well-formed JSON that is not a workline store", () => {
        const assertTreatedAsAbsent = (file: string) => {
            const before = readFileSync(file, "utf8");
            expect(resolveBoundWorkline(PROJECT, "s1")).toBeNull();
            expect(listWorklines(PROJECT, "s1")).toContain("no worklines yet");
            const refused = applyWorkline({
                projectPath: PROJECT,
                sessionId: "s1",
                name: "lane",
                categories: FIVE,
            });
            expect(refused).toContain("unreadable");
            expect(refused).toContain("nothing was changed");
            expect(joinWorkline({ projectPath: PROJECT, sessionId: "s1", name: "lane" })).toContain(
                "unreadable",
            );
            expect(leaveWorkline({ projectPath: PROJECT, sessionId: "s1" })).toContain(
                "unreadable",
            );
            expect(claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [1] })).toContain(
                "unreadable",
            );
            expect(releaseMemories({ projectPath: PROJECT, ids: [1] })).toContain("unreadable");
            expect(readFileSync(file, "utf8")).toBe(before);
        };

        it(
            "a store with version 2 is unreadable: reads see no lanes, writes refuse, file untouched",
            store((file) => {
                mkdirSync(dirname(file), { recursive: true });
                writeFileSync(file, JSON.stringify({ version: 2, projects: {} }), "utf8");
                assertTreatedAsAbsent(file);
            }),
        );

        it(
            "a store whose projects is an array is unreadable and refuses writes",
            store((file) => {
                mkdirSync(dirname(file), { recursive: true });
                writeFileSync(file, JSON.stringify({ version: 1, projects: [] }), "utf8");
                assertTreatedAsAbsent(file);
            }),
        );

        it(
            "a store with no version field is unreadable",
            store((file) => {
                mkdirSync(dirname(file), { recursive: true });
                writeFileSync(file, JSON.stringify({ projects: {} }), "utf8");
                assertTreatedAsAbsent(file);
            }),
        );
    });

    describe("name and category validation messages", () => {
        it("validateWorklineName: over 64, whitespace-only and non-string each give a specific reason", () => {
            expect(validateWorklineName("x".repeat(64))).toBeNull();
            expect(validateWorklineName("x".repeat(65))).toBe(
                "Error: 'name' must be at most 64 characters.",
            );
            expect(validateWorklineName("\t\n ")).toBe("Error: 'name' must not be empty.");
            expect(validateWorklineName(123)).toBe("Error: 'name' must be a string.");
            expect(validateWorklineName(null)).toBe("Error: 'name' must be a string.");
            expect(validateWorklineName(undefined)).toBe("Error: 'name' must be a string.");
            expect(validateWorklineName(["lane"])).toBe("Error: 'name' must be a string.");
        });

        it("validateWorklineCategories: lower-case, spaces, non-ASCII and over 48 characters are each refused with the offending name", () => {
            const base = ["ALPHA", "BETA", "GAMMA", "DELTA"];
            expect(validateWorklineCategories([...base, "frontend_routes"])).toBe(
                "Error: category name 'frontend_routes' must be UPPER_SNAKE_CASE (letters, digits, underscores), like the default categories.",
            );
            expect(validateWorklineCategories([...base, "UI RULES"])).toBe(
                "Error: category name 'UI RULES' must be UPPER_SNAKE_CASE (letters, digits, underscores), like the default categories.",
            );
            expect(validateWorklineCategories([...base, "前端路由"])).toBe(
                "Error: category name '前端路由' must be UPPER_SNAKE_CASE (letters, digits, underscores), like the default categories.",
            );
            expect(validateWorklineCategories([...base, "A".repeat(49)])).toBe(
                "Error: category names must be at most 48 characters.",
            );
            expect(validateWorklineCategories([...base, "A".repeat(48)])).toEqual([
                ...base,
                "A".repeat(48),
            ]);
            // A leading digit or underscore is not UPPER_SNAKE_CASE either.
            expect(validateWorklineCategories([...base, "1ROUTE"])).toContain(
                "must be UPPER_SNAKE_CASE",
            );
            expect(validateWorklineCategories([...base, "_ROUTE"])).toContain(
                "must be UPPER_SNAKE_CASE",
            );
            // A non-string element is its own error, before any regex check.
            expect(validateWorklineCategories([...base, 5])).toBe(
                "Error: every category name must be a string.",
            );
        });

        it("validateWorklineCategories: duplicates, 4 and 6 names are refused with the count or the repeated name", () => {
            expect(validateWorklineCategories(["ALPHA", "ALPHA", "BETA", "GAMMA", "DELTA"])).toBe(
                "Error: category name 'ALPHA' is repeated.",
            );
            expect(validateWorklineCategories(["ALPHA", "ALPHA", "B", "C", "D"])).toBe(
                "Error: category name 'ALPHA' is repeated.",
            );
            // Surrounding whitespace is trimmed before the duplicate check.
            expect(validateWorklineCategories(["ALPHA", " ALPHA ", "B", "C", "D"])).toBe(
                "Error: category name 'ALPHA' is repeated.",
            );
            expect(validateWorklineCategories(FIVE.slice(0, 4))).toBe(
                "Error: 'categories' must list exactly 5 names.",
            );
            expect(validateWorklineCategories([...FIVE, "SIX"])).toBe(
                "Error: 'categories' must list exactly 5 names.",
            );
            expect(validateWorklineCategories("ALPHA,BETA,GAMMA,DELTA,EPSILON")).toBe(
                "Error: 'categories' must list exactly 5 names.",
            );
        });

        it(
            "applyWorkline validates too, so a caller that skips the tool cannot widen a lane",
            store(() => {
                // The tool layer rejects first, but the store is the last line: a
                // non-conforming list must never reach the lane's accepted set.
                expect(
                    applyWorkline({
                        projectPath: PROJECT,
                        sessionId: "s1",
                        name: "lane",
                        categories: ["A", "B"],
                    }),
                ).toContain("must list exactly");
                expect(resolveBoundWorkline(PROJECT, "s1")).toBeNull();
                expect(
                    applyWorkline({
                        projectPath: PROJECT,
                        sessionId: "s1",
                        name: "lane",
                        categories: ["A", "B", "C", "D", "lower"],
                    }),
                ).toContain("UPPER_SNAKE_CASE");
                expect(resolveBoundWorkline(PROJECT, "s1")).toBeNull();
            }),
        );
    });

    describe("claim does not silently steal another lane's row", () => {
        it(
            "a claim held by another lane is refused; release by the holder unblocks it",
            store(() => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "a1",
                    name: "lane-a",
                    categories: ["A", "B", "C", "D", "E"],
                });
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "b1",
                    name: "lane-b",
                    categories: ["A", "B", "C", "D", "E"],
                });
                expect(
                    claimMemories({ projectPath: PROJECT, sessionId: "a1", ids: [42] }),
                ).toContain("Assigned");
                const stolen = claimMemories({ projectPath: PROJECT, sessionId: "b1", ids: [42] });
                expect(stolen).toContain("already claimed by 'lane-a'");
                // The holder releases it, then lane-b may take it.
                expect(
                    releaseMemories({ projectPath: PROJECT, sessionId: "a1", ids: [42] }),
                ).toContain("Released");
                expect(
                    claimMemories({ projectPath: PROJECT, sessionId: "b1", ids: [42] }),
                ).toContain("Assigned");
            }),
        );
        it(
            "re-claiming your own id is a no-op that still reports success",
            store(() => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "a1",
                    name: "lane-a",
                    categories: ["A", "B", "C", "D", "E"],
                });
                expect(
                    claimMemories({ projectPath: PROJECT, sessionId: "a1", ids: [7] }),
                ).toContain("Assigned");
                expect(
                    claimMemories({ projectPath: PROJECT, sessionId: "a1", ids: [7] }),
                ).toContain("Assigned");
            }),
        );
    });

    describe("no-op changes do not touch the store", () => {
        it(
            "a binding probe and a release of unclaimed ids leave the file byte-identical",
            store((file) => {
                applyWorkline({
                    projectPath: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                const before = readFileSync(file, "utf8");
                expect(claimMemories({ projectPath: PROJECT, sessionId: "s1", ids: [] })).toContain(
                    "nothing to claim",
                );
                expect(
                    releaseMemories({ projectPath: PROJECT, sessionId: "s1", ids: [1, 2] }),
                ).toContain("Released 0 of 2");
                expect(readFileSync(file, "utf8")).toBe(before);
            }),
        );
    });
});
