import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
    __resetProjectIdentityForTests,
    __setProjectIdentityTestHooks,
    resolveProjectIdentity,
    resolveProjectIdentityForSession,
    takeDubiousOwnershipProjectIdentityWarning,
} from "../../features/magic-context/memory/project-identity";
import { rememberGitIdentity } from "../../features/magic-context/memory/project-identity-cache";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { registerContext } from "./context";

const oldIdentity = "git:1111111";
const newIdentity = "git:2222222";
function unixTest(name: string, run: () => Promise<void>) {
    test.skipIf(process.platform === "win32")(name, run, 15_000);
}

async function fixture() {
    const host = await oc2ContextFixture(167, { registerContextHook: false });
    const ready = Promise.withResolvers<Parameters<typeof registerContext>[0]>();
    host.useRelease((context) => {
        ready.resolve(context);
        return registerContext(context);
    });
    await host.restart();
    const context = await ready.promise;
    const root = context.location.directory;
    const git = Bun.which("git");
    if (!git) throw new Error("Git is required for the identity tests");
    const path = process.env.PATH;
    const bin = join(root, "identity-bin");
    mkdirSync(bin);
    writeFileSync(
        join(bin, "git"),
        `#!/bin/sh
if [ "$1" = rev-list ]; then
    echo 1 >> .identity-calls
    if [ -f .identity-error ]; then
        cat .identity-error >&2
        : > .identity-failed
        exit 128
    fi
    sleep "$(cat .identity-delay)"
    cat .identity-roots
fi
`,
        { mode: 0o700 },
    );
    process.env.PATH = `${bin}:${path}`;
    const opened: Array<NonNullable<Awaited<ReturnType<typeof registerContext>>>> = [];
    return {
        root,
        useRealGit: () => {
            process.env.PATH = path;
        },
        git: (cwd: string, ...args: string[]) =>
            execFileSync(
                git,
                ["-c", "user.email=fixture@example.invalid", "-c", "user.name=Fixture", ...args],
                { cwd, encoding: "utf8", windowsHide: true },
            ).trim(),
        repo(i: number, delay: string) {
            const directory = join(root, `project-${i}`);
            mkdirSync(join(directory, ".git"), { recursive: true });
            writeFileSync(join(directory, ".identity-calls"), "");
            writeFileSync(join(directory, ".identity-delay"), delay);
            writeFileSync(join(directory, ".identity-roots"), "2222222\n1111111\n");
            return directory;
        },
        calls: (directory: string) =>
            readFileSync(join(directory, ".identity-calls"), "utf8").length / 2,
        async start(directory: string) {
            const instance = await registerContext({
                ...context,
                location: { directory },
                session: { ...context.session, hook: async () => {} },
            });
            if (!instance) throw new Error("Expected OpenCode 2 registration");
            opened.push(instance);
        },
        async close() {
            process.env.PATH = path;
            try {
                await Promise.all(opened.map((instance) => instance.dispose()));
            } finally {
                await host.cleanup();
                __resetProjectIdentityForTests();
            }
        },
    };
}

async function measure(work: () => Promise<unknown>) {
    const start = performance.now();
    let previous = start;
    let gap = 0;
    const timer = setInterval(() => {
        const now = performance.now();
        gap = Math.max(gap, now - previous);
        previous = now;
    }, 10);
    try {
        await work();
        await Bun.sleep(10);
        return { gap: Math.round(gap), total: Math.round(performance.now() - start) };
    } finally {
        clearInterval(timer);
    }
}

unixTest("two slow Git startups do not block the main thread", async () => {
    const f = await fixture();
    try {
        const single = f.repo(0, "1.5");
        const first = await measure(() => f.start(single));
        const dirs = [f.repo(1, "1.5"), f.repo(2, "1.5")];
        const parallel = await measure(() => Promise.all(dirs.map(f.start)));
        console.log("UP_IDENTITY_SETUP", JSON.stringify({ first, parallel }));
        expect([single, ...dirs].map(f.calls)).toEqual([1, 1, 1]);
        const identities = [single, ...dirs].map((directory) =>
            resolveProjectIdentityForSession(directory),
        );
        expect(identities).toEqual(Array(3).fill(oldIdentity));
        expect(first.gap).toBeLessThan(250);
        expect(parallel.total).toBeLessThan(2_700);
    } finally {
        await f.close();
    }
});

unixTest("a Git timeout keeps the stored session identity", async () => {
    const f = await fixture();
    let now = 100;
    __setProjectIdentityTestHooks({ gitTimeoutMs: 250, nowMs: () => now });
    try {
        const dir = f.repo(0, "1.5");
        rememberGitIdentity(dir, oldIdentity);
        await f.start(dir);
        expect(f.calls(dir)).toBe(1);
        expect(resolveProjectIdentityForSession(dir)).toBe(oldIdentity);
        // Git isn't asked again for a while after a failed try, however often we look.
        expect(resolveProjectIdentity(dir)).toBe(oldIdentity);
        await Bun.sleep(100);
        expect(f.calls(dir)).toBe(1);

        const until = async (done: () => boolean) => {
            const deadline = performance.now() + 2_000;
            while (!done() && performance.now() < deadline) await Bun.sleep(25);
        };
        writeFileSync(join(dir, ".identity-delay"), "0.04");
        writeFileSync(join(dir, ".identity-roots"), "2222222\n");
        const error = join(dir, ".identity-error");
        writeFileSync(error, "fatal: still broken\n");
        now += 300_001;
        expect(resolveProjectIdentity(dir)).toBe(oldIdentity);
        expect(resolveProjectIdentity(dir)).toBe(oldIdentity);
        await until(() => existsSync(join(dir, ".identity-failed")));
        expect(f.calls(dir)).toBe(2);

        // A refresh that failed waits like the first try, then another one follows.
        rmSync(error);
        now += 300_001;
        // The lookup that starts it doesn't wait for git.
        expect(resolveProjectIdentity(dir)).toBe(oldIdentity);
        await until(() => {
            now += 300_001;
            return resolveProjectIdentity(dir) === newIdentity;
        });
        expect(resolveProjectIdentity(dir)).toBe(newIdentity);
        expect(f.calls(dir)).toBe(3);
        expect(resolveProjectIdentityForSession(dir)).toBe(oldIdentity);
    } finally {
        await f.close();
    }
});

unixTest("startup identity matches sync Git and fallbacks", async () => {
    const f = await fixture();
    try {
        const dubious = f.repo(0, "0");
        writeFileSync(join(dubious, ".identity-error"), "fatal: detected dubious ownership\n");
        expect(resolveProjectIdentityForSession(dubious)).toBeUndefined();
        const warning = takeDubiousOwnershipProjectIdentityWarning(dubious);
        __resetProjectIdentityForTests();
        await f.start(dubious);
        expect(resolveProjectIdentityForSession(dubious)).toBeUndefined();
        expect(takeDubiousOwnershipProjectIdentityWarning(dubious)).toBe(warning);

        f.useRealGit();
        const repo = join(f.root, "repo");
        const subfolder = join(repo, "subfolder");
        const worktree = join(f.root, "worktree");
        const unborn = join(f.root, "unborn");
        const plain = join(f.root, "plain");
        mkdirSync(subfolder, { recursive: true });
        mkdirSync(unborn);
        mkdirSync(plain);
        f.git(repo, "init", "-q");
        f.git(unborn, "init", "-q");
        f.git(repo, "commit", "-qm", "first", "--allow-empty");
        const first = f.git(repo, "rev-parse", "HEAD");
        const tree = f.git(repo, "rev-parse", "HEAD^{tree}");
        const other = f.git(repo, "commit-tree", tree, "-m", "other");
        const merged = f.git(repo, "commit-tree", tree, "-p", first, "-p", other, "-m", "merge");
        f.git(repo, "update-ref", "HEAD", merged);
        f.git(repo, "worktree", "add", "-q", "--detach", worktree);
        const dirs = [repo, subfolder, worktree, unborn, plain];
        const identities = () =>
            dirs.map((directory) => resolveProjectIdentityForSession(directory));
        const before = identities();
        expect(before.slice(0, 3)).toEqual(Array(3).fill(`git:${[first, other].sort()[0]}`));
        expect(before[3]).toStartWith("dir:");
        expect(before[4]).toStartWith("dir:");
        __resetProjectIdentityForTests();
        for (const directory of dirs) await f.start(directory);
        expect(identities()).toEqual(before);

        const missingGit = f.repo(1, "0");
        process.env.PATH = missingGit;
        expect(resolveProjectIdentityForSession(missingGit)).toBeUndefined();
        __resetProjectIdentityForTests();
        await f.start(missingGit);
        expect(resolveProjectIdentityForSession(missingGit)).toBeUndefined();
    } finally {
        await f.close();
    }
});

test.skipIf(process.platform === "win32" || process.env.UP_IDENTITY_BENCH !== "1")(
    "bench: twenty locations with 300 ms Git",
    async () => {
        const f = await fixture();
        try {
            const dirs = Array.from({ length: 20 }, (_, i) => f.repo(i, "0.3"));
            const result = await measure(() => Promise.all(dirs.map(f.start)));
            console.log("UP_IDENTITY_BENCH", JSON.stringify(result));
            expect(dirs.map(f.calls)).toEqual(Array(20).fill(1));
        } finally {
            await f.close();
        }
    },
    30_000,
);
