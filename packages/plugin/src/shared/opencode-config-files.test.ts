import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { dirname, join, parse } from "node:path";
import { createSandbox, type Sandbox, setEnv } from "../update-check/__tests__/sandbox";
import { listOpenCodeConfigFiles, type OpenCodeSide } from "./opencode-config-files";

let sandbox: Sandbox;
let restoreEnv: () => void;
let extraEnv: (() => void) | undefined;

beforeEach(() => {
    sandbox = createSandbox();
    restoreEnv = setEnv(sandbox.env);
});

afterEach(() => {
    extraEnv?.();
    extraEnv = undefined;
    restoreEnv();
    sandbox.cleanup();
});

const pair = (folder: string, name: string) => [
    join(folder, `${name}.json`),
    join(folder, `${name}.jsonc`),
];

function list(side: OpenCodeSide, worktree?: string): string[] {
    return listOpenCodeConfigFiles({
        directory: sandbox.project,
        hostGeneration: "v1",
        side,
        searchAbove: { worktree },
    });
}

describe("the files OpenCode 1 reads, weakest first", () => {
    test("server: global, explicit, project files down to the project, then .opencode folders up", () => {
        const { home, globalDir, project } = sandbox;
        const work = dirname(project);
        extraEnv = setEnv({
            OPENCODE_CONFIG: "/x/own.json",
            OPENCODE_CONFIG_DIR: join(home, "extra"),
        });
        expect(list("server", work)).toEqual([
            join(globalDir, "config.json"),
            ...pair(globalDir, "opencode"),
            "/x/own.json",
            ...pair(work, "opencode"),
            ...pair(project, "opencode"),
            ...pair(join(project, ".opencode"), "opencode"),
            ...pair(join(work, ".opencode"), "opencode"),
            ...pair(join(home, ".opencode"), "opencode"),
            ...pair(join(home, "extra"), "opencode"),
        ]);
    });

    test("TUI: the same order with its own names, no config.json, and up to the root", () => {
        const { home, globalDir, project } = sandbox;
        extraEnv = setEnv({
            OPENCODE_CONFIG: "/x/own.json",
            OPENCODE_TUI_CONFIG: "/x/own-tui.json",
        });
        const files = list("tui", project);
        expect(files.slice(0, 3)).toEqual([...pair(globalDir, "tui"), "/x/own-tui.json"]);
        expect(files.slice(3, 5)).toEqual(pair(parse(project).root, "tui"));
        const own = files.indexOf(join(project, "tui.json"));
        expect(files.slice(own, own + 4)).toEqual([
            ...pair(project, "tui"),
            ...pair(join(project, ".opencode"), "tui"),
        ]);
        expect(files.every((file) => !file.endsWith("config.json"))).toBe(true);
        // ~/.opencode lies on the way up and is read there, once.
        expect(files.filter((file) => file === join(home, ".opencode", "tui.json"))).toHaveLength(
            1,
        );
    });

    test("server: without a named worktree the search stops at the nearest .git", () => {
        const { project } = sandbox;
        const work = dirname(project);
        mkdirSync(join(work, ".git"));
        const files = list("server");
        expect(files).toContain(join(work, "opencode.json"));
        expect(files).not.toContain(join(dirname(work), "opencode.json"));
    });

    test.each([
        "1",
        "true",
        "TRUE",
    ])("OPENCODE_DISABLE_PROJECT_CONFIG=%s leaves out the project", (value) => {
        extraEnv = setEnv({ OPENCODE_DISABLE_PROJECT_CONFIG: value });
        for (const side of ["server", "tui"] as const) {
            expect(list(side).filter((file) => file.includes("work"))).toEqual([]);
        }
    });

    test("a global folder named by OPENCODE_CONFIG_DIR is read again after the project files", () => {
        const { globalDir, project } = sandbox;
        extraEnv = setEnv({ OPENCODE_CONFIG_DIR: ` ${globalDir} ` });
        const files = list("server", project);
        const again = files.lastIndexOf(join(globalDir, "opencode.jsonc"));
        expect(again).toBeGreaterThan(files.indexOf(join(project, "opencode.jsonc")));
        expect(again).toBeLessThan(files.indexOf(join(project, ".opencode", "opencode.json")));
    });
});

test("without a search above, only the project folder itself is listed", () => {
    const { home, globalDir, project } = sandbox;
    const options = { directory: project, side: "server" } as const;
    const global = [join(globalDir, "config.json"), ...pair(globalDir, "opencode")];
    const own = pair(project, "opencode");
    const dotFolder = pair(join(project, ".opencode"), "opencode");
    const userFolder = pair(join(home, ".opencode"), "opencode");
    expect(listOpenCodeConfigFiles({ ...options, hostGeneration: "v1" })).toEqual([
        ...global,
        ...own,
        ...dotFolder,
        ...userFolder,
    ]);
    expect(listOpenCodeConfigFiles({ ...options, hostGeneration: "v2" })).toEqual([
        ...global,
        ...userFolder,
        ...own,
        ...dotFolder,
    ]);
});
