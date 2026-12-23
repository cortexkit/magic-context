import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import { chmodSync, mkdirSync, writeFileSync } from "node:fs";
import { join, relative } from "node:path";
import { createTestTempDir } from "../shared/test-temp-dir";
import { findOpenCodeProgram, type ProgramSearch } from "./opencode-program";

const search = (values: Partial<ProgramSearch>): ProgramSearch => ({
    platform: "linux",
    execPath: "/usr/local/bin/bun",
    isElectron: false,
    searchPath: "",
    ...values,
});

describe.skipIf(process.platform === "win32")("which opencode program is used", () => {
    let dir: string;
    let cleanup: () => void;

    beforeEach(() => ({ dir, cleanup } = createTestTempDir("mc-opencode-program-")));
    afterEach(() => cleanup());

    /** Make a file in a folder of its own, and return its path. */
    function program(folder: string, name = "opencode", mode = 0o755): string {
        mkdirSync(join(dir, folder), { recursive: true });
        const path = join(dir, folder, name);
        writeFileSync(path, "");
        chmodSync(path, mode);
        return path;
    }

    test.each([
        "opencode",
        "opencode.exe",
        ".opencode",
        ".opencode-wrapped",
    ])("the one we run in, called %s", (name) => {
        const own = program("own", name);
        const searchPath = join(program("other"), "..");
        expect(findOpenCodeProgram(search({ execPath: own, searchPath }))).toBe(own);
    });

    test("another program we run in, the desktop app and a removed file lead to PATH", () => {
        const found = program("bin");
        const searchPath = join(dir, "bin");
        for (const values of [
            { execPath: program("own", "bun") },
            { execPath: program("own", "OpenCode Helper") },
            { execPath: program("own"), isElectron: true },
            { execPath: join(dir, "gone", "opencode") },
        ]) {
            expect(findOpenCodeProgram(search({ ...values, searchPath }))).toBe(found);
        }
    });

    test("the first usable file in PATH", () => {
        program("not-executable", "opencode", 0o644);
        mkdirSync(join(dir, "folder", "opencode"), { recursive: true });
        const first = program("first");
        program("second");
        const searchPath = ["missing", "not-executable", "folder", "first", "second"]
            .map((name) => join(dir, name))
            .join(":");
        expect(findOpenCodeProgram(search({ searchPath }))).toBe(first);
    });

    test("relative and empty parts of PATH do not count", () => {
        program("bin");
        const searchPath = ["", ".", relative(process.cwd(), join(dir, "bin"))].join(":");
        expect(findOpenCodeProgram(search({ searchPath }))).toBeNull();
    });
});

describe("which opencode program is used on Windows", () => {
    /** Search on a Windows machine that has only these files. */
    function find(files: string[], values: Partial<ProgramSearch>): string | null {
        const stat = spyOn(fs, "statSync").mockImplementation(((path: string) => {
            if (!files.includes(path)) throw new Error("no such file");
            return { isFile: () => true };
        }) as unknown as typeof fs.statSync);
        try {
            return findOpenCodeProgram(search({ platform: "win32", ...values }));
        } finally {
            stat.mockRestore();
        }
    }

    test("the one we run in", () => {
        const own = "C:\\Tools\\opencode.exe";
        expect(find([own], { execPath: own })).toBe(own);
    });

    test("a program in the current folder or in a relative folder of PATH is not started", () => {
        expect(
            find(["opencode.exe", "bin\\opencode.exe", ".\\opencode.exe"], {
                searchPath: ";.;bin;C:\\Windows",
            }),
        ).toBeNull();
    });

    test("opencode.exe in PATH, and the program behind npm's script", () => {
        const npm = "C:\\npm\\node_modules\\opencode-ai\\bin\\opencode.exe";
        const direct = "D:\\bin\\opencode.exe";
        expect(find([npm, direct], { searchPath: "C:\\npm;D:\\bin" })).toBe(npm);
        expect(find([direct], { searchPath: "C:\\npm;D:\\bin" })).toBe(direct);
    });
});
