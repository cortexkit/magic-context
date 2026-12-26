import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { getLegacyOpenCodeMagicContextStorageDir } from "@magic-context/core/shared/data-path";
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";
import { describeUncopiedLegacyStore } from "./legacy-store-notice";

const saved = process.env.XDG_DATA_HOME;
let root: string;
let shared: string;

beforeEach(() => {
    root = createTestTempDirFromPath(join(tmpdir(), "mc-legacy-notice-"));
    process.env.XDG_DATA_HOME = root;
    shared = join(root, "cortexkit", "magic-context", "context.db");
    mkdirSync(dirname(shared), { recursive: true });
});

afterEach(() => {
    if (saved === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = saved;
    rmSync(root, { recursive: true, force: true });
});

function writeLegacyStore(): string {
    const legacy = join(getLegacyOpenCodeMagicContextStorageDir(), "context.db");
    mkdirSync(dirname(legacy), { recursive: true });
    writeFileSync(legacy, "old");
    return legacy;
}

test("an old store that was not copied is named", () => {
    expect(describeUncopiedLegacyStore(shared)).toBeNull();
    const legacy = writeLegacyStore();
    expect(describeUncopiedLegacyStore(shared)).toContain(legacy);
});

test("the old store stays after the copy, and is no news then", () => {
    writeLegacyStore();
    writeFileSync(shared, "new");
    expect(describeUncopiedLegacyStore(shared)).toBeNull();
});

test.skipIf(process.platform === "win32")("a start doesn't copy over a dangling link", () => {
    writeLegacyStore();
    symlinkSync(join(root, "missing.db"), shared);
    expect(describeUncopiedLegacyStore(shared)).toBeNull();
});
