import {
    chmodSync,
    existsSync,
    mkdirSync,
    readdirSync,
    readFileSync,
    writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { writeTestExecutable } from "../../shared/test-fake-executable";
import { createTestTempDir } from "../../shared/test-temp-dir";

export const NAME = "@cortexkit/opencode-magic-context";
export const RUNNING: string = JSON.parse(
    readFileSync(join(import.meta.dir, "../../../package.json"), "utf8"),
).version;
export const NEWER = "99.1.0";

/** Variables that decide which files, registry and program the update check uses. */
const CLEARED = [
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_DIR",
    "OPENCODE_CONFIG_CONTENT",
    "OPENCODE_TUI_CONFIG",
    "OPENCODE_DISABLE_PROJECT_CONFIG",
    "npm_config_registry",
    "NPM_CONFIG_REGISTRY",
    "npm_config_userconfig",
    "NPM_CONFIG_USERCONFIG",
    "npm_config_@cortexkit:registry",
    "NPM_CONFIG_@cortexkit:registry",
    "OPENCODE_PURE",
    "MC_STANDIN_WAIT",
    "MC_STANDIN_MODE",
];

export type Env = Record<string, string | undefined>;

/** What one run of the `opencode` stand-in saw. */
export interface CommandRun {
    args: string[];
    cwd: string;
    /** `XDG_CONFIG_HOME`, its content and its permissions at the start. */
    configHome: string;
    configHomeEntries: string[];
    configHomeMode: number;
    /** The variables whose name starts with `OPENCODE`. */
    variables: Env;
}

export interface Sandbox {
    home: string;
    globalDir: string;
    project: string;
    storageDir: string;
    /** The whole environment of this sandbox, for a child process or {@link enterSandbox}. */
    env: Env;
    /** Write a file with a `plugin` list, or with the given text. Returns its path. */
    settings(path: string, content: unknown[] | string): string;
    commandRuns(): CommandRun[];
    /** The folder in which OpenCode keeps this version of our package. */
    packageFolder(version: string): string;
    /** Make a package folder, by default a complete one. */
    addPackage(version: string, state?: "complete" | "half"): void;
    /** What the update check left in the system's temporary folder. */
    temporaryFolders(): string[];
    cleanup(): void;
}

/** A throwaway home folder with a stand-in `opencode` as the only program on the search path. */
export function createSandbox(options: { withOpenCode?: boolean } = {}): Sandbox {
    const { dir, cleanup } = createTestTempDir("mc-update-check-");
    const home = join(dir, "home");
    const globalDir = join(home, ".config", "opencode");
    const project = join(home, "work", "project");
    const storageDir = join(dir, "data", "cortexkit", "magic-context");
    const emptyBin = join(dir, "empty-bin");
    const cache = join(home, ".cache");
    const temporary = join(dir, "tmp");
    for (const path of [globalDir, project, emptyBin, temporary])
        mkdirSync(path, { recursive: true });
    const record = join(dir, "opencode-runs");
    const standIn = writeTestExecutable(
        "opencode",
        `#!/bin/sh\nexec "${process.execPath}" "${join(import.meta.dir, "stand-in-opencode.ts")}" "$@"\n`,
    );
    const env: Env = {
        ...Object.fromEntries(CLEARED.map((name) => [name, undefined])),
        HOME: home,
        XDG_CONFIG_HOME: join(home, ".config"),
        XDG_DATA_HOME: join(dir, "data"),
        XDG_CACHE_HOME: cache,
        TMPDIR: temporary,
        TEMP: temporary,
        TMP: temporary,
        PATH: options.withOpenCode === false ? emptyBin : dirname(standIn),
        MC_STANDIN_RECORD: record,
    };
    const packageFolder = (version: string) =>
        join(cache, "opencode", "packages", `${NAME}@${version}`);
    return {
        home,
        globalDir,
        project,
        storageDir,
        env,
        settings(path, content) {
            mkdirSync(dirname(path), { recursive: true });
            const text =
                typeof content === "string" ? content : JSON.stringify({ plugin: content });
            writeFileSync(path, text);
            chmodSync(path, 0o644);
            return path;
        },
        commandRuns() {
            if (!existsSync(record)) return [];
            return readFileSync(record, "utf8")
                .trim()
                .split("\n")
                .map((line) => JSON.parse(line));
        },
        packageFolder,
        addPackage(version, state = "complete") {
            const modules = join(packageFolder(version), "node_modules");
            mkdirSync(join(modules, NAME), { recursive: true });
            if (state === "complete") writeFileSync(join(modules, ".package-lock.json"), "{}");
        },
        temporaryFolders: () =>
            readdirSync(temporary).filter((name) => name.startsWith("mc-update-install-")),
        cleanup,
    };
}

/** Set variables of this process. Returns the function that puts the former ones back. */
export function setEnv(env: Env): () => void {
    const former = Object.keys(env).map((name) => [name, process.env[name]] as const);
    const apply = (entries: Iterable<readonly [string, string | undefined]>) => {
        for (const [name, value] of entries) {
            if (value === undefined) delete process.env[name];
            else process.env[name] = value;
        }
    };
    apply(Object.entries(env));
    return () => apply(former);
}

export function read(path: string): string {
    return readFileSync(path, "utf8");
}

export async function waitFor(condition: () => boolean, timeoutMs = 10_000): Promise<void> {
    const end = Date.now() + timeoutMs;
    while (!condition()) {
        if (Date.now() > end) throw new Error("waitFor: timed out");
        await Bun.sleep(20);
    }
}

export interface TestRegistry {
    url: string;
    requests: { path: string; accept: string | null }[];
    stop(): void;
}

/** A local npm registry that gives the same `dist-tags`, or the same answer, to every request. */
export function startRegistry(answer: Record<string, unknown> | (() => Response)): TestRegistry {
    const requests: TestRegistry["requests"] = [];
    const server = Bun.serve({
        port: 0,
        hostname: "127.0.0.1",
        // Never close a connection first: a test must see who ends an unfinished answer.
        idleTimeout: 0,
        fetch(request) {
            requests.push({
                path: new URL(request.url).pathname,
                accept: request.headers.get("accept"),
            });
            return typeof answer === "function" ? answer() : Response.json({ "dist-tags": answer });
        },
    });
    return {
        url: `http://127.0.0.1:${server.port}`,
        requests,
        stop: () => void server.stop(true),
    };
}
