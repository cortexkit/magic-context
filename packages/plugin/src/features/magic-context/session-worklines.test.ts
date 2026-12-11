import { afterAll, describe, expect, it } from "bun:test";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
    applyWorkline,
    claimMemories,
    createWorklineVisibility,
    joinWorkline,
    leaveWorkline,
    listWorklines,
    releaseMemories,
    renderWorklineAddendum,
    resolveBoundWorkline,
    setWorklineStorePathForTests,
    validateWorklineCategories,
    validateWorklineName,
    WORKLINE_CATEGORY_COUNT,
    worklineOwningMemory,
    worklineProjectKey,
} from "./session-worklines";

const PROJECT = "/repo/project";
const FIVE = ["Alpha", "Beta", "Gamma", "Delta", "Epsilon"];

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

    it("worklineProjectKey normalizes separators and case so one directory has one key", () => {
        expect(worklineProjectKey("G:\\Temp\\Task")).toBe(worklineProjectKey("g:/temp/task"));
    });

    it.serial(
        "apply creates the lane, binds the session and writes the store",
        store((file) => {
            expect(
                applyWorkline({
                    directory: PROJECT,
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
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "lane", categories: FIVE });
            const again = applyWorkline({
                directory: PROJECT,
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
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "lane", categories: FIVE });
            expect(joinWorkline({ directory: PROJECT, sessionId: "s2", name: "lane" })).toContain(
                "Bound this session",
            );
            expect(resolveBoundWorkline(PROJECT, "s2")?.name).toBe("lane");
            expect(joinWorkline({ directory: PROJECT, sessionId: "s3", name: "nope" })).toContain(
                "no workline named 'nope'",
            );
        }),
    );

    it.serial(
        "leave unbinds the session and keeps the lane and its claims",
        store((file) => {
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "lane", categories: FIVE });
            claimMemories({ directory: PROJECT, sessionId: "s1", ids: [7] });
            expect(leaveWorkline({ directory: PROJECT, sessionId: "s1" })).toContain(
                "Left workline 'lane'",
            );
            expect(resolveBoundWorkline(PROJECT, "s1")).toBeNull();
            const saved = JSON.parse(readFileSync(file, "utf8"));
            const entry = saved.projects[worklineProjectKey(PROJECT)];
            expect(entry.worklines.lane).toBeDefined();
            expect(entry.claims["7"]).toBe("lane");
            expect(leaveWorkline({ directory: PROJECT, sessionId: "s1" })).toContain("not bound");
        }),
    );

    it.serial(
        "a session in a subdirectory shares the parent directory's lanes and binds under the parent key",
        store((file) => {
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "lane", categories: FIVE });
            expect(resolveBoundWorkline(join(PROJECT, "packages", "app"), "s1")?.name).toBe("lane");
            expect(
                joinWorkline({ directory: join(PROJECT, "sub"), sessionId: "s9", name: "lane" }),
            ).toContain("Bound this session");
            const saved = JSON.parse(readFileSync(file, "utf8"));
            expect(saved.projects[worklineProjectKey(PROJECT)].bindings.s9).toBe("lane");
            expect(saved.projects[worklineProjectKey(join(PROJECT, "sub"))]).toBeUndefined();
        }),
    );

    it.serial(
        "an unrelated directory is not drawn into a registered project",
        store(() => {
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "lane", categories: FIVE });
            expect(resolveBoundWorkline("/elsewhere", "s1")).toBeNull();
        }),
    );

    it.serial(
        "claim requires a bound session and assigns ids to its lane; release hands them back",
        store(() => {
            expect(claimMemories({ directory: PROJECT, sessionId: "s1", ids: [1] })).toContain(
                "not bound",
            );
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "lane", categories: FIVE });
            expect(claimMemories({ directory: PROJECT, sessionId: "s1", ids: [1, 2] })).toContain(
                "Assigned 2 memories to workline 'lane'",
            );
            expect(releaseMemories({ directory: PROJECT, ids: [1, 2, 3] })).toContain(
                "Released 2 of 3",
            );
            expect(releaseMemories({ directory: PROJECT, ids: [1] })).toContain("Released 0 of 1");
        }),
    );

    it.serial(
        "list names every lane, its categories, the claimed count and the caller's lane",
        store(() => {
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "one", categories: FIVE });
            applyWorkline({
                directory: PROJECT,
                sessionId: "s2",
                name: "two",
                categories: ["a", "b", "c", "d", "e"],
            });
            claimMemories({ directory: PROJECT, sessionId: "s1", ids: [10, 11] });
            const text = listWorklines(join(PROJECT, "sub"), "s2");
            expect(text).toContain("Worklines in this project (2)");
            expect(text).toContain(`- one: ${lanes(FIVE)} (2 claimed)`);
            expect(text).toContain(`- two: a / b / c / d / e (0 claimed)  <- this session`);
            expect(listWorklines(PROJECT, "s3")).toContain("not bound to a workline");
            expect(listWorklines("/nowhere", "s1")).toContain("no worklines yet");
        }),
    );

    const memory = (id: number, sourceSessionId: string | null) => ({ id, sourceSessionId });

    it.serial(
        "an unbound session sees every memory",
        store(() => {
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "lane", categories: FIVE });
            const visible = createWorklineVisibility(resolveBoundWorkline(PROJECT, "s-other"));
            expect(visible(memory(1, "s1"))).toBe(true);
        }),
    );

    it.serial(
        "a bound session hides other lanes' memories and keeps shared and own ones",
        store(() => {
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "one", categories: FIVE });
            applyWorkline({ directory: PROJECT, sessionId: "s2", name: "two", categories: FIVE });
            claimMemories({ directory: PROJECT, sessionId: "s1", ids: [100] });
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
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "one", categories: FIVE });
            applyWorkline({ directory: PROJECT, sessionId: "s2", name: "two", categories: FIVE });
            claimMemories({ directory: PROJECT, sessionId: "s2", ids: [200] });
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
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "one", categories: FIVE });
            applyWorkline({ directory: PROJECT, sessionId: "s2", name: "two", categories: FIVE });
            expect(
                createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(memory(300, "s1")),
            ).toBe(false);
            leaveWorkline({ directory: PROJECT, sessionId: "s1" });
            expect(
                createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(memory(300, "s1")),
            ).toBe(true);
        }),
    );

    it.serial(
        "renderWorklineAddendum names the lane, its categories and the withheld count with correct plurals",
        store(() => {
            applyWorkline({ directory: PROJECT, sessionId: "s1", name: "lane", categories: FIVE });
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
                    directory: PROJECT,
                    sessionId: "s1",
                    name: "lane",
                    categories: FIVE,
                });
                expect(refused).toContain("unreadable");
                expect(refused).toContain("nothing was changed");
                expect(
                    joinWorkline({ directory: PROJECT, sessionId: "s1", name: "lane" }),
                ).toContain("unreadable");
                expect(claimMemories({ directory: PROJECT, sessionId: "s1", ids: [1] })).toContain(
                    "unreadable",
                );
                expect(readFileSync(file, "utf8")).toBe("{ this is not json");
            }),
        );
    });
    describe("ownership changes and helper", () => {
        it(
            "when the author joins another lane its earlier memories follow it",
            store((file) => {
                applyWorkline({
                    directory: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                applyWorkline({
                    directory: PROJECT,
                    sessionId: "s2",
                    name: "two",
                    categories: FIVE,
                });
                joinWorkline({ directory: PROJECT, sessionId: "s3", name: "one" });
                const written = { id: 1, sourceSessionId: "s1" };
                const seenFromTwo = () =>
                    createWorklineVisibility(resolveBoundWorkline(PROJECT, "s2"))(written);
                const seenFromOne = () =>
                    createWorklineVisibility(resolveBoundWorkline(PROJECT, "s3"))(written);
                expect(seenFromTwo()).toBe(false);
                expect(seenFromOne()).toBe(true);
                joinWorkline({ directory: PROJECT, sessionId: "s1", name: "two" });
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
                    directory: PROJECT,
                    sessionId: "s1",
                    name: "one",
                    categories: FIVE,
                });
                expect(worklineOwningMemory(PROJECT, { id: 5, sourceSessionId: "s1" })).toBe("one");
                expect(worklineOwningMemory(PROJECT, { id: 5, sourceSessionId: null })).toBeNull();
                claimMemories({ directory: PROJECT, sessionId: "s1", ids: [5], workline: "one" });
                expect(worklineOwningMemory(PROJECT, { id: 5, sourceSessionId: null })).toBe("one");
                expect(
                    worklineOwningMemory(join(PROJECT, "sub"), { id: 5, sourceSessionId: null }),
                ).toBe("one");
            }),
        );
    });
});
