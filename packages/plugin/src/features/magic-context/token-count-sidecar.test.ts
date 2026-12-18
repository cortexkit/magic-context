import { expect, spyOn, test } from "bun:test";
import {
    mkdirSync,
    readdirSync,
    readFileSync,
    statSync,
    unlinkSync,
    utimesSync,
    writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { estimateTokens } from "../../hooks/magic-context/read-session-formatting";
import * as exact from "../../hooks/magic-context/token-count-exact";
import { getMagicContextStorageDir } from "../../shared/data-path";
import { createTestTempDir } from "../../shared/test-temp-dir";
import {
    countWithTokenSidecar,
    finishTokenCountSidecar,
    removeTokenCountSidecar,
    sweepTokenCountSidecars,
    withTokenCountSidecar,
} from "./token-count-sidecar";

const sessionId = "durable-count/session";
const firstIdentity = "12".repeat(32);
const secondIdentity = "ab".repeat(32);
const enoughText = "line of distinctively ordinary text #45\n".repeat(8_000);

async function fixture(run: (directory: string) => Promise<void>): Promise<void> {
    const previous = process.env.XDG_DATA_HOME;
    const tmp = createTestTempDir("token-count-sidecar-");
    process.env.XDG_DATA_HOME = tmp.dir;
    try {
        await run(join(getMagicContextStorageDir(), "token-counts"));
    } finally {
        removeTokenCountSidecar(sessionId);
        if (previous === undefined) delete process.env.XDG_DATA_HOME;
        else process.env.XDG_DATA_HOME = previous;
        tmp.cleanup();
    }
}

function evictMemory(): void {
    // The restarted process has no hash map; evict the same map without spawning a host.
    for (let index = 0; index < 5; index++) withTokenCountSidecar(`unrelated-${index}`, () => {});
}

function finishWriter(): Promise<void> {
    return new Promise((resolve) => setImmediate(resolve));
}

function countPass<T>(measure: () => T, served = true): T {
    return withTokenCountSidecar(sessionId, () => {
        const result = measure();
        finishTokenCountSidecar(served);
        return result;
    });
}

test("persisted counts match fresh encodes without calling the encoder again", async () => {
    await fixture(async (directory) => {
        const examples = [
            "naïve café 👩🏽‍💻 絵文字 漢字 हिन्दी",
            "repeated   spaces\r\n  padded\0log",
            "a".repeat(45_000),
            "<EOT> literal special token",
            "start-\ud800-end",
            "start-\ud801-end",
            enoughText,
        ];
        const expected = examples.map((part) => estimateTokens(part));
        expect(countPass(() => examples.map((part) => estimateTokens(part, "session")))).toEqual(
            expected,
        );
        await finishWriter();
        const files = readdirSync(directory);
        expect(files).toHaveLength(1);
        const path = join(directory, files[0]!);
        expect(statSync(directory).mode & 0o777).toBe(0o700);
        expect(statSync(path).mode & 0o777).toBe(0o600);
        expect(readFileSync(path).includes("ordinary text")).toBe(false);
        evictMemory();
        const encode = spyOn(exact, "countTokensExactly");
        try {
            expect(
                countPass(() => examples.map((part) => estimateTokens(part, "session"))),
            ).toEqual(expected);
            expect(encode).not.toHaveBeenCalled();
            evictMemory();
            unlinkSync(path);
            expect(
                countPass(() => examples.map((part) => estimateTokens(part, "session")), false),
            ).toEqual(expected);
            expect(encode).toHaveBeenCalledTimes(examples.length);
        } finally {
            encode.mockRestore();
        }
    });
});

for (const variant of [
    "tokenizer mismatch",
    "corrupt payload",
    "truncated record",
    "oversized file",
]) {
    test(`ignores a ${variant} and replaces it on the next large pass`, async () => {
        await fixture(async (directory) => {
            const count = (identity: string, value: number) =>
                countPass(() =>
                    countWithTokenSidecar(
                        enoughText,
                        () => identity,
                        () => value,
                    ),
                );
            expect(count(firstIdentity, 100)).toBe(100);
            await finishWriter();
            const path = join(directory, readdirSync(directory)[0]!);
            const data = readFileSync(path);
            let identity = firstIdentity;
            if (variant === "tokenizer mismatch") identity = secondIdentity;
            if (variant === "corrupt payload") {
                data.writeUInt32LE(99, data.length - 4);
                writeFileSync(path, data);
            }
            if (variant === "truncated record") writeFileSync(path, data.subarray(0, -1));
            if (variant === "oversized file") writeFileSync(path, Buffer.alloc(2_000_100));
            evictMemory();
            expect(count(identity, 123)).toBe(123);
            await finishWriter();
            evictMemory();
            expect(count(identity, 456)).toBe(123);
        });
    });
}

test("small and refused passes do not write, and deletion cancels a queued write", async () => {
    await fixture(async (directory) => {
        const count = (text: string) =>
            countWithTokenSidecar(
                text,
                () => firstIdentity,
                () => 1,
            );
        mkdirSync(directory, { recursive: true, mode: 0o700 });
        countPass(() => count("tiny prompt"));
        countPass(() => count(enoughText), false);
        await finishWriter();
        expect(readdirSync(directory)).toEqual([]);
        countPass(() => count(`${enoughText} changed`));
        removeTokenCountSidecar(sessionId);
        await finishWriter();
        expect(readdirSync(directory)).toEqual([]);
        countPass(() => count(enoughText));
        await finishWriter();
        expect(readdirSync(directory)).toHaveLength(1);
        removeTokenCountSidecar(sessionId);
        expect(readdirSync(directory)).toEqual([]);
    });
});

test("maintenance removes expired cache files without touching recent or unrelated files", async () => {
    await fixture(async (directory) => {
        countPass(() =>
            countWithTokenSidecar(
                enoughText,
                () => firstIdentity,
                () => 1,
            ),
        );
        await finishWriter();
        const stale = join(directory, readdirSync(directory)[0]!);
        const staleTime = new Date(Date.now() - 31 * 24 * 60 * 60 * 1000);
        utimesSync(stale, staleTime, staleTime);
        const recent = `${"a".repeat(32)}.counts`;
        writeFileSync(join(directory, recent), "fixture", { mode: 0o600 });
        const unrelated = "different-file.txt";
        writeFileSync(join(directory, unrelated), "fixture", { mode: 0o600 });
        utimesSync(join(directory, unrelated), staleTime, staleTime);
        sweepTokenCountSidecars();
        expect(readdirSync(directory).sort()).toEqual([recent, unrelated]);
    });
});
