import { expect } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { delimiter, join } from "node:path";
import type { MockProvider } from "./mock-provider/server";
import { openTestDb } from "./test-db";

const GIT_DELAY_SECONDS = 3;

export function slowProjectGit(workdir: string, root: string, commitMessage: string) {
    const realGit = Bun.which("git");
    if (!realGit) throw new Error("Git is required for the project identity test");
    const git = (...args: string[]) => execFileSync(realGit, args, {
        cwd: workdir,
        encoding: "utf8",
        env: {
            HOME: root,
            GIT_CONFIG_NOSYSTEM: "1",
            GIT_AUTHOR_NAME: "E2E",
            GIT_AUTHOR_EMAIL: "e2e@example.invalid",
            GIT_COMMITTER_NAME: "E2E",
            GIT_COMMITTER_EMAIL: "e2e@example.invalid",
        },
    }).trim();
    git("init", "-q", "--template=");
    git("commit", "-q", "--allow-empty", "-m", commitMessage);
    const identity = `git:${git("rev-parse", "HEAD")}`;

    const bin = join(root, "bin");
    const trace = join(root, "git-root-probe.log");
    mkdirSync(bin);
    writeFileSync(trace, "");
    writeFileSync(join(bin, "git"), `#!/bin/sh
if [ "$#" -eq 3 ] && [ "$1" = rev-list ] && [ "$2" = --max-parents=0 ] && [ "$3" = HEAD ]; then
    printf 'start %s\n' "$$" >> "$MC_E2E_GIT_TRACE"
    sleep ${GIT_DELAY_SECONDS}
    printf 'end %s\n' "$$" >> "$MC_E2E_GIT_TRACE"
fi
exec "$MC_E2E_REAL_GIT" "$@"
`, { mode: 0o700 });
    const readTrace = () => readFileSync(trace, "utf8");
    return {
        identity,
        env: {
            PATH: [bin, process.env.PATH].join(delimiter),
            MC_E2E_GIT_TRACE: trace,
            MC_E2E_REAL_GIT: realGit,
        },
        trace: readTrace,
        async waitForStart(signal: AbortSignal) {
            while (!readTrace().includes("start ")) {
                signal.throwIfAborted();
                await Bun.sleep(20);
            }
        },
    };
}

export async function sampleHealthDuringGit(
    git: ReturnType<typeof slowProjectGit>,
    health: (signal: AbortSignal) => Promise<Response>,
    signal: AbortSignal,
    turn: Promise<unknown>,
) {
    let turnFinished = false;
    const finish = () => { turnFinished = true; };
    void turn.then(finish, finish);
    await git.waitForStart(signal);
    const windows = new Map<string, {
        lastSuccess: number;
        maxGap: number;
        finished: boolean;
        responses: number;
    }>();
    const observe = () => {
        const now = performance.now();
        for (const [, event, pid] of git.trace().matchAll(/^(start|end) (\d+)$/gm)) {
            const window = windows.get(pid!);
            if (event === "start" && !window) {
                windows.set(pid!, { lastSuccess: now, maxGap: 0, finished: false, responses: 0 });
            } else if (event === "end" && window && !window.finished) {
                window.maxGap = Math.max(window.maxGap, now - window.lastSuccess);
                window.finished = true;
            }
        }
    };
    // The host can run rev-list before the plugin starts its own Git subprocess.
    // Poll until the turn ends so a responsive host probe cannot hide a blocked plugin probe.
    while (!turnFinished) {
        signal.throwIfAborted();
        observe();
        const pending = [...windows.values()].filter((window) => !window.finished);
        if (pending.length) {
            try {
                const response = await health(AbortSignal.timeout(500));
                await response.arrayBuffer();
                if (response.ok) {
                    observe();
                    const now = performance.now();
                    for (const window of pending) {
                        if (window.finished) continue;
                        window.maxGap = Math.max(window.maxGap, now - window.lastSuccess);
                        window.lastSuccess = now;
                        window.responses++;
                    }
                }
            } catch {
                // A missed probe is counted in the gap between successful replies.
            }
        }
        await Bun.sleep(50);
    }
    observe();
    return [...windows].flatMap(([pid, window]) => window.finished
        ? [{ pid, responses: window.responses, maxGap: Math.round(window.maxGap) }]
        : []);
}

export function expectResponsiveGitWait(windows: Awaited<ReturnType<typeof sampleHealthDuringGit>>) {
    // Allow up to 2.5 seconds of missed 50 ms samples on a busy runner. A sync
    // Git call blocks the whole three-second window and cannot serve even one.
    expect(windows.length).toBeGreaterThan(0);
    for (const { pid, responses, maxGap } of windows) {
        expect(responses, `health replies during Git process ${pid}`).toBeGreaterThan(0);
        expect(maxGap, `longest health gap during Git process ${pid} (ms)`).toBeLessThan(2500);
    }
}

export function expectPromptDuringGit(traceAtSubmission: string | undefined) {
    expect(traceAtSubmission).toMatch(/^start \d+$/m);
    expect(traceAtSubmission).not.toMatch(/^end \d+$/m);
}

export function expectManagedFirstRequest(mock: MockProvider, model: string, prompt: string) {
    const requests = mock.requests().filter((request) => request.body.model === model);
    expect(requests).toHaveLength(1);
    const { body } = requests[0]!;
    expect(JSON.stringify(body.messages ?? body.input)).toContain(`§1§ ${prompt}`);
    const tools = (body.tools as { name?: string }[] | undefined)?.map((tool) => tool.name);
    expect(tools).toContain("ctx_expand");
    expect(tools).toContain("ctx_reduce");
}

export function expectGitProject(dbPath: string, sessionId: string, harness: string, identity: string) {
    const db = openTestDb(dbPath, { readonly: true });
    try {
        expect(db.query("SELECT project_path FROM session_projects WHERE session_id = ? AND harness = ?")
            .get(sessionId, harness)).toEqual({ project_path: identity });
    } finally {
        db.close();
    }
}
