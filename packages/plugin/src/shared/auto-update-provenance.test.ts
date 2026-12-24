import { describe, expect, test } from "bun:test";
import { type AutoUpdateCheckState, isUpdaterPinnedSpec } from "./auto-update-provenance";

describe("whether the updater wrote an entry", () => {
    const state: AutoUpdateCheckState = {
        settingsFiles: {
            "/a.json": { written: "x@3", former: "x@2" },
            "/b.json": { written: "x@4" },
        },
        updaterPinnedSpec: "x@1",
        updaterPinnedAt: 1,
    };

    test("a file's own note decides, also with the entry from before an unfinished change", () => {
        const inFile = (spec: string, file: string) => isUpdaterPinnedSpec(state, spec, file);
        expect(inFile("x@3", "/a.json")).toBe(true);
        expect(inFile("x@2", "/a.json")).toBe(true);
        expect(inFile("x@4", "/a.json")).toBe(false);
        expect(inFile("x@1", "/a.json")).toBe(false);
    });

    test("a file without a note goes by the older common one", () => {
        expect(isUpdaterPinnedSpec(state, "x@1", "/c.json")).toBe(true);
        expect(isUpdaterPinnedSpec(state, "x@3", "/c.json")).toBe(false);
        expect(isUpdaterPinnedSpec({ updaterPinnedSpec: "x@1" }, "x@1", "/c.json")).toBe(false);
    });

    test("without a file, the note of any file counts", () => {
        for (const spec of ["x@1", "x@2", "x@3", "x@4"]) {
            expect(isUpdaterPinnedSpec(state, spec)).toBe(true);
        }
        expect(isUpdaterPinnedSpec(state, "x@5")).toBe(false);
        expect(isUpdaterPinnedSpec(null, "x@1")).toBe(false);
    });
});
