import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { withTestTempDir } from "./test-temp-dir";

const preload = fileURLToPath(new URL("../../test-preload.ts", import.meta.url));

/**
 * Runs one passing test file under the package preload with `cwd` set to a
 * fresh folder that stands in for the repository root, after writing a
 * `context.db` at `store` (relative to that folder). The preload's leak scan
 * then walks that folder.
 */
function runWithStoreAt(store: string) {
    return withTestTempDir("mc-plugin-preload-leak-scan-", (cwd) => {
        const path = join(cwd, store);
        mkdirSync(join(path, ".."), { recursive: true });
        writeFileSync(path, "a store this run did not create\n");
        const probe = join(cwd, "probe.test.ts");
        writeFileSync(
            probe,
            'import { expect, test } from "bun:test";\ntest("probe", () => expect(1).toBe(1));\n',
        );
        const child = spawnSync(process.execPath, ["test", "--preload", preload, probe], {
            cwd,
            encoding: "utf8",
            timeout: 30_000,
            windowsHide: true,
        });
        if (child.error) throw child.error;
        return { status: child.status, output: child.stdout + child.stderr, store };
    });
}

test("the preload leak scan skips a store under the cwd's top-level target folder", () => {
    const run = runWithStoreAt("target/scratch/other-task/crates/testdata/context.db");
    expect(run.output).not.toContain("Test storage leaked");
    expect(run.output).toContain("1 pass");
    expect(run.status).toBe(0);
});

test("the preload leak scan still fails on a store inside a package folder", () => {
    const run = runWithStoreAt("packages/plugin/leaked/context.db");
    expect(run.status).toBe(1);
    expect(run.output).toContain("Test storage leaked into the package directory");
    expect(run.output).toContain(run.store);
});

test("the preload leak scan skips only the top-level target folder, not a nested one", () => {
    const run = runWithStoreAt("packages/plugin/target/context.db");
    expect(run.status).toBe(1);
    expect(run.output).toContain("Test storage leaked into the package directory");
    expect(run.output).toContain(run.store);
});
