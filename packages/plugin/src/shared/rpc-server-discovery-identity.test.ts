import { afterEach, expect, test } from "bun:test";
import { readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    __resetProjectIdentityForTests,
    __setProjectIdentityTestHooks,
    setHomeProjectPermission,
} from "../features/magic-context/memory/project-identity";
import { MagicContextRpcServer } from "./rpc-server";
import { rpcPortDir } from "./rpc-utils";
import { createTestTempDirFromPath } from "./test-temp-dir";

const tempDirs: string[] = [];

afterEach(() => {
    __resetProjectIdentityForTests();
    for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function discoveryRecords(storageDir: string, directory: string): Record<string, unknown>[] {
    const dir = rpcPortDir(storageDir, directory);
    return readdirSync(dir)
        .filter((name) => name.startsWith("port-") && name.endsWith(".json"))
        .map((name) => JSON.parse(readFileSync(join(dir, name), "utf8")));
}

test("a home folder without project memory still publishes its discovery file, with no project", async () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-rpc-home-project-"));
    tempDirs.push(root);
    const home = join(root, "home");
    const storageDir = join(root, "storage");
    // The server runs in the user's home folder, and allow_home_project is off.
    __setProjectIdentityTestHooks({ homeDirectory: () => home });
    setHomeProjectPermission(false);
    const server = new MagicContextRpcServer(storageDir, home);
    await server.start();
    try {
        const records = discoveryRecords(storageDir, home);
        expect(records).toHaveLength(1);
        expect(records[0]).toMatchObject({ directory: home, projectPath: null });
        expect(typeof records[0]?.port).toBe("number");
    } finally {
        server.stop();
    }
});
