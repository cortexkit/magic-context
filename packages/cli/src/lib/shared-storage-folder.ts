import { describeLinkedStorageSkip } from "@magic-context/core/features/magic-context/storage-db";
import { inspectSharedStorageFolder } from "@magic-context/core/shared/storage-permissions";

/**
 * What to tell the person when the data folder is a link to a folder that Magic
 * Context can't close to other accounts, because it also belongs to something
 * else. Null when nothing is open.
 */
export function describeSharedStorageFolder(storageDir: string): string | null {
    const folder = inspectSharedStorageFolder(storageDir);
    if (!folder) return null;
    const reason = describeLinkedStorageSkip(folder.reason);
    if (folder.openEntries > 0) {
        const files = folder.openEntries === 1 ? "file or folder" : "files and folders";
        return `Other accounts on this computer can still open ${folder.openEntries} of Magic Context's ${files} in ${folder.target}, because ${reason}; start Magic Context once to close them, or move its data to a folder of its own.`;
    }
    return `Other accounts on this computer can still open the folder ${folder.target} and see the file names in it, because ${reason}; to close it, move Magic Context's data to a folder of its own.`;
}
