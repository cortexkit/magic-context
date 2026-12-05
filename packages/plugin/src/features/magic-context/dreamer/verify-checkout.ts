import { execFile } from "node:child_process";
import { promisify } from "node:util";

const exec = promisify(execFile);

// Permit up to ten missed commits so a small merge batch does not stop nightly verification.
const MAX_VERIFY_COMMITS_BEHIND = 10;

export async function verifyCheckoutSkipReason(directory: string): Promise<string | undefined> {
    const options = {
        cwd: directory,
        encoding: "utf8" as const,
        timeout: 5_000,
        maxBuffer: 4_096,
        windowsHide: true,
    };
    try {
        const head = await exec("git", ["rev-parse", "--abbrev-ref", "HEAD"], options);
        if (head.stdout.trim() === "HEAD") return "project checkout has a detached HEAD";

        const result = await exec("git", ["rev-list", "--count", "HEAD..@{upstream}"], options);
        const count = result.stdout.trim();
        if (!/^\d+$/.test(count)) return undefined;
        const behind = Number(count);
        if (Number.isSafeInteger(behind) && behind > MAX_VERIFY_COMMITS_BEHIND) {
            return `project checkout is ${behind} commits behind its upstream branch`;
        }
    } catch {
        // Without a local upstream or a usable Git result, keep the current verification behavior.
    }
    return undefined;
}
