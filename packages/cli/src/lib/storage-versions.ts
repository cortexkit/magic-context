/**
 * Stable storage-version probe for doctor output.
 *
 * Answers the two questions fence incidents require answering: "which upstream
 * migration lane is context.db actually at" and "which lane fence does this binary
 * carry". Before
 * this probe existed, answering them meant hand-rolled greps and raw SELECTs
 * against the DB. Field names are snake_case to mirror the `storage_versions`
 * block of the mc-module status envelope, so fleet probes parse one shape across
 * both surfaces.
 */
import {
    type FailClosedBlockingProcess,
    formatFailClosedBlockingMessage,
} from "@magic-context/core/features/magic-context/fail-closed-block";
import {
    getLiveMigrationBlockingProcesses,
    getPersistedSchemaVersion,
    LATEST_SUPPORTED_VERSION,
    storeHoldsNoTables,
} from "@magic-context/core/features/magic-context/storage-db";
import type { Database as DatabaseType } from "@magic-context/core/shared/sqlite";

export interface StorageVersions {
    /** Max applied upstream-lane migration in context.db (version < 10000). */
    context_db_schema_version: number;
    /** Highest upstream-lane migration this CLI/plugin build supports. */
    plugin_supported_version: number;
}

export interface StorageVersionFenceCheck {
    alarm: boolean;
    message: string;
}

export const STALE_BUILD_RESTART_INSTRUCTION =
    "Magic Context: plugin build is older than its database — restart OpenCode";

/**
 * Classify storage_versions for doctor. A database below this build's upstream
 * lane fence only means migrations are pending; only a database above the fence strands a stale
 * long-running server and is therefore an alarm.
 *
 * `blockingProcesses` may be a function so the process probe runs only when its
 * answer matters. `storeHoldsNoTables` is the runtime's classification of the
 * store (`storeHoldsNoTables` in storage-db.ts): a store that holds no tables is
 * created without the live-process migration guard, so doctor neither reads
 * processes nor reports a blocked upgrade for it. Any other store below this
 * build's version, version 0 included, gets the guard and the alarm.
 */
export function checkStorageVersionFence(
    versions: StorageVersions,
    options: {
        blockingProcesses?:
            | readonly FailClosedBlockingProcess[]
            | (() => readonly FailClosedBlockingProcess[]);
        storeHoldsNoTables?: boolean;
    } = {},
): StorageVersionFenceCheck {
    const {
        context_db_schema_version: databaseVersion,
        plugin_supported_version: supportedVersion,
    } = versions;
    if (databaseVersion > supportedVersion) {
        return {
            alarm: true,
            message:
                `Upstream migration fence alarm: context.db is v${databaseVersion}, but this build supports through v${supportedVersion}. ` +
                `${STALE_BUILD_RESTART_INSTRUCTION}.`,
        };
    }
    if (options.storeHoldsNoTables === true) {
        return {
            alarm: false,
            message: `New store: context.db holds no tables yet; this build creates it at v${supportedVersion} on first start.`,
        };
    }
    if (databaseVersion < supportedVersion) {
        const blockingProcesses =
            typeof options.blockingProcesses === "function"
                ? options.blockingProcesses()
                : options.blockingProcesses;
        if (blockingProcesses && blockingProcesses.length > 0) {
            return {
                alarm: true,
                message: formatFailClosedBlockingMessage({
                    kind: "migration_guard",
                    persistedVersion: databaseVersion,
                    supportedVersion,
                    blockingProcesses,
                }),
            };
        }
        return {
            alarm: false,
            message: `Upstream migrations pending: context.db is v${databaseVersion}; this build supports through v${supportedVersion}.`,
        };
    }
    return {
        alarm: false,
        message: `Upstream migration fence: context.db and this build are both v${supportedVersion}.`,
    };
}

/**
 * The doctor's fence check for the store open on `db` in `storageDir`, with the
 * live processes that would block an upgrade read only when the runtime would
 * run the migration guard on this store. The Pi and OpenCode doctors both use it.
 */
export function checkLiveStorageVersionFence(
    db: DatabaseType,
    versions: StorageVersions,
    storageDir: string,
): StorageVersionFenceCheck {
    return checkStorageVersionFence(versions, {
        blockingProcesses: () => getLiveMigrationBlockingProcesses(storageDir),
        storeHoldsNoTables: storeHoldsNoTables(db),
    });
}

/** Read the persisted upstream-lane version and pair it with this build's supported-version fence. Read-only. */
export function readStorageVersions(db: DatabaseType): StorageVersions {
    return {
        context_db_schema_version: getPersistedSchemaVersion(db),
        plugin_supported_version: LATEST_SUPPORTED_VERSION,
    };
}

/** One-line rendering used by doctor output and diagnostics. */
export function formatStorageVersions(versions: StorageVersions): string {
    return (
        `Storage versions: context_db_schema_version=${versions.context_db_schema_version}, ` +
        `plugin_supported_version=${versions.plugin_supported_version}`
    );
}
