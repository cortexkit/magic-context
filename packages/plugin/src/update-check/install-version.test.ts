import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { existsSync, mkdirSync, realpathSync, symlinkSync } from "node:fs";
import { dirname, join } from "node:path";
import type { UnfinishedInstall } from "../shared/auto-update-provenance";
import * as logger from "../shared/logger";
import { createSandbox, NAME, read, type Sandbox, setEnv, waitFor } from "./__tests__/sandbox";
import { cleanUpInstall, INSTALL_LIMIT_MS, installVersion, isInstalled } from "./install-version";

const VERSION = "1.2.3";

let sandbox: Sandbox;
let restoreEnv: () => void;
let log: ReturnType<typeof spyOn<typeof logger, "log">>;
let notes: (UnfinishedInstall | undefined)[];

beforeEach(() => {
    sandbox = createSandbox();
    restoreEnv = setEnv(sandbox.env);
    log = spyOn(logger, "log").mockImplementation(() => {});
    notes = [];
});

afterEach(() => {
    log.mockRestore();
    restoreEnv();
    sandbox.cleanup();
});

const install = (options: { signal?: AbortSignal; timeoutMs?: number } = {}) =>
    installVersion(join(sandbox.env.PATH!, "opencode"), VERSION, {
        signal: new AbortController().signal,
        saveNote: (note) => void notes.push(note),
        ...options,
    });

function expectNothingLeft(): void {
    expect(existsSync(sandbox.packageFolder(VERSION))).toBe(false);
    expect(sandbox.temporaryFolders()).toEqual([]);
    expect(notes).toEqual([expect.objectContaining({ version: VERSION }), undefined]);
}

// The stand-in program is a shell script.
describe.skipIf(process.platform === "win32")("installing a version", () => {
    test("runs OpenCode's command in an empty private folder, without the person's settings", async () => {
        const settings = sandbox.settings(join(sandbox.globalDir, "opencode.json"), [NAME]);
        const restore = setEnv({
            OPENCODE_CONFIG: settings,
            OPENCODE_CONFIG_DIR: sandbox.globalDir,
            OPENCODE_CONFIG_CONTENT: "{}",
            OPENCODE_TUI_CONFIG: settings,
            OPENCODE_DB: "kept",
        });
        const before = read(settings);
        try {
            expect(await install()).toEqual({ ok: true });
        } finally {
            restore();
        }
        const [run, ...more] = sandbox.commandRuns();
        expect(more).toEqual([]);
        expect(run?.args).toEqual(["plugin", `${NAME}@${VERSION}`, "--global", "--force"]);
        expect(run?.configHomeEntries).toEqual([]);
        expect(run?.configHomeMode).toBe(0o700);
        expect(dirname(run!.configHome)).toBe(sandbox.env.TMPDIR!);
        expect(run?.cwd).toBe(join(realpathSync(sandbox.env.TMPDIR!), notes[0]!.folder.slice(-24)));
        expect(run?.variables).toMatchObject({
            OPENCODE_DB: "kept",
            OPENCODE_DISABLE_PROJECT_CONFIG: "1",
            OPENCODE_PURE: "1",
        });
        for (const name of ["", "_DIR", "_CONTENT"]) {
            expect(run?.variables).not.toHaveProperty(`OPENCODE_CONFIG${name}`);
        }
        expect(run?.variables).not.toHaveProperty("OPENCODE_TUI_CONFIG");
        expect(read(settings)).toBe(before);
        expect(isInstalled(VERSION)).toBe(true);
        expect(sandbox.temporaryFolders()).toEqual([]);
    });

    test("is noted before the command starts, with its folder, and the note goes at the end", async () => {
        process.env.MC_STANDIN_WAIT = join(sandbox.home, "release");
        const before = Date.now();
        const result = install({ timeoutMs: 60_000 });
        expect(notes).toEqual([
            {
                version: VERSION,
                folder: join(sandbox.env.TMPDIR!, sandbox.temporaryFolders()[0]!),
                startedMs: expect.any(Number),
            },
        ]);
        expect(notes[0]!.startedMs).toBeGreaterThanOrEqual(before);
        sandbox.settings(process.env.MC_STANDIN_WAIT, "");
        expect(await result).toEqual({ ok: true });
        expect(notes[1]).toBeUndefined();
        expect(notes).toHaveLength(2);
    });

    test("does not start when the note cannot be saved", async () => {
        const saveNote = () => {
            throw new Error("disk full");
        };
        expect(
            installVersion(join(sandbox.env.PATH!, "opencode"), VERSION, {
                signal: new AbortController().signal,
                saveNote,
            }),
        ).rejects.toThrow("disk full");
        expect(sandbox.commandRuns()).toEqual([]);
        expect(sandbox.temporaryFolders()).toEqual([]);
    });

    test("that fails removes the half package folder, and no other one", async () => {
        sandbox.addPackage("1.2.2", "half");
        sandbox.addPackage("1.2.4");
        process.env.MC_STANDIN_MODE = "half-then-fail";
        expect(await install()).toEqual({ ok: false, reason: "ended with 1" });
        expectNothingLeft();
        expect(existsSync(sandbox.packageFolder("1.2.2"))).toBe(true);
        expect(existsSync(sandbox.packageFolder("1.2.4"))).toBe(true);
    });

    test("is not believed without npm's lock file", async () => {
        process.env.MC_STANDIN_MODE = "half";
        expect(await install()).toEqual({ ok: false, reason: "the package is not complete" });
        expectNothingLeft();
    });

    test("replaces a half folder from before at the second try", async () => {
        sandbox.addPackage(VERSION, "half");
        // OpenCode's command takes the half folder as installed.
        expect((await install()).ok).toBe(false);
        expect(await install()).toEqual({ ok: true });
    });

    test("reports a program that cannot be started", async () => {
        const result = await installVersion(join(sandbox.home, "nothing"), VERSION, {
            signal: new AbortController().signal,
            saveNote: (note) => void notes.push(note),
        });
        expect(result.ok).toBe(false);
        expectNothingLeft();
    });

    test("does nothing after a cancel", async () => {
        expect(await install({ signal: AbortSignal.abort() })).toEqual({
            ok: false,
            reason: "cancelled",
        });
        expect(sandbox.commandRuns()).toEqual([]);
        expect(notes).toEqual([]);
    });

    test("may take ten minutes, and is ended after its time limit", async () => {
        expect(INSTALL_LIMIT_MS).toBe(600_000);
        process.env.MC_STANDIN_MODE = "half-then-hang";
        expect(await install({ timeoutMs: 300 })).toEqual({
            ok: false,
            reason: "did not end within 0.3 seconds",
        });
        expectNothingLeft();
    }, 20_000);

    test("a cancel also ends the processes that the command started", async () => {
        process.env.MC_STANDIN_MODE = "late-grandchild";
        const controller = new AbortController();
        const result = install({ signal: controller.signal });
        // The second run is the process started by the first; it installs one second later.
        await waitFor(() => sandbox.commandRuns().length === 2);
        controller.abort();
        expect(await result).toEqual({ ok: false, reason: "cancelled" });
        await Bun.sleep(1500); // timing-ok: a survivor installs after 1 s; a slow runner cannot make this fail
        expectNothingLeft();
    }, 20_000);

    test("a command that ignores SIGTERM is ended at once", async () => {
        process.env.MC_STANDIN_MODE = "ignore-term";
        const controller = new AbortController();
        const result = install({ signal: controller.signal });
        await waitFor(() => existsSync(sandbox.packageFolder(VERSION)));
        controller.abort();
        expect(await result).toEqual({ ok: false, reason: "cancelled" });
        expectNothingLeft();
    }, 30_000);
});

describe("cleaning up after an interrupted install", () => {
    const note = (folder: string, version = VERSION) => ({ version, folder, startedMs: 0 });
    const inTemporary = (name: string) => join(sandbox.env.TMPDIR!, name);

    test("keeps a complete package and removes the temporary folder", () => {
        sandbox.addPackage(VERSION);
        const folder = inTemporary("mc-update-install-abc");
        mkdirSync(join(folder, "opencode"), { recursive: true });
        expect(cleanUpInstall(note(folder))).toBe(true);
        expect(existsSync(folder)).toBe(false);
        expect(isInstalled(VERSION)).toBe(true);
    });

    test("removes only a temporary folder of our own", () => {
        const foreignName = inTemporary("something-else");
        const elsewhere = join(sandbox.home, "mc-update-install-abc");
        for (const folder of [foreignName, elsewhere]) {
            mkdirSync(folder);
            cleanUpInstall(note(folder));
            expect(existsSync(folder)).toBe(true);
        }
        const link = inTemporary("mc-update-install-link");
        symlinkSync(sandbox.project, link);
        cleanUpInstall(note(link));
        expect(existsSync(link)).toBe(true);
    });

    test.skipIf(process.platform === "win32")("leaves another user's folder", () => {
        const folder = inTemporary("mc-update-install-abc");
        mkdirSync(folder);
        const user = spyOn(process, "getuid" as never).mockReturnValue(-5 as never);
        try {
            cleanUpInstall(note(folder));
        } finally {
            user.mockRestore();
        }
        expect(existsSync(folder)).toBe(true);
    });

    test("a noted version that is none leads to no folder", () => {
        sandbox.addPackage("1.2.2", "half");
        cleanUpInstall(note(inTemporary("none"), "x/../opencode-magic-context@1.2.2"));
        cleanUpInstall(note(inTemporary("none"), "../../.."));
        expect(existsSync(sandbox.packageFolder("1.2.2"))).toBe(true);
    });
});
