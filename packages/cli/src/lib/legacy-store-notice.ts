import { existsSync } from "node:fs";
import { join } from "node:path";
import { isPathTaken } from "@magic-context/core/features/magic-context/legacy-store-import";
import { getLegacyOpenCodeMagicContextStorageDir } from "@magic-context/core/shared/data-path";

/**
 * What to tell the person when the store of an older OpenCode-only version has
 * not reached the shared location, for example because the copy failed. Null when
 * there is nothing to copy. A start copies only while the shared name is free.
 */
export function describeUncopiedLegacyStore(sharedDbPath: string): string | null {
    const legacyDbPath = join(getLegacyOpenCodeMagicContextStorageDir(), "context.db");
    if (!existsSync(legacyDbPath) || isPathTaken(sharedDbPath)) return null;
    return `The Magic Context data of an older version is still in ${legacyDbPath} and not yet in ${sharedDbPath}. The next start of the plugin copies it. If this warning stays after a start, the Magic Context log says why the copy failed.`;
}
