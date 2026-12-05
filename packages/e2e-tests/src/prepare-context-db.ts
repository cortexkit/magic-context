import { join } from "node:path";
import { openDatabase } from "../../plugin/src/features/magic-context/storage-db";

/**
 * Create the current Magic Context schema before starting an isolated harness.
 *
 * A production migration guard treats every other live Pi process as a possible
 * holder of the user's shared database. No external process can hold an e2e
 * database under a fresh data directory, so initializing it in the test process
 * prevents an unrelated local Pi session from making the extension fail closed.
 */
export function prepareContextDatabase(dataDir: string): void {
  prepareContextStore(join(dataDir, "cortexkit", "magic-context"));
}

/**
 * Same as prepareContextDatabase, for a store directory named directly, as
 * MAGIC_CONTEXT_STORAGE_DIR names it. A test that starts hidden Pi children
 * itself uses this where production has the parent host create the store
 * before it starts any child.
 */
export function prepareContextStore(storageDir: string): void {
  const dbPath = join(storageDir, "context.db");
  if (!openDatabase(dbPath)) throw new Error(`failed to initialize isolated context database at ${dbPath}`);
}
