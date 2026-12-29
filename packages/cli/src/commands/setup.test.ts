import { afterEach, expect, test } from "bun:test";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { isolatedTestGitEnv } from "@magic-context/core/shared/test-git-env";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";

const dirs: string[] = [];
afterEach(() => {
    for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

test("Pi setup does not restore an entry that CortexKit Setup removed", async () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-pi-owned-setup-"));
    dirs.push(root);
    const data = join(root, "data");
    const agent = join(root, "agent");
    const records = join(data, "cortexkit", "setup", "own-apps");
    mkdirSync(records, { recursive: true });
    mkdirSync(agent);
    writeFileSync(
        join(records, "pi.json"),
        JSON.stringify({
            schema: "ck.own-app/v1",
            app: "pi",
            state: "new_plugin",
            parts: ["magic-context"],
            config_dirs: [agent],
            since_ms: Date.now(),
        }),
    );
    const entry = fileURLToPath(new URL("../index.ts", import.meta.url));
    const child = Bun.spawn(
        [process.execPath, entry, "setup", "--harness", "pi", "--no-dashboard"],
        {
            cwd: root,
            env: {
                PATH: process.env.PATH,
                HOME: root,
                PI_CODING_AGENT_DIR: agent,
                XDG_DATA_HOME: data,
                XDG_CONFIG_HOME: join(root, "config"),
                MAGIC_CONTEXT_STORAGE_DIR: join(root, "storage"),
            },
            stdin: "ignore",
            stdout: "pipe",
            stderr: "pipe",
            windowsHide: true,
        },
    );
    const [stdout, stderr, exitCode] = await Promise.all([
        new Response(child.stdout).text(),
        new Response(child.stderr).text(),
        child.exited,
    ]);
    expect(exitCode).toBe(0);
    expect(stdout + stderr).toContain("Pi CortexKit Setup state: new_plugin");
    expect(stdout + stderr).not.toContain("Restart your Pi session");
    expect(existsSync(join(agent, "settings.json"))).toBe(false);
    expect(existsSync(join(root, "storage"))).toBe(false);
});

test.each([
    null,
    "dist/\r\n",
    ".cortexkit/magic-context/\n",
])("setup leaves repository gitignore untouched (%j)", async (existing) => {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-setup-ignore-"));
    dirs.push(dir);
    const init = Bun.spawn(["git", "init", "-q"], {
        env: isolatedTestGitEnv(),
        cwd: dir,
        windowsHide: true,
        stdout: "pipe",
        stderr: "pipe",
    });
    expect(await init.exited).toBe(0);
    const ignorePath = join(dir, ".gitignore");
    if (existing !== null) writeFileSync(ignorePath, existing);
    const source = fileURLToPath(new URL(".", import.meta.url));
    // Isolate module mocks so the real host setup tests keep their dependencies.
    const script = `
            import { mock } from "bun:test";
            const source = ${JSON.stringify(source)};
            const noop = () => {};
            mock.module(source + "../lib/prompts.ts", () => ({ intro: noop, outro: noop, note: noop,
                log: { info: noop, warn: noop, error: noop, step: noop } }));
            mock.module(source + "../lib/harness-select.ts", () => ({ resolveAdaptersForCommand: async () =>
                [{ kind: "pi", displayName: "Pi", pluginPackageName: "test-plugin" }] }));
            mock.module(source + "../lib/dashboard-install.ts", () => ({ offerDashboardInstall: async () => {} }));
            mock.module(source + "doctor-store.ts", () => ({ runDoctorStoreInit: () => 0 }));
            let configured = 0;
            for (const name of ["setup-pi", "setup-omp", "setup-opencode"]) {
                mock.module(source + name + ".ts", () => ({ runSetup: async () => { configured++; return 0; } }));
            }
            const { runSetup } = await import(source + "setup.ts");
            console.log("setup-result", await runSetup(["--harness", "pi", "--no-dashboard"]), configured);
        `;
    const child = Bun.spawn([process.execPath, "--eval", script], {
        cwd: dir,
        windowsHide: true,
        env: process.env,
        stdout: "pipe",
        stderr: "pipe",
    });
    const [output, errors, code] = await Promise.all([
        new Response(child.stdout).text(),
        new Response(child.stderr).text(),
        child.exited,
    ]);
    expect(errors).toBe("");
    expect(code).toBe(0);
    expect(output).toContain("setup-result 0 1");
    if (existing === null) expect(existsSync(ignorePath)).toBe(false);
    else expect(readFileSync(ignorePath)).toEqual(Buffer.from(existing));
    expect(existsSync(join(dir, ".cortexkit"))).toBe(false);
});
