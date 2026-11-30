import { describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { V2_MEMORY_CATEGORIES } from "./constants";

const root = resolve(import.meta.dir, "../../../../../..");
const read = (path: string) => readFileSync(resolve(root, path), "utf8");
const names = [...V2_MEMORY_CATEGORIES];

describe("historian category vocabulary drift", () => {
    it("keeps the source and emitted prompt category headings and tags in sync", () => {
        for (const path of [
            "packages/plugin/src/hooks/magic-context/historian-prompt.source.md",
            "crates/mc-module/testdata/historian-system-prompt.txt",
        ]) {
            const text = read(path);
            expect([...text.matchAll(/^#### `([A-Z][A-Z0-9_]*)`$/gm)].map((m) => m[1])).toEqual(
                names,
            );
            expect([...text.matchAll(/^<([A-Z][A-Z0-9_]*)>$/gm)].map((m) => m[1])).toEqual(names);
        }
    });

    // The module has no category list of its own: it takes a session's categories
    // from its memory pack. The plugin's list must therefore match the fact
    // categories of the coding pack the module ships, in the pack's order.
    it("keeps the module's bundled coding pack in sync", () => {
        const pack = JSON.parse(read("crates/mc-module/profiles/memory-swe/manifest.json")) as {
            body: { categories: { tag: string; stream: string; render_order: number }[] };
        };
        const facts = pack.body.categories
            .filter((category) => category.stream === "fact")
            .sort((left, right) => left.render_order - right.render_order)
            .map((category) => category.tag);
        expect(facts).toEqual(names);
    });

    it("uses the shared list in both ctx_memory schema enums", () => {
        const source = read("packages/plugin/src/tools/ctx-memory/tools.ts");
        const enumExpressions = [
            ...source.matchAll(/category: tool\.schema\s*\.enum\(([^)]+)\)/g),
        ].map((match) => match[1]);
        expect(enumExpressions).toEqual(["[...V2_MEMORY_CATEGORIES]", "[...V2_MEMORY_CATEGORIES]"]);
        expect(source).toContain('category: { type: "enum", values: V2_MEMORY_CATEGORIES }');
    });

    it("uses the shared PROJECT_RULES identity in the directive guard", () => {
        expect(names[0]).toBe("PROJECT_RULES");
        const source = read(
            "packages/plugin/src/features/magic-context/dreamer/memory-claim-safety.ts",
        );
        expect(source).toMatch(/if \(category !== V2_MEMORY_CATEGORIES\[0\]\) return false;/);
    });

    it("uses the shared category order in both injection priority lookups", () => {
        const source = read("packages/plugin/src/hooks/magic-context/inject-compartments.ts");
        const lookups = [...source.matchAll(/(?:left|right)Priority = (\w+)\.indexOf\(/g)].map(
            (match) => match[1],
        );
        expect(lookups).toEqual(["V2_MEMORY_CATEGORIES", "V2_MEMORY_CATEGORIES"]);
    });
});
