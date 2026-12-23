import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { isRecord } from "../shared/record-type-guard";

export const PACKAGE_NAME = "@cortexkit/opencode-magic-context";

const MAX_FOLDERS = 10;

/**
 * The version in the nearest `package.json` with our package name, looking in
 * `folder` and the folders above it, ten in total. Null when there is none, or
 * when it has no version. A `package.json` of another package is passed over.
 */
export function packageVersionAbove(folder: string): string | null {
    let current = folder;
    for (let looked = 0; looked < MAX_FOLDERS; looked++) {
        let manifest: unknown;
        try {
            manifest = JSON.parse(readFileSync(join(current, "package.json"), "utf8"));
        } catch {
            // Missing or unreadable: the folder above may have the right one.
        }
        if (isRecord(manifest) && manifest.name === PACKAGE_NAME) {
            return typeof manifest.version === "string" && manifest.version
                ? manifest.version
                : null;
        }
        const parent = dirname(current);
        if (parent === current) break;
        current = parent;
    }
    return null;
}

/** Version of the package this code runs from, read from disk at each call. */
export function runningPackageVersion(): string | null {
    return packageVersionAbove(dirname(fileURLToPath(import.meta.url)));
}
