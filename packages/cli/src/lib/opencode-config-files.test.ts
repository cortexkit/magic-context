import { describe, expect, test } from "bun:test";
import { removeJsoncArrayEntryAt } from "./opencode-config-files";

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
