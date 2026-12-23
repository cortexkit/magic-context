import { lstatSync, statSync } from "node:fs";

/**
 * Whether `path` is a file of this account, or a link of this account to a file.
 * On Linux all accounts share one temp folder, and `doctor --issue` must not put
 * another account's log or dump into a public report.
 *
 * `uid` is for tests; null means a system without user ids, such as Windows.
 */
export function isOwnFile(
    path: string,
    uid: number | null = process.getuid?.() ?? null,
): boolean {
    try {
        return (uid === null || lstatSync(path).uid === uid) && statSync(path).isFile();
    } catch {
        return false;
    }
}
