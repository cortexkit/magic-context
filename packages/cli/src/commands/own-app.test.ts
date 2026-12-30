import { expect, test } from "bun:test";
import { mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";

const cli = resolve(import.meta.dir, "../index.ts");
type App = "opencode2" | "pi";

/** A home in which `doctor --force` has something to change for each app. */
function home(record?: { app: App; state: "moving" | "new_plugin" }) {
    const temp = createTestTempDir("cli-own-app-");
    const at = (path: string) => join(temp.dir, path);
    const write = (path: string, content: string, mode?: number) => {
        mkdirSync(dirname(at(path)), { recursive: true });
        writeFileSync(at(path), content, { mode });
    };
    const opencode = "@cortexkit/opencode-magic-context";
    write("home/config/opencode/opencode.json", JSON.stringify({ plugin: [opencode] }));
    write("home/config/opencode/magic-context.jsonc", '{"enabled":true}');
    write(
        `home/cache/opencode/packages/${opencode}@latest/node_modules/${opencode}/package.json`,
        JSON.stringify({ name: opencode, version: "0.1.0" }),
    );
    write("home/agent/settings.json", '{"packages":["npm:other-pi-extension"]}');
    write("home/agent/magic-context.jsonc", '{"clear_reasoning_age":3}');
    // Old enough to be refused as a database, but there for a command that opens it.
    write("home/mc/context.db", "");
    // Neither stand-in may be started for more than its version.
    for (const [name, version] of [
        ["opencode", "2.0.22"],
        ["pi", "1.12.0"],
    ])
        write(
            `bin/${name}`,
            `#!/bin/sh\necho "${name} $*" >> "${at("calls")}"\necho ${version}\n`,
            0o755,
        );
    write("calls", "");
    if (record) {
        const now = Date.now();
        write(
            `home/data/cortexkit/setup/own-apps/${record.app}.json`,
            JSON.stringify({
                schema: "ck.own-app/v1",
                app: record.app,
                state: record.state,
                parts: ["magic-context"],
                config_dirs: [at(record.app === "pi" ? "home/agent" : "home/config/opencode")],
                since_ms: now,
                ...(record.state === "moving" && { until_ms: now + 300_000 }),
            }),
        );
    }
    mkdirSync(at("tmp"));
    const files = () =>
        Object.fromEntries(
            readdirSync(at("home"), { recursive: true, withFileTypes: true })
                .filter((entry) => entry.isFile())
                .map((entry) => join(entry.parentPath, entry.name))
                .sort()
                .map((path) => [path.slice(at("home").length), readFileSync(path, "utf8")]),
        );
    const run = async (...args: string[]) => {
        const child = Bun.spawn([process.execPath, cli, ...args], {
            cwd: at("home"),
            env: {
                PATH: `${at("bin")}:${process.env.PATH}`,
                HOME: at("home"),
                PI_CODING_AGENT_DIR: at("home/agent"),
                XDG_CONFIG_HOME: at("home/config"),
                XDG_DATA_HOME: at("home/data"),
                XDG_STATE_HOME: at("home/state"),
                XDG_RUNTIME_DIR: at("home/runtime"),
                XDG_CACHE_HOME: at("home/cache"),
                MAGIC_CONTEXT_STORAGE_DIR: at("home/mc"),
                TMPDIR: at("tmp"),
                TMP: at("tmp"),
                TEMP: at("tmp"),
                // Bun would keep its compiled copies of the CLI's sources in this home.
                BUN_RUNTIME_TRANSPILER_CACHE_PATH: "0",
                // A closed port, so that the look for the newest version fails at once.
                npm_config_registry: "http://127.0.0.1:9",
                npm_config_fetch_retries: "0",
            },
            stdin: "ignore",
            stdout: "pipe",
            stderr: "pipe",
            windowsHide: true,
        });
        const [stdout, stderr, exitCode] = await Promise.all([
            new Response(child.stdout).text(),
            new Response(child.stderr).text(),
            child.exited,
        ]);
        return { output: stdout + stderr, exitCode };
    };
    const calls = () => readFileSync(at("calls"), "utf8").split("\n").filter(Boolean);
    return { files, run, calls, cleanup: temp.cleanup };
}

// The stand-ins for the apps are shell scripts.
const posix = test.skipIf(process.platform === "win32");

for (const [app, harness, name] of [
    ["opencode2", "opencode", "OpenCode 2"],
    ["pi", "pi", "Pi"],
] as const) {
    for (const command of ["doctor", "setup"] as const) {
        posix(
            `${command} changes nothing for ${name} once CortexKit looks after it`,
            async () => {
                const owned = home({ app, state: "new_plugin" });
                try {
                    const before = owned.files();
                    const force = command === "doctor" ? ["--force"] : ["--no-dashboard"];
                    const { output, exitCode } = await owned.run(
                        command,
                        "--harness",
                        harness,
                        ...force,
                    );
                    expect(output).toContain(`${name} CortexKit Setup state: new_plugin`);
                    expect(output).toContain("nothing was checked or changed");
                    expect(owned.files()).toEqual(before);
                    expect(owned.calls().filter((call) => !call.endsWith(" --version"))).toEqual(
                        [],
                    );
                    expect(exitCode).toBe(0);
                } finally {
                    owned.cleanup();
                }
            },
            60_000,
        );
    }

    posix(
        `doctor --force does change files for ${name} without a record`,
        async () => {
            const free = home();
            try {
                const before = free.files();
                const { output } = await free.run("doctor", "--harness", harness, "--force");
                expect(output).not.toContain("CortexKit Setup state");
                expect(free.files()).not.toEqual(before);
            } finally {
                free.cleanup();
            }
        },
        60_000,
    );

    posix(
        `no command touches anything while Setup moves the data of ${name}`,
        async () => {
            const moving = home({ app, state: "moving" });
            try {
                const before = moving.files();
                for (const args of [
                    ["doctor", "--harness", "omp", "--force"],
                    ["doctor", "--clear"],
                    ["doctor", "repair-db"],
                    ["setup", "--harness", harness],
                ]) {
                    const { output, exitCode } = await moving.run(...args);
                    expect(output).toContain(`${name} CortexKit Setup state: moving`);
                    expect(output).toContain("Run this command again when Setup is done.");
                    expect(exitCode).toBe(1);
                }
                expect(moving.files()).toEqual(before);
                expect(moving.calls()).toEqual([]);
            } finally {
                moving.cleanup();
            }
        },
        60_000,
    );
}

posix(
    "Oh My Pi keeps this plugin's doctor when CortexKit looks after Pi",
    async () => {
        const owned = home({ app: "pi", state: "new_plugin" });
        try {
            const { output } = await owned.run("doctor", "--harness", "omp");
            expect(output).not.toContain("CortexKit Setup state");
            expect(output).toContain("Oh My Pi");
        } finally {
            owned.cleanup();
        }
    },
    60_000,
);
