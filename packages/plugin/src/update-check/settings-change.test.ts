import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import {
    chmodSync,
    lstatSync,
    mkdirSync,
    readdirSync,
    readFileSync,
    statSync,
    symlinkSync,
    writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import {
    createSandbox,
    NAME,
    NEWER,
    read,
    type Sandbox,
    setEnv,
    waitFor,
} from "./__tests__/sandbox";
import { findConfiguredPlugin } from "./configured-plugin";
import { changeConfiguredVersion, type EntryChange } from "./settings-change";

const posix = process.platform !== "win32";
const isRoot = process.getuid?.() === 0;
const SIDES = ["server", "tui"] as const;

let sandbox: Sandbox;
let restoreEnv: () => void;

beforeEach(() => {
    sandbox = createSandbox();
    restoreEnv = setEnv(sandbox.env);
});

afterEach(() => {
    restoreEnv();
    sandbox.cleanup();
});

/** Update the entries that OpenCode uses for the server and the TUI. */
function update(
    options: { signal?: AbortSignal; isInEffect?: () => boolean; timeoutMs?: number } = {},
) {
    const changes = SIDES.flatMap((side): EntryChange[] => {
        const found = findConfiguredPlugin(sandbox.project, side);
        return found ? [{ side, configPath: found.configPath, from: found.entry }] : [];
    });
    return changeConfiguredVersion(changes, NEWER, {
        signal: options.signal ?? new AbortController().signal,
        commandTimeoutMs: options.timeoutMs,
        isInEffect:
            options.isInEffect ??
            ((entry) =>
                changes.every(
                    ({ side }) => findConfiguredPlugin(sandbox.project, side)?.entry === entry,
                )),
    });
}

/** Server and TUI file in the project, so that the files are changed directly. */
function projectFiles(server: unknown[] | string, tui: unknown[] | string): [string, string] {
    return [
        sandbox.settings(join(sandbox.project, "opencode.jsonc"), server),
        sandbox.settings(join(sandbox.project, "tui.json"), tui),
    ];
}

function globalFiles(
    server: unknown[] | string = [NAME],
    tui: unknown[] | string = [NAME],
): [string, string] {
    return [
        sandbox.settings(join(sandbox.globalDir, "opencode.json"), server),
        sandbox.settings(join(sandbox.globalDir, "tui.json"), tui),
    ];
}

const temporaryFiles = (folder: string) =>
    readdirSync(folder).filter((name) => name.includes(".mc-tmp-"));

describe("changing the files directly", () => {
    test("changes only the text of the deciding entry, byte for byte", async () => {
        const text = (own: string) =>
            `\uFEFF{\r\n\t// "${NAME}" in a comment\r\n\t"theme": "${NAME}",\r\n` +
            `\t"plugin": [\r\n\t\t"other@1", "${NAME}@0.1.0", /* é */ [ "${own}" , {"a" : [1,]} ],\r\n\t],\r\n}\r\n\r\n`;
        const [server, tui] = projectFiles(text(NAME), text(`${NAME}@0.49.1`));
        expect(await update()).toEqual({ ok: true });
        expect(read(server)).toBe(text(`${NAME}@${NEWER}`));
        expect(read(tui)).toBe(text(`${NAME}@${NEWER}`));
        expect(sandbox.commandRuns()).toEqual([]);
        expect(temporaryFiles(sandbox.project)).toEqual([]);
    });

    test("leaves weaker files that also name us alone", async () => {
        const [weakServer] = globalFiles([`${NAME}@0.1.0`], []);
        const [server] = projectFiles([NAME], [NAME]);
        expect(await update()).toEqual({ ok: true });
        expect(read(server)).toContain(`${NAME}@${NEWER}`);
        expect(read(weakServer)).toContain(`${NAME}@0.1.0`);
    });

    test("one file that decides both sides is changed once", async () => {
        const both = sandbox.settings(join(sandbox.home, "both.json"), [NAME]);
        process.env.OPENCODE_CONFIG = both;
        process.env.OPENCODE_TUI_CONFIG = both;
        expect(await update()).toEqual({ ok: true });
        expect(JSON.parse(read(both))).toEqual({ plugin: [`${NAME}@${NEWER}`] });
    });

    test("an entry written with escape signs stops the change of both files", async () => {
        const escaped = `{"plugin": ["${NAME.replace("@", "\\u0040")}"]}`;
        const [server, tui] = projectFiles([NAME], escaped);
        const before = [read(server), read(tui)];
        expect((await update()).ok).toBe(false);
        expect([read(server), read(tui)]).toEqual(before);
    });

    test("a file with bytes that are not UTF-8 stops the change of both files", async () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const broken = Buffer.concat([
            Buffer.from(`{"x": "`),
            Buffer.from([0xff]),
            Buffer.from(`", "plugin": ["${NAME}"]}`),
        ]);
        writeFileSync(tui, broken);
        const before = read(server);
        expect((await update()).ok).toBe(false);
        expect(read(server)).toBe(before);
        expect(readFileSync(tui).equals(broken)).toBe(true);
    });

    test.skipIf(!posix || isRoot)(
        "a file without write permission stops both changes",
        async () => {
            const [server, tui] = projectFiles([NAME], [NAME]);
            chmodSync(tui, 0o444);
            expect((await update()).ok).toBe(false);
            expect(findConfiguredPlugin(sandbox.project, "server")?.entry).toBe(NAME);
            expect(read(server)).not.toContain(NEWER);
            expect(read(tui)).not.toContain(NEWER);
        },
    );

    test.skipIf(!posix || isRoot)(
        "when the second write fails, the first file gets its entry back and no temporary file stays",
        async () => {
            const server = sandbox.settings(join(sandbox.project, "opencode.json"), [NAME]);
            const tui = sandbox.settings(join(sandbox.project, ".opencode", "tui.json"), [NAME]);
            chmodSync(dirname(tui), 0o555);
            try {
                expect((await update()).ok).toBe(false);
            } finally {
                chmodSync(dirname(tui), 0o755);
            }
            expect(JSON.parse(read(server))).toEqual({ plugin: [NAME] });
            expect(JSON.parse(read(tui))).toEqual({ plugin: [NAME] });
            expect(temporaryFiles(dirname(server))).toEqual([]);
            expect(temporaryFiles(dirname(tui))).toEqual([]);
        },
    );

    test("a failed rename leaves the files and no temporary file", async () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const before = [read(server), read(tui)];
        const seen: string[] = [];
        const rename = spyOn(fs, "renameSync").mockImplementation((from) => {
            seen.push(String(from));
            throw new Error("no rename");
        });
        try {
            expect(await update()).toEqual({ ok: false, reason: "Error: no rename" });
        } finally {
            rename.mockRestore();
        }
        expect(seen).toHaveLength(1);
        expect(seen[0]).toEndWith(`opencode.jsonc.mc-tmp-${process.pid}`);
        expect([read(server), read(tui)]).toEqual(before);
        expect(temporaryFiles(sandbox.project)).toEqual([]);
    });

    test("both files get their entry back when the change does not take effect", async () => {
        const [server, tui] = projectFiles([`${NAME}@0.49.1`], [["other", {}], NAME]);
        const before = [read(server), read(tui)];
        expect((await update({ isInEffect: () => false })).ok).toBe(false);
        expect([read(server), read(tui)]).toEqual(before);
    });

    test.skipIf(!posix)("writes through a link, and keeps the permissions", async () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const real = join(sandbox.home, "dotfiles", "tui.json");
        mkdirSync(dirname(real));
        writeFileSync(real, read(tui));
        chmodSync(real, 0o640);
        chmodSync(server, 0o600);
        // A second link on the way, as dotfile managers make them.
        const middle = join(sandbox.home, "dotfiles", "link.json");
        symlinkSync("tui.json", middle);
        const link = join(sandbox.project, "tui.jsonc");
        symlinkSync(middle, link);

        expect(await update()).toEqual({ ok: true });
        expect(lstatSync(link).isSymbolicLink()).toBe(true);
        expect(lstatSync(middle).isSymbolicLink()).toBe(true);
        expect(read(real)).toContain(`${NAME}@${NEWER}`);
        expect(statSync(real).mode & 0o777).toBe(0o640);
        expect(statSync(server).mode & 0o777).toBe(0o600);
        expect(temporaryFiles(dirname(real))).toEqual([]);
    });

    test("nothing is changed after a cancel", async () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        expect(await update({ signal: AbortSignal.abort() })).toEqual({
            ok: false,
            reason: "cancelled",
        });
        expect(read(server) + read(tui)).not.toContain(NEWER);
    });
});

describe.skipIf(!posix)("the host's own command", () => {
    test("is used when it would change exactly the two deciding files", async () => {
        const [server, tui] = globalFiles([
            ["other", {}],
            [NAME, { a: 1 }],
        ]);
        expect(await update()).toEqual({ ok: true });
        expect(sandbox.commandRuns()).toHaveLength(1);
        expect(JSON.parse(read(server)).plugin).toEqual([
            ["other", {}],
            [`${NAME}@${NEWER}`, { a: 1 }],
        ]);
        expect(JSON.parse(read(tui)).plugin).toEqual([`${NAME}@${NEWER}`]);
    });

    test("is used for .jsonc files that have no .json file beside them", async () => {
        const server = sandbox.settings(join(sandbox.globalDir, "opencode.jsonc"), [NAME]);
        const tui = sandbox.settings(join(sandbox.globalDir, "tui.jsonc"), [NAME]);
        expect(await update()).toEqual({ ok: true });
        expect(sandbox.commandRuns()).toHaveLength(1);
        expect(read(server)).toContain(NEWER);
        expect(read(tui)).toContain(NEWER);
        expect(readdirSync(sandbox.globalDir).sort()).toEqual(["opencode.jsonc", "tui.jsonc"]);
    });

    test.each([
        ["other"],
        [`${NAME}@0.1.0`],
    ])("is not used when a .json file with %s lies beside a deciding .jsonc file", async (weakEntry) => {
        const [weakServer, tui] = globalFiles([weakEntry]);
        const server = sandbox.settings(join(sandbox.globalDir, "opencode.jsonc"), [NAME]);
        const before = read(weakServer);
        expect(await update()).toEqual({ ok: true });
        expect(sandbox.commandRuns()).toEqual([]);
        expect(read(weakServer)).toBe(before);
        expect(read(server)).toContain(NEWER);
        expect(read(tui)).toContain(NEWER);
    });

    test("is not used without a TUI entry, because it would add one", async () => {
        const [server, tui] = globalFiles([NAME], ["other"]);
        expect(await update()).toEqual({ ok: true });
        expect(sandbox.commandRuns()).toEqual([]);
        expect(read(server)).toContain(NEWER);
        expect(JSON.parse(read(tui))).toEqual({ plugin: ["other"] });
    });

    test("is not used for a file with two entries of ours, because it would remove one", async () => {
        const [server] = globalFiles([`${NAME}@0.1.0`, [NAME, { a: 1 }]]);
        expect(await update()).toEqual({ ok: true });
        expect(sandbox.commandRuns()).toEqual([]);
        expect(JSON.parse(read(server)).plugin).toEqual([
            `${NAME}@0.1.0`,
            [`${NAME}@${NEWER}`, { a: 1 }],
        ]);
    });

    test("is not used for config.json, which it never writes", async () => {
        const server = sandbox.settings(join(sandbox.globalDir, "config.json"), [NAME]);
        sandbox.settings(join(sandbox.globalDir, "tui.json"), [NAME]);
        expect(await update()).toEqual({ ok: true });
        expect(sandbox.commandRuns()).toEqual([]);
        expect(read(server)).toContain(NEWER);
    });

    test("a missing program leads to the direct change", async () => {
        process.env.PATH = join(sandbox.home, "nothing");
        const [server, tui] = globalFiles();
        expect(await update()).toEqual({ ok: true });
        expect(read(server)).toContain(NEWER);
        expect(read(tui)).toContain(NEWER);
    });

    test.each([
        "fail",
        "work-then-fail",
        "server-only",
    ])("with the result %s both files keep the former entry", async (mode) => {
        process.env.MC_STANDIN_MODE = mode;
        const [server, tui] = globalFiles([`${NAME}@0.49.1`], [NAME]);
        expect((await update()).ok).toBe(false);
        expect(JSON.parse(read(server)).plugin).toEqual([`${NAME}@0.49.1`]);
        expect(JSON.parse(read(tui)).plugin).toEqual([NAME]);
    });

    test("after the time limit both files get the former entry back", async () => {
        process.env.MC_STANDIN_MODE = "work-then-hang";
        const [server, tui] = globalFiles();
        const result = await update({ timeoutMs: 1500 });
        expect(result).toEqual({
            ok: false,
            reason: "opencode plugin: did not end within 1.5 seconds",
        });
        expect(sandbox.commandRuns()).toHaveLength(1);
        expect(read(server) + read(tui)).not.toContain(NEWER);
    }, 20_000);

    test("after a cancel the former entries go back once the command has ended", async () => {
        process.env.MC_STANDIN_MODE = "work-then-hang";
        const [server, tui] = globalFiles();
        const controller = new AbortController();
        const result = update({ signal: controller.signal });
        await waitFor(() => read(tui).includes(NEWER));
        controller.abort();
        expect((await result).ok).toBe(false);
        expect(read(server) + read(tui)).not.toContain(NEWER);
    }, 20_000);

    test("what the command still writes while it ends is taken back too", async () => {
        process.env.MC_STANDIN_MODE = "write-after-term";
        const [server, tui] = globalFiles();
        const controller = new AbortController();
        const result = update({ signal: controller.signal });
        await waitFor(() => sandbox.commandRuns().length === 2);
        controller.abort();
        expect((await result).ok).toBe(false);
        await waitFor(() => sandbox.commandRuns().length === 3);
        expect(read(server) + read(tui)).not.toContain(NEWER);
    }, 20_000);

    test("is not started when one file cannot be changed safely", async () => {
        globalFiles([NAME], `{"plugin": ["${NAME.replace("@", "\\u0040")}"]}`);
        expect((await update()).ok).toBe(false);
        expect(sandbox.commandRuns()).toEqual([]);
    });

    test("a user's edits during a failing command stay", async () => {
        process.env.MC_STANDIN_MODE = "work-then-fail";
        const release = join(sandbox.home, "release");
        process.env.MC_STANDIN_WAIT = release;
        const [server, tui] = globalFiles([NAME], [NAME]);
        const result = update();
        await waitFor(() => sandbox.commandRuns().length === 1);
        writeFileSync(
            server,
            `{\n  // mine\n  "model": "a/b",\n  "plugin": ["new", "${NAME}"]\n}\n`,
        );
        writeFileSync(tui, `{"theme": "dark", "plugin": ["other"]}`);
        writeFileSync(release, "");
        expect((await result).ok).toBe(false);
        expect(read(server)).toBe(
            `{\n  // mine\n  "model": "a/b",\n  "plugin": ["new", "${NAME}"]\n}\n`,
        );
        expect(read(tui)).toContain('"theme": "dark"');
        expect(read(tui)).toContain('"other"');
        expect(read(tui)).not.toContain(NEWER);
    }, 20_000);

    test("an entry that the user changed during a failing command is not touched", async () => {
        process.env.MC_STANDIN_MODE = "fail";
        const release = join(sandbox.home, "release");
        process.env.MC_STANDIN_WAIT = release;
        const [server, tui] = globalFiles();
        const result = update();
        await waitFor(() => sandbox.commandRuns().length === 1);
        writeFileSync(server, `{"plugin": ["${NAME}@latest"]}`);
        writeFileSync(tui, "{}");
        writeFileSync(release, "");
        expect((await result).ok).toBe(false);
        expect(read(server)).toBe(`{"plugin": ["${NAME}@latest"]}`);
        expect(read(tui)).toBe("{}");
    }, 20_000);
});
