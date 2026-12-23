import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { chmodSync, linkSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import * as logger from "../shared/logger";
import { createSandbox, NAME, type Sandbox, setEnv } from "./__tests__/sandbox";
import { findConfiguredPlugin, readSideSettings } from "./configured-plugin";

let sandbox: Sandbox;
let restoreEnv: () => void;
let extraEnv: (() => void) | undefined;
let log: ReturnType<typeof spyOn<typeof logger, "log">>;

beforeEach(() => {
    sandbox = createSandbox();
    restoreEnv = setEnv(sandbox.env);
    log = spyOn(logger, "log").mockImplementation(() => {});
});

afterEach(() => {
    log.mockRestore();
    extraEnv?.();
    extraEnv = undefined;
    restoreEnv();
    sandbox.cleanup();
});

/** The entry found when the global server file has this content. */
function entryFor(content: unknown[] | string): string | undefined {
    sandbox.settings(join(sandbox.globalDir, "opencode.json"), content);
    return findConfiguredPlugin(sandbox.project, "server")?.entry;
}

describe("what an entry means", () => {
    test.each([
        [NAME, false, null],
        [`${NAME}@latest`, false, null],
        [`${NAME}@0.49.1`, true, "0.49.1"],
        [`${NAME}@0.50.0-beta.1`, true, "0.50.0-beta.1"],
        [`${NAME}@beta`, true, "beta"],
        [`${NAME}@^0.49.0`, true, "^0.49.0"],
        [`${NAME}@`, true, null],
    ])("%s", (entry, isPinned, pinnedVersion) => {
        const configPath = sandbox.settings(join(sandbox.globalDir, "opencode.json"), [entry]);
        expect(findConfiguredPlugin(sandbox.project, "server")).toEqual({
            entry,
            isPinned,
            pinnedVersion,
            configPath,
        });
    });
});

describe("how a file is read", () => {
    test("a pair with options counts by its text", () => {
        expect(entryFor([[`${NAME}@1.0.0`, { a: 1 }]])).toBe(`${NAME}@1.0.0`);
    });

    test("comments, trailing commas and a byte order mark are accepted", () => {
        expect(entryFor(`\uFEFF{ // note\n "plugin": [ /* ours */ "${NAME}", ], }`)).toBe(NAME);
    });

    test("other packages, longer names and npm: in front are not ours", () => {
        const others = [
            "other",
            `${NAME}-extra`,
            `${NAME}/tui`,
            `npm:${NAME}`,
            "@cortexkit/x@1.0.0",
        ];
        expect(entryFor(others)).toBeUndefined();
    });

    test("the last of several entries counts", () => {
        expect(entryFor([`${NAME}@1.0.0`, "other", NAME, "another"])).toBe(NAME);
    });

    test("an invalid member is skipped and does not hide the others", () => {
        const members = [1, null, { package: NAME }, [NAME], [NAME, 1], [NAME, {}, {}]];
        expect(entryFor([...members, `${NAME}@1.0.0`, true])).toBe(`${NAME}@1.0.0`);
        expect(entryFor(members)).toBeUndefined();
    });

    test("a plugin key that is not a list, and the key plugins, have no entry", () => {
        expect(entryFor(JSON.stringify({ plugin: NAME }))).toBeUndefined();
        expect(entryFor(JSON.stringify({ plugins: [NAME] }))).toBeUndefined();
        expect(entryFor(JSON.stringify([NAME]))).toBeUndefined();
    });

    test("the last of two equal keys counts", () => {
        expect(entryFor(`{"plugin": ["${NAME}"], "plugin": ["${NAME}@1.0.0"]}`)).toBe(
            `${NAME}@1.0.0`,
        );
    });

    test("a broken file is logged once and has no entry", () => {
        expect(entryFor(`{"plugin": ["${NAME}"`)).toBeUndefined();
        expect(log.mock.calls.map(([message]) => message)).toEqual([
            `[auto-update-checker] WARN: cannot understand config file ${join(sandbox.globalDir, "opencode.json")}`,
        ]);
    });

    test("missing files and a folder in place of a file are skipped silently", () => {
        mkdirSync(join(sandbox.globalDir, "opencode.json"));
        expect(findConfiguredPlugin(sandbox.project, "server")).toBeNull();
        expect(findConfiguredPlugin(sandbox.project, "tui")).toBeNull();
        expect(log).not.toHaveBeenCalled();
    });
});

describe("which file decides", () => {
    test("each stronger place replaces the weaker ones, on both sides", () => {
        const { home, globalDir, project } = sandbox;
        const extra = join(home, "extra");
        extraEnv = setEnv({
            OPENCODE_CONFIG: join(home, "explicit.json"),
            OPENCODE_TUI_CONFIG: join(home, "explicit.json"),
            OPENCODE_CONFIG_DIR: extra,
        });
        for (const [side, name] of [
            ["server", "opencode"],
            ["tui", "tui"],
        ] as const) {
            const places = [
                ...(side === "server" ? [join(globalDir, "config.json")] : []),
                join(globalDir, `${name}.json`),
                join(globalDir, `${name}.jsonc`),
                join(home, "explicit.json"),
                join(dirname(project), `${name}.json`),
                join(project, `${name}.json`),
                join(project, `${name}.jsonc`),
                join(project, ".opencode", `${name}.json`),
                join(dirname(project), ".opencode", `${name}.json`),
                join(home, ".opencode", `${name}.json`),
                join(extra, `${name}.json`),
            ];
            for (const [index, path] of places.entries()) {
                sandbox.settings(path, [`${NAME}@1.0.${index}`]);
                expect(findConfiguredPlugin(project, side)).toMatchObject({
                    configPath: path,
                    pinnedVersion: `1.0.${index}`,
                });
            }
            sandbox.settings(join(home, "explicit.json"), []);
        }
    });

    test("a stronger file without an entry of ours leaves the weaker one in force", () => {
        const { globalDir, project } = sandbox;
        const weak = sandbox.settings(join(globalDir, "opencode.json"), [NAME]);
        sandbox.settings(join(project, "opencode.json"), ["other"]);
        expect(findConfiguredPlugin(project, "server")?.configPath).toBe(weak);
        expect(log).not.toHaveBeenCalled();
    });

    test("the log names both files when a stronger one replaces a weaker one", () => {
        const { globalDir, project } = sandbox;
        const weak = sandbox.settings(join(globalDir, "opencode.json"), [NAME]);
        const strong = sandbox.settings(join(project, "opencode.json"), [NAME]);
        findConfiguredPlugin(project, "server");
        expect(log).toHaveBeenCalledTimes(1);
        const message = String(log.mock.calls[0]?.[0]);
        expect(message).toContain(weak);
        expect(message).toContain(strong);
        log.mockClear();
        readSideSettings(project, "server", { quiet: true });
        expect(log).not.toHaveBeenCalled();
    });
});

describe("a list inside a tui object", () => {
    const inside = JSON.stringify({ tui: { plugin: [NAME] } });
    const tuiEntry = (text: string) => {
        sandbox.settings(join(sandbox.globalDir, "tui.json"), text);
        return findConfiguredPlugin(sandbox.project, "tui")?.entry;
    };

    test("counts for the terminal interface only", () => {
        expect(tuiEntry(inside)).toBe(NAME);
        expect(entryFor(inside)).toBeUndefined();
    });

    test("does not count beside a plugin key, whatever that holds", () => {
        const tui = { plugin: [`${NAME}@1.0.0`] };
        expect(tuiEntry(JSON.stringify({ plugin: [NAME], tui }))).toBe(NAME);
        expect(tuiEntry(JSON.stringify({ plugin: [], tui }))).toBeUndefined();
        expect(tuiEntry(JSON.stringify({ tui: 1 }))).toBeUndefined();
    });
});

describe("when nothing may be changed", () => {
    const hold = (side: "server" | "tui" = "server") =>
        readSideSettings(sandbox.project, side).hold;
    const globalFile = () => join(sandbox.globalDir, "opencode.json");
    const projectFile = () => join(sandbox.project, "opencode.json");

    test("a plain entry is free", () => {
        sandbox.settings(globalFile(), [NAME]);
        expect(hold()).toBeNull();
        expect(hold("tui")).toBeNull();
    });

    test.each([
        ["broken text", "{"],
        ["a variable without quotation marks", '{"plugin": {env:MY_PLUGINS}}'],
    ])("a stronger file with %s holds, a weaker one does not", (_, broken) => {
        sandbox.settings(globalFile(), [NAME]);
        sandbox.settings(projectFile(), broken);
        expect(hold()).toContain(projectFile());
        sandbox.settings(globalFile(), broken);
        sandbox.settings(projectFile(), [NAME]);
        expect(hold()).toBeNull();
    });

    test.skipIf(process.platform === "win32" || process.getuid?.() === 0)(
        "a stronger file without read permission holds",
        () => {
            sandbox.settings(globalFile(), [NAME]);
            chmodSync(sandbox.settings(projectFile(), []), 0o000);
            expect(hold()).toContain(projectFile());
        },
    );

    test("an empty stronger file does not hold", () => {
        sandbox.settings(globalFile(), [NAME]);
        sandbox.settings(projectFile(), "");
        expect(hold()).toBeNull();
    });

    test.each([
        [`npm:${NAME}`, true],
        [`npm:${NAME}@1.0.0`, true],
        [`magic@npm:${NAME}@1.0.0`, true],
        [`npm:${NAME}-extra`, false],
        ["npm:other", false],
    ])("the alias %s holds: %p", (alias, holds) => {
        sandbox.settings(globalFile(), [alias]);
        sandbox.settings(projectFile(), [NAME]);
        expect(hold() !== null).toBe(holds);
    });

    test.each([
        [JSON.stringify({ plugin: [NAME] }), true],
        [JSON.stringify({ plugin: [[`npm:${NAME}@1.0.0`, {}]] }), true],
        ['{"plugin": {env:MY_PLUGINS}}', true],
        [JSON.stringify({ plugin: ["other"], model: NAME }), false],
        ["", false],
    ])("OPENCODE_CONFIG_CONTENT %s holds: %p", (content, holds) => {
        sandbox.settings(globalFile(), [NAME]);
        extraEnv = setEnv({ OPENCODE_CONFIG_CONTENT: content });
        expect(hold() !== null).toBe(holds);
    });

    test("a deciding file with a second hard link holds", () => {
        const file = sandbox.settings(globalFile(), [NAME]);
        linkSync(file, join(sandbox.home, "same-file.json"));
        expect(hold()).toContain("hard link");
        sandbox.settings(projectFile(), [NAME]);
        expect(hold()).toBeNull();
    });
});

describe("a source checkout", () => {
    let checkout: string;

    beforeEach(() => {
        checkout = join(sandbox.home, "src", "magic-context");
        mkdirSync(join(checkout, "packages", "inner", "dist"), { recursive: true });
        writeFileSync(join(checkout, "packages", "inner", "dist", "index.js"), "");
        writeFileSync(join(checkout, "packages", "inner", "package.json"), '{"name":"other"}');
        writeFileSync(
            join(checkout, "package.json"),
            JSON.stringify({ name: NAME, version: "0.15.6-dev" }),
        );
    });

    function checkoutFor(entry: unknown): string | undefined {
        sandbox.settings(join(sandbox.globalDir, "opencode.json"), [entry]);
        return readSideSettings(sandbox.project, "server").checkout?.version;
    }

    test("is found through a file address, an absolute path, a relative path and a pair", () => {
        const file = join(checkout, "packages", "inner", "dist", "index.js");
        expect(checkoutFor(pathToFileURL(file).href)).toBe("0.15.6-dev");
        expect(checkoutFor(file)).toBe("0.15.6-dev");
        expect(checkoutFor(checkout)).toBe("0.15.6-dev");
        // Relative to the settings file in ~/.config/opencode.
        expect(checkoutFor("../../src/magic-context")).toBe("0.15.6-dev");
        expect(checkoutFor([file, { a: 1 }])).toBe("0.15.6-dev");
    });

    test("is not looked for behind other texts", () => {
        expect(checkoutFor("dev/plugin")).toBeUndefined();
        expect(checkoutFor("~/src/magic-context")).toBeUndefined();
        expect(checkoutFor("file://%zz")).toBeUndefined();
    });

    test("does not exist when the path, the package or its version is missing", () => {
        expect(checkoutFor(join(checkout, "missing"))).toBeUndefined();
        expect(checkoutFor(sandbox.project)).toBeUndefined();
        writeFileSync(join(checkout, "package.json"), JSON.stringify({ name: NAME }));
        expect(checkoutFor(checkout)).toBeUndefined();
    });

    test("is searched in at most ten folders", () => {
        const nine = join(checkout, ..."abcdefghi");
        mkdirSync(join(nine, "j"), { recursive: true });
        expect(checkoutFor(nine)).toBe("0.15.6-dev");
        expect(checkoutFor(join(nine, "j"))).toBeUndefined();
    });
});
