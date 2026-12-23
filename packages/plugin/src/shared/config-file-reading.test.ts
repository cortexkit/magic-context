import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { locateConfigFile, readJsoncOrNull } from "./jsonc-parser";
import { createTestTempDir } from "./test-temp-dir";

let dir: string;
let cleanup: () => void;

beforeEach(() => {
    ({ dir, cleanup } = createTestTempDir("mc-config-file-reading-"));
});
afterEach(() => cleanup());

function file(name: string, content = ""): string {
    const path = join(dir, name);
    writeFileSync(path, content);
    return path;
}

describe("readJsoncOrNull", () => {
    test.each([
        [
            "an object with comments and trailing commas",
            '{ // note\n "a": [1, 2,], }',
            { a: [1, 2] },
        ],
        ["a list", "[1, 2]", [1, 2]],
        ["a text", '"text"', "text"],
        ["a key that appears twice", '{"a": 1, "a": 2}', { a: 2 }],
        ["the word null", "null", null],
        ["a byte order mark", '\uFEFF{"a": 1}', { a: 1 }],
        ["a byte order mark before a comment", '\uFEFF// note\n{"a": 1}', { a: 1 }],
    ])("reads %s", (_name, content, expected) => {
        expect(readJsoncOrNull(file("settings.jsonc", content))).toEqual(expected);
    });

    test("drops keys that could change an object's prototype", () => {
        const path = file(
            "settings.json",
            '{"a": {"__proto__": {"x": 1}, "constructor": 1, "b": 2}, "prototype": 3}',
        );
        const value = readJsoncOrNull<{ a: object }>(path);
        expect(value).toEqual({ a: { b: 2 } });
        expect(Object.keys(value?.a ?? {})).toEqual(["b"]);
    });

    test.each([
        ["an empty file", ""],
        ["only a byte order mark", "\uFEFF"],
        ["a cut off file", '{"a": 1'],
        ["a syntax error", "{a: }"],
    ])("treats %s as nothing there", (_name, content) => {
        expect(readJsoncOrNull(file("broken.json", content))).toBeNull();
    });

    test("treats a missing file and a directory as nothing there", () => {
        expect(readJsoncOrNull(join(dir, "missing.json"))).toBeNull();
        expect(readJsoncOrNull(dir)).toBeNull();
    });

    // Root may read every file, and Windows has no such permission bits.
    test.skipIf(process.platform === "win32" || process.getuid?.() === 0)(
        "treats a file without read permission as nothing there",
        () => {
            const path = file("secret.json", "{}");
            chmodSync(path, 0o000);
            expect(readJsoncOrNull(path)).toBeNull();
        },
    );
});

describe("locateConfigFile", () => {
    test.each([
        ["only .jsonc", ["base.jsonc"], "base.jsonc", true],
        ["only .json", ["base.json"], "base.json", true],
        ["both, where .jsonc wins", ["base.json", "base.jsonc"], "base.jsonc", true],
        ["neither, where the .jsonc path is named", [], "base.jsonc", false],
    ] as const)("finds %s", (_name, files, expected, exists) => {
        for (const name of files) file(name);
        expect(locateConfigFile(join(dir, "base"))).toEqual({ path: join(dir, expected), exists });
    });

    test("counts a directory with the name of the file as existing", () => {
        mkdirSync(join(dir, "base.jsonc"));
        file("base.json");
        expect(locateConfigFile(join(dir, "base"))).toEqual({
            path: join(dir, "base.jsonc"),
            exists: true,
        });
    });
});
