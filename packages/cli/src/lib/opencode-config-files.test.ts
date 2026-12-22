import { describe, expect, test } from "bun:test";
import { readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { addPluginToOpenCodeConfig } from "../commands/setup-opencode";
import {
    disableCompactionSettings,
    editOpenCodeConfigFile,
    openCodeConfigFilePaths,
    readOpenCodeConfigFiles,
    removeJsoncArrayEntryAt,
    writeChangedOpenCodeConfigFiles,
} from "./opencode-config-files";

describe("removeJsoncArrayEntryAt", () => {
    test.each([
        ["the only entry", '{"p": ["a"]}', 0, '{"p": []}'],
        ["the first of several", '{"p": ["a", "b"]}', 0, '{"p": ["b"]}'],
        ["the last of several", '{"p": ["a", "b"]}', 1, '{"p": ["a"]}'],
        ["one before a trailing comma", '{"p": ["a", "b",]}', 1, '{"p": ["a",]}'],
        [
            "a middle line with CRLF endings",
            '{\r\n\t"p": [\r\n\t\t"a",\r\n\t\t// b is mine\r\n\t\t"b",\r\n\t\t"c"\r\n\t]\r\n}\r\n',
            1,
            '{\r\n\t"p": [\r\n\t\t"a",\r\n\t\t// b is mine\r\n\t\t"c"\r\n\t]\r\n}\r\n',
        ],
        [
            "the last line, keeping the comment on the line before it",
            '{\n  "p": [\n    "a", // why a\n    "b"\n  ]\n}\n',
            1,
            '{\n  "p": [\n    "a" // why a\n  ]\n}\n',
        ],
        ["an index that does not exist", '{"p": ["a"]}', 3, '{"p": ["a"]}'],
    ])("removes %s", (_name, text, index, expected) => {
        expect(removeJsoncArrayEntryAt(text, ["p"], index)).toBe(expected);
    });
});

// Creating a symbolic link needs extra rights on Windows.
describe.skipIf(process.platform === "win32")("one settings file under both names", () => {
    test.each([
        ["opencode.json", "opencode.jsonc"],
        ["opencode.jsonc", "opencode.json"],
    ])("%s linking to %s keeps its plugin entry", (link, target) => {
        const dir = createTestTempDirFromPath(join(tmpdir(), "mc-linked-config-"));
        try {
            const text = '{ "plugin": ["@cortexkit/opencode-magic-context@latest"] }\n';
            writeFileSync(join(dir, target), text);
            symlinkSync(target, join(dir, link));
            const { files } = readOpenCodeConfigFiles(openCodeConfigFilePaths(dir));
            expect(files.map((file) => file.name)).toEqual(["opencode.jsonc"]);

            addPluginToOpenCodeConfig(join(dir, "opencode.jsonc"), "jsonc", false, false);
            expect(readFileSync(join(dir, target), "utf-8")).toBe(text);
        } finally {
            rmSync(dir, { recursive: true, force: true });
        }
    });
});

describe("with both settings files", () => {
    function withFiles(
        json: string,
        jsonc: string,
        run: (files: ReturnType<typeof readOpenCodeConfigFiles>["files"]) => void,
    ) {
        const dir = createTestTempDirFromPath(join(tmpdir(), "mc-two-configs-"));
        try {
            writeFileSync(join(dir, "opencode.json"), json);
            writeFileSync(join(dir, "opencode.jsonc"), jsonc);
            run(readOpenCodeConfigFiles(openCodeConfigFilePaths(dir)).files);
        } finally {
            rmSync(dir, { recursive: true, force: true });
        }
    }

    test("the file OpenCode reads last is written first", () => {
        withFiles("{}\n", "{}\n", (files) => {
            const next = files.map((file) => editOpenCodeConfigFile(file, () => '{ "a": 1 }\n'));
            const written = writeChangedOpenCodeConfigFiles(files, next);
            expect(written.map((path) => basename(path))).toEqual([
                "opencode.jsonc",
                "opencode.json",
            ]);
        });
    });

    test.each([
        [
            "a missing setting joins the block in the other file",
            '{ "compaction": { "auto": false } }',
            "{}",
            [{ compaction: { auto: false, prune: false } }, {}],
        ],
        [
            "a malformed later block is replaced, since it hides the earlier one",
            '{ "compaction": { "auto": true, "prune": false } }',
            '{ "compaction": "off" }',
            [
                { compaction: { auto: true, prune: false } },
                { compaction: { auto: false, prune: false } },
            ],
        ],
    ])("%s", (_name, json, jsonc, expected) => {
        withFiles(json, jsonc, (files) => {
            const next = disableCompactionSettings(files, ["auto", "prune"]);
            expect(next.map((file) => JSON.parse(file.text))).toEqual(expected);
        });
    });
});
