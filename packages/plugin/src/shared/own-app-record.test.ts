import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { type OwnApp, ownAppRecord } from "./own-app-record";
import { createTestTempDir } from "./test-temp-dir";

const now = 1798560000000;
let temp: ReturnType<typeof createTestTempDir>;
let data: string;
let configDir: string;

function pathFor(dataHome = data, app: OwnApp = "opencode2") {
    return join(dataHome, "cortexkit", "setup", "own-apps", `${app}.json`);
}

function write(path: string, value: string | Buffer) {
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, value);
}

function valid() {
    return {
        schema: "ck.own-app/v1",
        app: "opencode2",
        state: "moving",
        parts: ["magic-context"],
        config_dirs: [configDir],
        since_ms: now - 1,
        until_ms: now + 1,
    };
}

function read(
    app: OwnApp = "opencode2",
    env: NodeJS.ProcessEnv = { XDG_DATA_HOME: data },
    platform: NodeJS.Platform = process.platform,
) {
    return ownAppRecord({ app, configDir, now, platform, env });
}

beforeEach(() => {
    temp = createTestTempDir("own-app-record-");
    data = join(temp.dir, "data");
    configDir = join(temp.dir, "Config");
    mkdirSync(configDir);
});

afterEach(() => temp.cleanup());

test.each([
    ["moving", "opencode2", "moving"],
    ["new-plugin", "opencode2", "new_plugin"],
    ["new-plugin-only-magic-context", "pi", "new_plugin"],
    ["expired", "opencode2", "none"],
    ["far-future", "opencode2", "none"],
] as const)("contract sample %s", (sample, app, expected) => {
    const raw = readFileSync(
        join(import.meta.dir, "__fixtures__", "own-app-record", `${sample}.json`),
        "utf8",
    );
    // The sample user's real settings are represented by a folder in the isolated root.
    write(
        pathFor(data, app),
        raw.replace(/"\/home\/example\/[^"\n]+"/, () => JSON.stringify(configDir)),
    );
    expect(read(app)).toBe(expected);
});

test.each([
    ["wrong schema", { schema: "ck.own-app/v2" }],
    ["wrong app", { app: "pi" }],
    ["wrong state", { state: "gone" }],
    ["only AFT", { parts: ["aft"] }],
    ["non-array parts", { parts: "magic-context" }],
    ["missing until_ms", { until_ms: undefined }],
    ["non-numeric until_ms", { until_ms: String(now + 1) }],
    ["until_ms equal to now", { until_ms: now }],
])("fails open for %s", (_, overrides) => {
    write(pathFor(), JSON.stringify({ ...valid(), ...overrides }));
    expect(read()).toBe("none");
});

// A later Setup may name more parts or write members this version doesn't know.
// Refusing its record would leave two plugins managing the same chat.
test.each([
    ["a part added later", { parts: ["aft", "magic-context", "something-new"] }],
    ["a part of another type", { parts: ["magic-context", 3] }],
    ["no since_ms", { since_ms: undefined }],
    ["a settings folder it can't compare", { config_dirs: ["relative", 7, "SELF"] }],
])("still counts with %s", (_, overrides) => {
    write(
        pathFor(),
        JSON.stringify({ ...valid(), ...overrides }).replace('"SELF"', () =>
            JSON.stringify(configDir),
        ),
    );
    expect(read()).toBe("moving");
});

test("a time beside a permanent state changes nothing", () => {
    write(pathFor(), JSON.stringify({ ...valid(), state: "new_plugin", until_ms: 1 }));
    expect(read()).toBe("new_plugin");
});

test("accepts the exact ten-minute limit and ignores new members", () => {
    write(
        pathFor(),
        JSON.stringify({ ...valid(), until_ms: now + 600_000, future: { anything: true } }),
    );
    expect(read()).toBe("moving");
});

test("only this app's record in this window's settings scope counts", () => {
    write(pathFor(data, "pi"), JSON.stringify({ ...valid(), app: "pi" }));
    expect(read()).toBe("none");
    const other = join(temp.dir, "different");
    mkdirSync(other);
    write(pathFor(), JSON.stringify({ ...valid(), config_dirs: [other] }));
    expect(read()).toBe("none");
    write(pathFor(), JSON.stringify({ ...valid(), config_dirs: [other, configDir] }));
    expect(read()).toBe("moving");
});

test("rejects a relative config path even when it resolves to the same folder", () => {
    write(
        pathFor(),
        JSON.stringify({ ...valid(), config_dirs: [relative(process.cwd(), configDir)] }),
    );
    expect(read()).toBe("none");
});

test("compares config-directory links as resolved paths, not spellings", () => {
    const link = join(temp.dir, "alias");
    symlinkSync(configDir, link, process.platform === "win32" ? "junction" : "dir");
    write(pathFor(), JSON.stringify({ ...valid(), config_dirs: [link] }));
    expect(read()).toBe("moving");
});

test("uses the filesystem's case rules rather than collapsing distinct config folders", () => {
    const alternateCase = join(temp.dir, "config");
    let distinct = true;
    try {
        mkdirSync(alternateCase);
    } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error;
        distinct = false;
    }
    write(pathFor(), JSON.stringify({ ...valid(), config_dirs: [alternateCase] }));
    expect(read("opencode2", { XDG_DATA_HOME: data }, "darwin")).toBe(distinct ? "none" : "moving");
});

test("prefers XDG, then uses platform fallbacks with empty variables unset", () => {
    const home = join(temp.dir, "Home");
    const local = join(temp.dir, "Local");
    const profile = join(temp.dir, "Profile");
    const env = { HOME: home, LOCALAPPDATA: local, USERPROFILE: profile, XDG_DATA_HOME: data };
    write(pathFor(), JSON.stringify(valid()));
    expect(read("opencode2", env, "win32")).toBe("moving");
    expect(read("opencode2", env, "linux")).toBe("moving");
    env.XDG_DATA_HOME = "";
    write(pathFor(local), JSON.stringify(valid()));
    expect(read("opencode2", env, "win32")).toBe("moving");
    expect(read("opencode2", env, "linux")).toBe("none");
    env.LOCALAPPDATA = "";
    write(pathFor(join(profile, "AppData", "Local")), JSON.stringify(valid()));
    expect(read("opencode2", env, "win32")).toBe("moving");
    write(pathFor(join(home, ".local", "share")), JSON.stringify(valid()));
    expect(read("opencode2", env, "linux")).toBe("moving");
    expect(read("opencode2", env, "darwin")).toBe("moving");
});

test("accepts a 16 KiB regular file, but not a larger, malformed, missing or linked file", () => {
    const path = pathFor();
    expect(read()).toBe("none");
    const json = JSON.stringify(valid());
    write(path, json.padEnd(16 * 1024));
    expect(read()).toBe("moving");
    write(path, json.padEnd(16 * 1024 + 1));
    expect(read()).toBe("none");
    write(path, "{broken");
    expect(read()).toBe("none");
    write(
        path,
        Buffer.concat([
            Buffer.from(`${json.slice(0, -1)},"x":"`),
            Buffer.from([255]),
            Buffer.from('"}'),
        ]),
    );
    expect(read()).toBe("none");
    rmSync(path);
    mkdirSync(path);
    expect(read()).toBe("none");
    rmSync(path, { recursive: true });
    const target = join(temp.dir, "valid.json");
    write(target, json);
    symlinkSync(target, path, "file");
    expect(read()).toBe("none");
});
