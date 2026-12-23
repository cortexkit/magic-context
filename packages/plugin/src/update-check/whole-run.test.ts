/**
 * Runs of the whole plugin, from its start to the changed settings files, with
 * a throwaway home, a local npm registry and a stand-in for `opencode`. Each run
 * is a process of its own and waits the real five seconds, so they run together.
 */
import { describe, expect, test } from "bun:test";
import {
    chmodSync,
    existsSync,
    lstatSync,
    mkdirSync,
    statSync,
    symlinkSync,
    writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import {
    createSandbox,
    type Env,
    NAME,
    NEWER,
    RUNNING,
    read,
    type Sandbox,
    startRegistry,
    waitFor,
} from "./__tests__/sandbox";

const TEST_LIMIT_MS = 90_000;
const STEP_LIMIT_MS = 60_000;

interface Run {
    sandbox: Sandbox;
    requests: unknown[];
    titles: string[];
    /** Wait until the plugin has shown a message with this title. */
    shows(title: string): Promise<void>;
    closeProject(): void;
    log(): string;
}

interface RunOptions {
    env?: Env;
    withOpenCode?: boolean;
    published?: string;
    autoUpdate?: boolean;
    prepare(sandbox: Sandbox): void;
}

async function wholeRun(options: RunOptions, body: (run: Run) => Promise<void>): Promise<void> {
    const sandbox = createSandbox({ withOpenCode: options.withOpenCode });
    const registry = startRegistry({ latest: options.published ?? NEWER });
    const temporary = join(dirname(sandbox.home), "tmp");
    mkdirSync(temporary);
    const logPath = join(temporary, "plugin.log");
    sandbox.settings(
        join(sandbox.home, ".config", "cortexkit", "magic-context.jsonc"),
        // The check runs although the plugin itself is off, and the start is quicker.
        JSON.stringify({ enabled: false, auto_update: options.autoUpdate }),
    );
    options.prepare(sandbox);
    const child = Bun.spawn(
        [process.execPath, join(import.meta.dir, "__tests__", "run-plugin.ts"), sandbox.project],
        {
            // Nothing of this machine's environment gets in, except the sandbox's own values.
            env: {
                ...sandbox.env,
                ...options.env,
                npm_config_registry: registry.url,
                TMPDIR: temporary,
                TEMP: temporary,
                TMP: temporary,
                MAGIC_CONTEXT_LOG_PATH: logPath,
                MAGIC_CONTEXT_LOG_SYNC: "1",
            },
            cwd: sandbox.project,
            stdin: "pipe",
            stdout: "pipe",
            stderr: "pipe",
            windowsHide: true,
        },
    );
    const titles: string[] = [];
    const reading = (async () => {
        let rest = "";
        const decoder = new TextDecoder();
        for await (const chunk of child.stdout) {
            const lines = (rest + decoder.decode(chunk, { stream: true })).split("\n");
            rest = lines.pop() ?? "";
            for (const line of lines) titles.push(JSON.parse(line).title);
        }
    })();
    const errors = new Response(child.stderr).text();
    const log = () => (existsSync(logPath) ? read(logPath) : "");
    try {
        await body({
            sandbox,
            requests: registry.requests,
            titles,
            shows: (title) => waitFor(() => titles.includes(title), STEP_LIMIT_MS),
            closeProject() {
                child.stdin.write("close\n");
                child.stdin.flush();
            },
            log,
        });
    } catch (error) {
        child.kill();
        throw new Error(`${error}\ntitles: ${titles}\n${await errors}\n${log()}`);
    } finally {
        child.stdin.end();
        await child.exited;
        await reading;
        registry.stop();
        sandbox.cleanup();
    }
}

const startTitle = `Magic Context ${RUNNING}`;
const successTitle = "Magic Context Update Ready";
const errorTitle = `Magic Context ${NEWER}`;
const plugins = (path: string) => JSON.parse(read(path)).plugin;

const globalServer = (sandbox: Sandbox) => join(sandbox.globalDir, "opencode.json");
const globalTui = (sandbox: Sandbox) => join(sandbox.globalDir, "tui.json");
function bothGlobal(sandbox: Sandbox): void {
    sandbox.settings(globalServer(sandbox), ["other", NAME]);
    sandbox.settings(globalTui(sandbox), [[NAME, { a: 1 }]]);
}

// The stand-in for `opencode` is a shell script.
describe.skipIf(process.platform === "win32")("a whole run of the plugin", () => {
    test.concurrent(
        "both entries in the global folder: OpenCode's own command writes them",
        () =>
            wholeRun({ prepare: bothGlobal }, async ({ sandbox, requests, titles, shows }) => {
                await shows(successTitle);
                expect(sandbox.commandRuns()).toEqual([
                    ["plugin", `${NAME}@${NEWER}`, "--global", "--force"],
                ]);
                expect(plugins(globalServer(sandbox))).toEqual(["other", `${NAME}@${NEWER}`]);
                expect(plugins(globalTui(sandbox))).toEqual([[`${NAME}@${NEWER}`, { a: 1 }]]);
                expect(titles).toEqual([startTitle, successTitle]);
                expect(requests).toHaveLength(1);
                const state = JSON.parse(read(join(sandbox.storageDir, "last-update-check.json")));
                expect(state.updaterPinnedSpec).toBe(`${NAME}@${NEWER}`);
                // OpenCode's package folders are none of the plugin's business.
                expect(existsSync(join(sandbox.home, ".cache", "opencode"))).toBe(false);
            }),
        TEST_LIMIT_MS,
    );

    test.concurrent(
        "only a server entry: the TUI settings are not created",
        () =>
            wholeRun(
                { prepare: (sandbox) => void sandbox.settings(globalServer(sandbox), [NAME]) },
                async ({ sandbox, shows }) => {
                    await shows(successTitle);
                    expect(sandbox.commandRuns()).toEqual([]);
                    expect(plugins(globalServer(sandbox))).toEqual([`${NAME}@${NEWER}`]);
                    expect(existsSync(globalTui(sandbox))).toBe(false);
                },
            ),
        TEST_LIMIT_MS,
    );

    test.concurrent(
        "a project file that decides is changed, the weaker global one is not",
        () =>
            wholeRun(
                {
                    prepare(sandbox) {
                        bothGlobal(sandbox);
                        sandbox.settings(
                            join(sandbox.project, "opencode.jsonc"),
                            `{\r\n  // mine\r\n  "plugin": ["${NAME}",],\r\n}\r\n`,
                        );
                    },
                },
                async ({ sandbox, shows }) => {
                    await shows(successTitle);
                    expect(sandbox.commandRuns()).toEqual([]);
                    expect(read(join(sandbox.project, "opencode.jsonc"))).toBe(
                        `{\r\n  // mine\r\n  "plugin": ["${NAME}@${NEWER}",],\r\n}\r\n`,
                    );
                    expect(plugins(globalServer(sandbox))).toEqual(["other", NAME]);
                    expect(plugins(globalTui(sandbox))).toEqual([[`${NAME}@${NEWER}`, { a: 1 }]]);
                },
            ),
        TEST_LIMIT_MS,
    );

    test.concurrent(
        "OpenCode's command fails: the settings stay, and the user is told",
        () =>
            wholeRun(
                { env: { MC_STANDIN_MODE: "work-then-fail" }, prepare: bothGlobal },
                async ({ sandbox, titles, shows }) => {
                    await shows(errorTitle);
                    expect(sandbox.commandRuns()).toHaveLength(1);
                    expect(plugins(globalServer(sandbox))).toEqual(["other", NAME]);
                    expect(plugins(globalTui(sandbox))).toEqual([[NAME, { a: 1 }]]);
                    expect(titles).toEqual([startTitle, errorTitle]);
                },
            ),
        TEST_LIMIT_MS,
    );

    test.concurrent(
        "OpenCode's command hangs and the project is closed: the settings go back, silently",
        () =>
            wholeRun(
                { env: { MC_STANDIN_MODE: "work-then-hang" }, prepare: bothGlobal },
                async ({ sandbox, titles, shows, closeProject, log }) => {
                    await waitFor(() => read(globalTui(sandbox)).includes(NEWER), STEP_LIMIT_MS);
                    closeProject();
                    await shows("disposed");
                    await waitFor(() => log().includes("could not update"), STEP_LIMIT_MS);
                    expect(plugins(globalServer(sandbox))).toEqual(["other", NAME]);
                    expect(plugins(globalTui(sandbox))).toEqual([[NAME, { a: 1 }]]);
                    expect(titles).toEqual([startTitle, "disposed"]);
                },
            ),
        TEST_LIMIT_MS,
    );

    test.concurrent(
        "OpenCode is not on the search path: links and permissions stay",
        () =>
            wholeRun(
                {
                    withOpenCode: false,
                    prepare(sandbox) {
                        sandbox.settings(globalServer(sandbox), ["other", NAME]);
                        chmodSync(globalServer(sandbox), 0o600);
                        const real = sandbox.settings(join(sandbox.home, "dotfiles", "tui.json"), [
                            NAME,
                        ]);
                        chmodSync(real, 0o640);
                        symlinkSync(real, globalTui(sandbox));
                    },
                },
                async ({ sandbox, shows, log }) => {
                    await shows(successTitle);
                    expect(log()).toContain("opencode could not be started");
                    const link = globalTui(sandbox);
                    const real = join(sandbox.home, "dotfiles", "tui.json");
                    expect(lstatSync(link).isSymbolicLink()).toBe(true);
                    expect(plugins(real)).toEqual([`${NAME}@${NEWER}`]);
                    expect(statSync(real).mode & 0o777).toBe(0o640);
                    expect(plugins(globalServer(sandbox))).toEqual(["other", `${NAME}@${NEWER}`]);
                    expect(statSync(globalServer(sandbox)).mode & 0o777).toBe(0o600);
                },
            ),
        TEST_LIMIT_MS,
    );

    test.concurrent(
        "the user edits the settings while a failing command runs: the edit stays",
        () =>
            wholeRun(
                {
                    // Relative to the project folder, in which the plugin runs.
                    env: { MC_STANDIN_MODE: "work-then-fail", MC_STANDIN_WAIT: "release" },
                    prepare: bothGlobal,
                },
                async ({ sandbox, shows }) => {
                    await waitFor(() => sandbox.commandRuns().length === 1, STEP_LIMIT_MS);
                    const edited = (own: string) =>
                        `{\n  // new\n  "model": "a/b",\n  "plugin": ["${own}"]\n}\n`;
                    writeFileSync(globalServer(sandbox), edited(NAME));
                    writeFileSync(join(sandbox.project, "release"), "");
                    await shows(errorTitle);
                    expect(read(globalServer(sandbox))).toBe(edited(NAME));
                    expect(plugins(globalTui(sandbox))).toEqual([[NAME, { a: 1 }]]);
                },
            ),
        TEST_LIMIT_MS,
    );

    test.concurrent(
        "a registry with an older version changes nothing and shows nothing",
        () =>
            wholeRun(
                { published: "0.0.1", prepare: bothGlobal },
                async ({ sandbox, titles, log }) => {
                    await waitFor(() => log().includes("0.0.1 is not newer"), STEP_LIMIT_MS);
                    expect(sandbox.commandRuns()).toEqual([]);
                    expect(plugins(globalServer(sandbox))).toEqual(["other", NAME]);
                    expect(titles).toEqual([startTitle]);
                },
            ),
        TEST_LIMIT_MS,
    );

    test.concurrent(
        "auto_update: false makes no request and shows nothing (#854)",
        () =>
            wholeRun(
                { autoUpdate: false, prepare: bothGlobal },
                async ({ requests, titles, log }) => {
                    await waitFor(() => log().includes("total"), STEP_LIMIT_MS);
                    await Bun.sleep(7000); // timing-ok: a check would start after 5 s; a slow runner cannot make this fail
                    expect(requests).toEqual([]);
                    expect(titles).toEqual([]);
                },
            ),
        TEST_LIMIT_MS,
    );
});
