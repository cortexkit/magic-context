import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import {
    chmodSync,
    lstatSync,
    mkdirSync,
    readdirSync,
    readFileSync,
    realpathSync,
    statSync,
    symlinkSync,
    utimesSync,
    writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import type { WrittenEntry } from "../shared/auto-update-provenance";
import * as logger from "../shared/logger";
import { createSandbox, NAME, NEWER, read, type Sandbox, setEnv } from "./__tests__/sandbox";
import { findConfiguredPlugin } from "./configured-plugin";
import {
    changeConfiguredVersion,
    type EntryChange,
    findObstacle,
    type NoteChanges,
} from "./settings-change";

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

function entriesInUse(): EntryChange[] {
    return SIDES.flatMap((side): EntryChange[] => {
        const found = findConfiguredPlugin(sandbox.project, side);
        return found ? [{ side, configPath: found.configPath, from: found.entry }] : [];
    });
}

/** Update the entries that OpenCode uses for the server and the TUI. */
function update(
    options: {
        isInEffect?: () => boolean;
        notes?: Record<string, WrittenEntry>;
        saveNotes?: (notes: NoteChanges) => void;
    } = {},
) {
    const changes = entriesInUse();
    return changeConfiguredVersion(changes, NEWER, {
        notes: options.notes ?? {},
        saveNotes: options.saveNotes ?? (() => {}),
        isInEffect:
            options.isInEffect ??
            ((entry) =>
                changes.every(
                    ({ side }) => findConfiguredPlugin(sandbox.project, side)?.entry === entry,
                )),
    });
}

/** Server and TUI file in the project. */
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

describe("changing the files", () => {
    test("changes only the text of the deciding entry, byte for byte", () => {
        const text = (own: string) =>
            `\uFEFF{\r\n\t// "${NAME}" in a comment\r\n\t"theme": "${NAME}",\r\n` +
            `\t"plugin": [\r\n\t\t"other@1", "${NAME}@0.1.0", /* é */ [ "${own}" , {"a" : [1,]} ],\r\n\t],\r\n}\r\n\r\n`;
        const [server, tui] = projectFiles(text(NAME), text(`${NAME}@0.49.1`));
        expect(update()).toEqual({ ok: true });
        expect(read(server)).toBe(text(`${NAME}@${NEWER}`));
        expect(read(tui)).toBe(text(`${NAME}@${NEWER}`));
        expect(temporaryFiles(sandbox.project)).toEqual([]);
    });

    test("leaves weaker files that also name us alone", () => {
        const [weakServer] = globalFiles([`${NAME}@0.1.0`], []);
        const [server] = projectFiles([NAME], [NAME]);
        expect(update()).toEqual({ ok: true });
        expect(read(server)).toContain(`${NAME}@${NEWER}`);
        expect(read(weakServer)).toContain(`${NAME}@0.1.0`);
    });

    test("one file that decides both sides is changed once", () => {
        const both = sandbox.settings(join(sandbox.home, "both.json"), [NAME]);
        process.env.OPENCODE_CONFIG = both;
        process.env.OPENCODE_TUI_CONFIG = both;
        expect(update()).toEqual({ ok: true });
        expect(JSON.parse(read(both))).toEqual({ plugin: [`${NAME}@${NEWER}`] });
    });

    test("an entry written with escape signs stops the change of both files", () => {
        const escaped = `{"plugin": ["${NAME.replace("@", "\\u0040")}"]}`;
        const [server, tui] = projectFiles([NAME], escaped);
        const before = [read(server), read(tui)];
        expect(update().ok).toBe(false);
        expect([read(server), read(tui)]).toEqual(before);
    });

    test("a file with bytes that are not UTF-8 stops the change of both files", () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const broken = Buffer.concat([
            Buffer.from(`{"x": "`),
            Buffer.from([0xff]),
            Buffer.from(`", "plugin": ["${NAME}"]}`),
        ]);
        writeFileSync(tui, broken);
        const before = read(server);
        expect(update().ok).toBe(false);
        expect(read(server)).toBe(before);
        expect(readFileSync(tui).equals(broken)).toBe(true);
    });

    test.skipIf(!posix || isRoot)("a file without write permission stops both changes", () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        chmodSync(tui, 0o444);
        expect(update().ok).toBe(false);
        expect(findConfiguredPlugin(sandbox.project, "server")?.entry).toBe(NAME);
        expect(read(server)).not.toContain(NEWER);
        expect(read(tui)).not.toContain(NEWER);
    });

    test.skipIf(!posix || isRoot)(
        "when the second write fails, the first file gets its entry back and no temporary file stays",
        () => {
            const server = sandbox.settings(join(sandbox.project, "opencode.json"), [NAME]);
            const tui = sandbox.settings(join(sandbox.project, ".opencode", "tui.json"), [NAME]);
            chmodSync(dirname(tui), 0o555);
            try {
                expect(update().ok).toBe(false);
            } finally {
                chmodSync(dirname(tui), 0o755);
            }
            expect(JSON.parse(read(server))).toEqual({ plugin: [NAME] });
            expect(JSON.parse(read(tui))).toEqual({ plugin: [NAME] });
            expect(temporaryFiles(dirname(server))).toEqual([]);
            expect(temporaryFiles(dirname(tui))).toEqual([]);
        },
    );

    test("a failed rename leaves the files and no temporary file", () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const before = [read(server), read(tui)];
        const seen: string[] = [];
        const rename = spyOn(fs, "renameSync").mockImplementation((from) => {
            seen.push(String(from));
            throw new Error("no rename");
        });
        try {
            expect(update()).toEqual({ ok: false, reason: "Error: no rename" });
        } finally {
            rename.mockRestore();
        }
        expect(seen).toHaveLength(1);
        expect(seen[0]).toEndWith(`opencode.jsonc.mc-tmp-${process.pid}`);
        expect([read(server), read(tui)]).toEqual(before);
        expect(temporaryFiles(sandbox.project)).toEqual([]);
    });

    test("both files get their entry back when the change does not take effect", () => {
        const [server, tui] = projectFiles([`${NAME}@0.49.1`], [["other", {}], NAME]);
        const before = [read(server), read(tui)];
        expect(update({ isInEffect: () => false }).ok).toBe(false);
        expect([read(server), read(tui)]).toEqual(before);
    });

    test.skipIf(!posix)("writes through a link, and keeps the permissions", () => {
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

        expect(update()).toEqual({ ok: true });
        expect(lstatSync(link).isSymbolicLink()).toBe(true);
        expect(lstatSync(middle).isSymbolicLink()).toBe(true);
        expect(read(real)).toContain(`${NAME}@${NEWER}`);
        expect(statSync(real).mode & 0o777).toBe(0o640);
        expect(statSync(server).mode & 0o777).toBe(0o600);
        expect(temporaryFiles(dirname(real))).toEqual([]);
    });

    test("an entry in a tui object is changed where it stands", () => {
        const text = (own: string) => `{"tui": {"theme": "x", "plugin": ["${own}"]}}`;
        const [, tui] = projectFiles([NAME], text(NAME));
        expect(update()).toEqual({ ok: true });
        expect(read(tui)).toBe(text(`${NAME}@${NEWER}`));
    });

    test("an edit by somebody else right before the rename stops the change and stays", () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const edited = `{"model": "a/b", "plugin": ["${NAME}"]}`;
        const sync = spyOn(fs, "fsyncSync").mockImplementationOnce(() =>
            writeFileSync(server, edited),
        );
        try {
            expect(update()).toEqual({
                ok: false,
                reason: `Error: ${server} was changed by somebody else at the same time`,
            });
        } finally {
            sync.mockRestore();
        }
        expect(read(server)).toBe(edited);
        expect(read(tui)).not.toContain(NEWER);
        expect(temporaryFiles(sandbox.project)).toEqual([]);
    });

    test("our own old temporary files are removed, nothing else", () => {
        projectFiles([NAME], [NAME]);
        const old = new Date(Date.now() - 2 * 60 * 60 * 1000);
        const file = (name: string, time: Date) => {
            const path = sandbox.settings(join(sandbox.project, name), "x");
            utimesSync(path, time, time);
            return name;
        };
        file("opencode.jsonc.mc-tmp-4000001", old);
        file("tui.json.mc-tmp-4000002", old);
        const kept = [
            file("opencode.jsonc.mc-tmp-4000003", new Date()),
            file("opencode.jsonc.mc-tmp-mine", old),
            file("other.json.mc-tmp-4000004", old),
        ];
        expect(update()).toEqual({ ok: true });
        expect(temporaryFiles(sandbox.project).sort()).toEqual(kept.sort());
    });
});

describe("looking for an obstacle", () => {
    test("names it, or gives null, and changes nothing", () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const before = [read(server), read(tui)];
        expect(findObstacle(entriesInUse(), NEWER)).toBeNull();
        expect([read(server), read(tui)]).toEqual(before);
        projectFiles([NAME], `{"plugin": ["${NAME.replace("@", "\\u0040")}"]}`);
        expect(findObstacle(entriesInUse(), NEWER)).toContain("plain text");
    });
});

describe("the notes about the written entries", () => {
    const written = `${NAME}@${NEWER}`;
    const old = `${NAME}@0.49.1`;

    test("are saved with the former entries before the first write, and settled after the last", () => {
        const files = projectFiles([old], [NAME]);
        const [server, tui] = files.map((file) => realpathSync(file)) as [string, string];
        const seen: unknown[] = [];
        const saveNotes = (notes: NoteChanges) =>
            seen.push([notes, files.map((file) => read(file).includes(NEWER))]);
        expect(update({ saveNotes })).toEqual({ ok: true });
        expect(seen).toEqual([
            [
                { [server]: { written, former: old }, [tui]: { written, former: NAME } },
                [false, false],
            ],
            [{ [server]: { written }, [tui]: { written } }, [true, true]],
        ]);
    });

    test("that cannot be saved stop the change", () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const saveNotes = () => {
            throw new Error("disk full");
        };
        expect(update({ saveNotes })).toEqual({ ok: false, reason: "Error: disk full" });
        expect(read(server) + read(tui)).not.toContain(NEWER);
    });

    test("name a linked file by its real path", () => {
        const real = sandbox.settings(join(sandbox.home, "dotfiles", "opencode.json"), [NAME]);
        symlinkSync(real, join(sandbox.project, "opencode.json"));
        const seen: NoteChanges[] = [];
        expect(update({ saveNotes: (notes) => seen.push(notes) })).toEqual({ ok: true });
        expect(Object.keys(seen[0]!)).toEqual([realpathSync(real)]);
    });

    test("are as before when the change is taken back", () => {
        const [server, tui] = projectFiles([old], [NAME]).map((file) => realpathSync(file)) as [
            string,
            string,
        ];
        const seen: NoteChanges[] = [];
        const former = { [server]: { written: old } };
        update({
            isInEffect: () => false,
            notes: former,
            saveNotes: (notes) => seen.push(notes),
        });
        expect(seen[1]).toEqual({ [server]: { written: old }, [tui]: undefined });
    });

    test("and the entry stay when another check wrote the same version first", () => {
        const [server, tui] = projectFiles([NAME], [NAME]);
        const theirs = JSON.stringify({ plugin: [written] });
        const sync = spyOn(fs, "fsyncSync").mockImplementationOnce(() =>
            writeFileSync(server, theirs),
        );
        const seen: NoteChanges[] = [];
        try {
            expect(update({ saveNotes: (notes) => seen.push(notes) }).ok).toBe(false);
        } finally {
            sync.mockRestore();
        }
        expect(read(server)).toBe(theirs);
        expect(seen[1]).toEqual({
            [realpathSync(server)]: { written },
            [realpathSync(tui)]: undefined,
        });
    });

    test("keep both entries of a file that could not be taken back", () => {
        const [server] = projectFiles([NAME], []);
        const seen: NoteChanges[] = [];
        const log = spyOn(logger, "log").mockImplementation(() => {});
        try {
            const result = update({
                saveNotes: (notes) => seen.push(notes),
                isInEffect: () => {
                    // Somebody breaks the file before the entry can be taken back.
                    writeFileSync(server, "{");
                    return false;
                },
            });
            expect(result.ok).toBe(false);
        } finally {
            log.mockRestore();
        }
        expect(seen).toEqual([{ [realpathSync(server)]: { written, former: NAME } }]);
    });
});
