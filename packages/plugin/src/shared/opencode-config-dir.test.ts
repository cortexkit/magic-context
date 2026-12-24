import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { getOpenCodeConfigDir, getOpenCodeConfigFiles } from "./opencode-config-dir";

const KEYS = ["HOME", "XDG_CONFIG_HOME", "OPENCODE_CONFIG_DIR"] as const;
const originalEnv = Object.fromEntries(KEYS.map((key) => [key, process.env[key]]));
const originalPlatform = process.platform;
const home = resolve("/home-for-test");

function setEnv(values: Partial<Record<(typeof KEYS)[number], string>>): void {
    for (const key of KEYS) {
        if (values[key] === undefined) delete process.env[key];
        else process.env[key] = values[key];
    }
}

function setPlatform(value: NodeJS.Platform): void {
    Object.defineProperty(process, "platform", { value, configurable: true });
}

beforeEach(() => setPlatform("linux"));
afterEach(() => {
    setEnv(originalEnv);
    setPlatform(originalPlatform);
});

describe("the directory for OpenCode settings we write", () => {
    test("is OPENCODE_CONFIG_DIR when set, without spaces at the ends", () => {
        const custom = resolve("/custom");
        setEnv({ HOME: home, XDG_CONFIG_HOME: "/xdg", OPENCODE_CONFIG_DIR: `  ${custom} ` });
        expect(getOpenCodeConfigDir()).toBe(custom);
    });

    test("makes a relative OPENCODE_CONFIG_DIR absolute", () => {
        setEnv({ HOME: home, OPENCODE_CONFIG_DIR: "relative/dir" });
        expect(getOpenCodeConfigDir()).toBe(join(process.cwd(), "relative", "dir"));
    });

    test.each([undefined, "", "   "])("ignores OPENCODE_CONFIG_DIR=%p", (blank) => {
        setEnv({ HOME: home, XDG_CONFIG_HOME: "/xdg", OPENCODE_CONFIG_DIR: blank });
        expect(getOpenCodeConfigDir()).toBe(join("/xdg", "opencode"));
    });

    test("falls back to .config under the current HOME", () => {
        setEnv({ HOME: home, XDG_CONFIG_HOME: "" });
        expect(getOpenCodeConfigDir()).toBe(join(home, ".config", "opencode"));
        setEnv({ HOME: resolve("/second-home") });
        expect(getOpenCodeConfigDir()).toBe(join(resolve("/second-home"), ".config", "opencode"));
    });

    test("uses the operating system's home directory when HOME is blank", () => {
        setEnv({ HOME: "  " });
        expect(getOpenCodeConfigDir()).toBe(join(homedir(), ".config", "opencode"));
    });

    test("uses XDG_CONFIG_HOME on Windows too, and never APPDATA", () => {
        setPlatform("win32");
        const appData = process.env.APPDATA;
        process.env.APPDATA = "/appdata";
        try {
            setEnv({ HOME: home, XDG_CONFIG_HOME: "/xdg" });
            expect(getOpenCodeConfigDir()).toBe(join("/xdg", "opencode"));
            setEnv({ HOME: home });
            expect(getOpenCodeConfigDir()).toBe(join(home, ".config", "opencode"));
        } finally {
            if (appData === undefined) delete process.env.APPDATA;
            else process.env.APPDATA = appData;
        }
    });
});

test("both settings files are named in that directory, whether or not they exist", () => {
    const custom = resolve("/does-not-exist");
    setEnv({ HOME: home, OPENCODE_CONFIG_DIR: custom });
    expect(getOpenCodeConfigFiles()).toEqual({
        json: join(custom, "opencode.json"),
        jsonc: join(custom, "opencode.jsonc"),
    });
});
