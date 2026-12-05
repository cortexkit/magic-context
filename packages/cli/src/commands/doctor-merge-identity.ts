import { createHash } from "node:crypto";
import { existsSync, mkdtempSync, readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import {
    directoryFallback,
    resolveProjectIdentityStrict,
} from "@magic-context/core/features/magic-context/memory/project-identity";
import {
    projectDirectoryKey,
    readRememberedGitIdentity,
} from "@magic-context/core/features/magic-context/memory/project-identity-cache";
import {
    auditIdentityMerge,
    countIdentityRows,
    type IdentityMergeReport,
    mergeProjectIdentities,
} from "@magic-context/core/features/magic-context/storage-identity-merge";
import { getMagicContextStorageDir } from "@magic-context/core/shared/data-path";
import { resolveOpenCodeDbPath } from "@magic-context/core/shared/opencode-db-path";
import type { Database } from "@magic-context/core/shared/sqlite";
import { configureContextDatabasePragmas } from "@magic-context/core/shared/sqlite-context-pragmas";
import {
    ensureStorageDirectorySync,
    writeStorageFileAtomicSync,
} from "@magic-context/core/shared/storage-permissions";
import { helpHint } from "../lib/cli-help";
import { commandTokens } from "../lib/cli-options";
import {
    CLI_SCHEMA_FLOOR_VERSION,
    openExistingContextDatabase,
    openExistingDatabase,
} from "../lib/database-access";
import { availableDiskBytes, checkDiskSpace, existingDirectoryAncestor } from "../lib/disk-space";
import {
    canonicalIdentity,
    findIdentitySplits,
    type IdentitySplit,
    orphanedPathReason,
    resolveReadOnly,
} from "./doctor-identity-splits";
import { probeHostProcessesUsing } from "./doctor-opencode2-cache";
import {
    copyDatabaseBundle,
    type DatabaseHolderInspection,
    databaseBundleSizeBytes,
    defaultInspectHolders,
} from "./doctor-repair-db";

export interface MergeIdentityCliOptions {
    from?: string;
    to?: string;
    dryRun: boolean;
    yes: boolean;
    force: boolean;
    verbose: boolean;
    dbPath?: string;
    hostPath?: string;
    backupRoot?: string;
}

export function parseMergeIdentityArgs(args: string[]): MergeIdentityCliOptions {
    const values: Record<string, string> = {};
    const switches = new Set<string>();
    for (const token of commandTokens("doctor merge-identities", args)) {
        if (token.kind !== "option" || token.name === "--help" || token.name === "-h")
            throw new Error(`Unknown doctor merge-identities option: ${token.raw}`);
        const { name: flag, value } = token;
        if (token.takesValue) {
            if (!value) throw new Error(`${flag} requires a value`);
            if (values[flag]) throw new Error(`Repeated option: ${flag}`);
            values[flag] = value;
        } else switches.add(flag);
    }
    if (Boolean(values["--from"]) !== Boolean(values["--to"]))
        throw new Error("Supply both --from and --to");
    const apply = switches.has("--apply") || switches.has("--yes");
    if (apply && (!values["--from"] || switches.has("--dry-run")))
        throw new Error("--apply requires --from/--to and cannot be combined with --dry-run");
    return {
        from: values["--from"],
        to: values["--to"],
        dbPath: values["--db"],
        hostPath: values["--host-db"],
        backupRoot: values["--backup-root"],
        dryRun: !apply,
        yes: apply,
        force: switches.has("--force"),
        verbose: switches.has("--verbose"),
    };
}

function printReport(report: IdentityMergeReport): void {
    console.log(
        `Identity merge ${report.dryRun ? "preview" : "complete"}: ${report.fromIdentity} → ${report.toIdentity}`,
    );
    for (const table of report.auditedTables) {
        console.log(
            `  ${table.tableName}: ${report.dryRun ? table.sourceRows : table.changedRows} row(s)${table.derived ? " (derived; maintained by triggers)" : ""}`,
        );
    }
    for (const change of report.changes) console.log(`  ${change}`);
    console.log(
        `  identical memories collapsed: ${report.duplicateMemoryIds.join(", ") || "none"}`,
    );
    console.log(
        `  potential content conflicts kept for review (same category): ${report.reviewMemoryIds.join(", ") || "none"}`,
    );
    console.log(
        "  Workspace aliases collapse; source-only membership transfers. Target schedules win; next_due_at is recomputed. Queued reasons deduplicate; run history and processed windows remain.",
    );
    console.log(
        "  Git indexes move; sweep leases reset for rebuilding. Existing memory embeddings remain valid (content unchanged); FTS triggers rekey indexes.",
    );
    if (!report.changedRows) console.log("  No-op: no source rows remain to move.");
    if (report.dryRun)
        console.log("  No writes. Review this preview, then repeat with --apply to confirm.");
}

interface PersistedIdentityAllowance {
    directory: string;
    reason: string;
    liveIdentity?: string;
}

function directoryDoesNotExist(directory: string): boolean {
    try {
        statSync(directory);
    } catch (error) {
        return (error as NodeJS.ErrnoException).code === "ENOENT";
    }
    return false;
}

/**
 * Decide whether a target that owns no rows may still receive the source's data.
 *
 * An empty target is normally refused: nothing records data under it, so data moved
 * there would be stranded. One case is accepted. Rewriting a repository's history so
 * that its root commit changes gives every checkout of it a new `git:` identity that
 * owns nothing yet, while its data stays under the old root. The merge is accepted
 * when both identities are `git:` and every existing folder recorded for the source
 * resolves to the target now, by a fresh live probe. Folders that no longer exist are
 * skipped; at least one must exist. A folder whose identity cannot be read (including
 * one where git would have to fetch a missing object) refuses the merge rather than
 * being guessed.
 *
 * Returns the folders that resolve to the target; throws a refusal saying which part
 * of that check failed.
 */
function acceptRewrittenRootTarget(
    observed: IdentitySplit[],
    from: string,
    to: string,
    sourceRows: number,
): string[] {
    const refusal = `Refusing merge: target ${to} owns no rows while ${from} owns ${sourceRows}.`;
    if (!to.startsWith("git:"))
        throw new Error(
            `${refusal} An empty target is accepted only as the new git: identity of a repository whose history was rewritten; ${to} is not a git: identity, so moving data into it would strand that data.`,
        );
    if (!from.startsWith("git:"))
        throw new Error(
            `${refusal} An empty target is accepted only after a git history rewrite, which moves a git: identity; ${from} is not a git: identity.`,
        );
    const folders = observed
        .filter((row) => row.identities.some((item) => item.identity === from))
        .map((row) => row.directory)
        .filter((directory) => !directoryDoesNotExist(directory));
    if (!folders.length)
        throw new Error(
            `${refusal} No folder recorded for ${from} exists on this machine, so nothing shows that ${to} is in use; moving data into it would strand that data.`,
        );
    const live = folders.map((directory) => ({ directory, identity: resolveReadOnly(directory) }));
    const unreadable = live.filter((item) => !item.identity).map((item) => item.directory);
    if (unreadable.length)
        throw new Error(
            `${refusal} The git identity of ${unreadable.join(", ")} could not be read (git failed, or would have had to fetch missing objects), so nothing shows that ${to} is in use there.`,
        );
    const resolved = live.map((item) => `${item.directory} → ${item.identity}`).join(", ");
    if (new Set(live.map((item) => item.identity)).size > 1)
        throw new Error(
            `${refusal} The folders recorded for ${from} resolve to different identities now: ${resolved}. Merge only once they agree.`,
        );
    if (live[0].identity !== to)
        throw new Error(
            `${refusal} No folder recorded for ${from} resolves to ${to} now (${resolved}), so nothing shows that ${to} is in use; moving data into it would strand that data.`,
        );
    return folders;
}

interface MergePairCheck {
    allowances: PersistedIdentityAllowance[];
    /** Folders that resolve to an accepted empty target after a history rewrite. */
    rewrittenRootDirs: string[];
}

/**
 * Refuse a merge that would move data the wrong way. Runs for the preview and again on
 * the writable handle immediately before `--apply` writes, and `--force` does not
 * bypass it.
 */
function assertMergePairSafe(
    db: Database,
    observed: IdentitySplit[],
    storageDir: string,
    from: string,
    to: string,
): MergePairCheck {
    const allowances: PersistedIdentityAllowance[] = [];
    let rewrittenRootDirs: string[] = [];
    // Every checkout and worktree of a repository shares its git: identity, so folding
    // it into one directory's identity would take the whole repository's pool with it.
    if (from.startsWith("git:") && !to.startsWith("git:"))
        throw new Error(
            `Refusing merge: ${from} is a repository-wide identity shared by every checkout and worktree of its repository. It can only be a merge target, never merged into the directory identity ${to}.`,
        );
    const sourceRows = countIdentityRows(db, from);
    if (sourceRows > 0 && countIdentityRows(db, to) === 0)
        rewrittenRootDirs = acceptRewrittenRootTarget(observed, from, to, sourceRows);
    for (const row of observed) {
        const involved = row.identities.filter(
            (item) => item.identity === from || item.identity === to,
        );
        if (!involved.length) continue;
        const persisted = readRememberedGitIdentity(row.directory, storageDir);
        if (!persisted) continue;
        if (persisted === from) {
            let live: string | undefined;
            const orphaned = directoryDoesNotExist(row.directory);
            if (!orphaned) {
                try {
                    live = resolveProjectIdentityStrict(row.directory, undefined, { cache: false });
                } catch {
                    // A failed probe is not evidence that a persisted identity is stale.
                }
            }
            if (orphaned || live === to) {
                allowances.push({
                    directory: row.directory,
                    reason: orphaned ? "orphaned" : `live root now resolves to ${to}`,
                    liveIdentity: live,
                });
                continue;
            }
            throw new Error(
                `Refusing merge: ${from} is the identity the plugin persisted for ${row.directory}; merging away from it would contradict the plugin's own resolution of that path.`,
            );
        }
        if (persisted !== to)
            throw new Error(
                `Refusing merge: the plugin persisted ${persisted} for ${row.directory}, where ${involved.map((item) => item.identity).join(" and ")} was observed. That persisted identity is canonical for the path; merge into ${persisted} instead of ${to}.`,
            );
    }
    return { allowances, rewrittenRootDirs };
}

function assertMergeDirectoriesSafe(
    db: Database,
    from: string,
    to: string,
    sourceDirs: string[],
    targetDirs: string[],
    allowances: PersistedIdentityAllowance[],
): string[] {
    const alreadyMerged =
        auditIdentityMerge(db, from, to).changedRows === 0 &&
        db
            .prepare(
                "SELECT 1 FROM v22_identity_rekey_map WHERE old_project_path = ? AND new_project_path = ?",
            )
            .get(from, to);
    const allowedDirs = new Set(allowances.map((item) => item.directory));
    const missingSourceDirs = sourceDirs.filter(
        (directory) => !targetDirs.includes(directory) && directoryDoesNotExist(directory),
    );
    for (const directory of missingSourceDirs) allowedDirs.add(directory);
    // A changed root can leave old sessions in one checkout and new sessions in others.
    // A missing source folder has no live identity that could contradict the merge.
    const sourceDirsAllowed =
        allowedDirs.size > 0 &&
        sourceDirs.every(
            (directory) => targetDirs.includes(directory) || allowedDirs.has(directory),
        );
    if (
        !alreadyMerged &&
        from.startsWith("git:") &&
        to.startsWith("git:") &&
        (!sourceDirs.length ||
            !targetDirs.length ||
            (!sourceDirsAllowed &&
                (sourceDirs.some((dir) => !targetDirs.includes(dir)) ||
                    targetDirs.some((dir) => !sourceDirs.includes(dir)))))
    )
        throw new Error(
            `Refusing different directories for ${from} (${sourceDirs.join(", ") || "unknown"}) and ${to} (${targetDirs.join(", ") || "unknown"})`,
        );
    return missingSourceDirs;
}

function printSidecarPreview(
    allowances: PersistedIdentityAllowance[],
    missingSourceDirs: string[],
    to: string,
    verbose: boolean,
): void {
    const missing = new Set(missingSourceDirs);
    const orphanPins = allowances.filter((item) => missing.has(item.directory));
    if (missingSourceDirs.length) {
        console.log(
            `  ${missingSourceDirs.length} source-only folders no longer exist: allowed${orphanPins.length ? ` (${orphanPins.length} orphaned sidecar(s) will be rewritten to ${to})` : ""}.${verbose ? "" : " Use --verbose for the full list."}`,
        );
        if (verbose)
            for (const directory of missingSourceDirs)
                if (!orphanPins.some((item) => item.directory === directory))
                    console.log(`    ${directory} (orphaned; no persisted sidecar)`);
    }
    for (const item of allowances)
        if (verbose || !missing.has(item.directory))
            console.log(
                `  Sidecar for ${item.directory}: overwrite with ${to} (${item.reason}; sidecar will be rewritten).`,
            );
}

/** Print one observed directory's suggestion, applying the same rules as an explicit merge. */
function printSuggestion(db: Database, split: IdentitySplit, storageDir: string): void {
    const rows = new Map(
        split.identities.map((row) => [row.identity, countIdentityRows(db, row.identity)]),
    );
    const orphaned = orphanedPathReason(split.directory);
    const persisted = readRememberedGitIdentity(split.directory, storageDir);
    if (orphaned) {
        console.log(`Orphaned project path: ${split.directory} (${orphaned})`);
        console.log("  Not an identity split; no merge proposed.");
        if (persisted) console.log(`  Identity the plugin persisted for this path: ${persisted}`);
        for (const [identity, count] of rows) console.log(`  ${identity}: ${count} row(s)`);
        return;
    }
    console.log(`Project identity split: ${split.directory}`);
    const live = resolveReadOnly(split.directory);
    if (persisted && live && persisted !== live)
        console.log(
            `  Live resolution ${live} disagrees with the identity the plugin persisted for this path, ${persisted}; the persisted identity is canonical.`,
        );
    const target =
        persisted ??
        live ??
        split.identities
            .map((row) => row.identity)
            .filter((id) => id.startsWith("git:"))
            .sort()[0];
    if (!target) {
        console.log("  Unresolved target; no merge proposed.");
        return;
    }
    const sources = split.identities
        .map((row) => row.identity)
        .filter((identity) => identity !== target);
    for (const identity of sources.filter((id) => id.startsWith("git:")))
        console.log(
            `  ${identity}: repository-wide identity shared by every checkout of its repository (${rows.get(identity) ?? 0} row(s)); never proposed as a source for one directory.`,
        );
    const targetRows = rows.get(target) ?? countIdentityRows(db, target);
    if (targetRows === 0 && sources.some((identity) => (rows.get(identity) ?? 0) > 0)) {
        console.log(
            `  Target ${target} owns no rows; no merge proposed into it. Open a session in this directory so it records data under its identity, then rerun.`,
        );
        return;
    }
    for (const identity of sources.filter((id) => !id.startsWith("git:")))
        console.log(`  ${identity} → ${target}`);
}

export function observations(
    db: Database,
    hostPath: string | null,
    storageDir: string,
): IdentitySplit[] {
    const host = hostPath ? openExistingDatabase(hostPath, { readonly: true }) : null;
    let rows: IdentitySplit[] = [];
    try {
        rows = host ? findIdentitySplits(db, host, true) : [];
    } finally {
        host?.close();
    }
    const add = (directory: string, identity: string) => {
        if (!/^(git|dir):/.test(identity)) return;
        directory = projectDirectoryKey(directory);
        let row = rows.find((item) => item.directory === directory);
        if (!row) {
            row = { directory, identities: [] };
            rows.push(row);
        }
        if (!row.identities.some((item) => item.identity === identity))
            row.identities.push({ identity, sessions: 0, memories: 0, notes: 0, dreamer: 0 });
    };
    const sidecars = join(storageDir, "project-identities");
    if (existsSync(sidecars))
        for (const file of readdirSync(sidecars)) {
            if (!file.endsWith(".json")) continue;
            try {
                const record = JSON.parse(readFileSync(join(sidecars, file), "utf8"));
                if (typeof record.directory === "string" && typeof record.identity === "string")
                    add(record.directory, record.identity);
            } catch {
                /* Corrupt sidecars cannot establish an identity's directory. */
            }
        }
    for (const row of db
        .prepare("SELECT project_path, display_path FROM workspace_members")
        .all() as Array<{ project_path: string; display_path: string }>)
        add(row.display_path, row.project_path);
    return rows;
}

export interface MergeIdentityDeps {
    inspectHolders: (storageDir: string) => DatabaseHolderInspection;
    probe: typeof probeHostProcessesUsing;
    freeBytes: (path: string) => number;
}

export function runMergeIdentityCli(args: string[], deps: Partial<MergeIdentityDeps> = {}): number {
    let options: MergeIdentityCliOptions;
    try {
        options = parseMergeIdentityArgs(args);
    } catch (error) {
        if (!(error instanceof Error)) throw error;
        throw new Error(`${error.message}\n${helpHint("doctor merge-identities")}`, {
            cause: error,
        });
    }
    if (options.from && !/^(git|dir):/.test(options.from)) {
        // A source folder names its historical folder key, even if it is now a git repo or gone.
        options.from = directoryFallback(options.from);
    }
    const dbPath = options.dbPath ?? join(getMagicContextStorageDir(), "context.db");
    const storageDir = dirname(dbPath);
    const hostPath =
        options.hostPath ??
        (options.dbPath ? join(storageDir, "host.db") : resolveOpenCodeDbPath().path);
    let db = openExistingContextDatabase(dbPath, {
        readonly: true,
        minimumSupportedVersion: CLI_SCHEMA_FLOOR_VERSION,
    });
    if (!db) throw new Error(`Context database does not exist: ${dbPath}`);
    let directories: string[] = [];
    let observed: IdentitySplit[] = [];
    try {
        observed = observations(db, hostPath, storageDir);
        if (!options.from || !options.to) {
            for (const split of observed.filter((row) => row.identities.length > 1))
                printSuggestion(db, split, storageDir);
            if (!observed.some((row) => row.identities.length > 1))
                console.log("No detected identity splits.");
            return 0;
        }
        if (options.from === options.to)
            throw new Error(`Source and target identities must differ: ${options.from}`);
        const { allowances, rewrittenRootDirs } = assertMergePairSafe(
            db,
            observed,
            storageDir,
            options.from,
            options.to,
        );
        for (const identity of [options.from, options.to]) {
            const known =
                (identity === options.to && rewrittenRootDirs.length > 0) ||
                auditIdentityMerge(db, identity, options.to).changedRows > 0 ||
                db
                    .prepare(
                        "SELECT 1 FROM v22_identity_rekey_map WHERE old_project_path = ? OR new_project_path = ?",
                    )
                    .get(identity, identity);
            if (!known) throw new Error(`Unknown identity: ${identity}`);
        }
        const sourceDirs = observed
            .filter((row) => row.identities.some((item) => item.identity === options.from))
            .map((row) => row.directory);
        const targetDirs = observed
            .filter(
                (row) =>
                    row.identities.some((item) => item.identity === options.to) ||
                    rewrittenRootDirs.includes(row.directory),
            )
            .map((row) => row.directory);
        directories = [...new Set([...sourceDirs, ...targetDirs])];
        const missingSourceDirs = assertMergeDirectoriesSafe(
            db,
            options.from,
            options.to,
            sourceDirs,
            targetDirs,
            allowances,
        );
        if (
            !options.force &&
            !directories.some(
                (directory) =>
                    canonicalIdentity(directory, storageDir) === options.to ||
                    rewrittenRootDirs.includes(directory) ||
                    allowances.some(
                        (item) => item.directory === directory && item.liveIdentity === options.to,
                    ),
            )
        )
            throw new Error(
                `Target ${options.to} does not resolve for any observed directory on this machine; use --force only after reviewing the identity.`,
            );
        const preview = mergeProjectIdentities(db, options.from, options.to, { dryRun: true });
        if (rewrittenRootDirs.length)
            console.log(
                `  Empty target ${options.to} accepted: ${rewrittenRootDirs.join(", ")} ${rewrittenRootDirs.length === 1 ? "holds" : "hold"} ${options.from} and now ${rewrittenRootDirs.length === 1 ? "resolves" : "resolve"} to ${options.to} (the repository's root commit changed, as after a history rewrite).`,
            );
        printSidecarPreview(allowances, missingSourceDirs, options.to, options.verbose);
        printReport(preview);
        if (options.dryRun) return 0;
    } finally {
        db.close();
    }
    const { from, to } = options;
    if (!from || !to) return 0;
    console.log(
        "Checking database holders (bounded process inspection; no changes applied yet)...",
    );
    const holders = (deps.inspectHolders ?? defaultInspectHolders)(storageDir);
    const probe = (deps.probe ?? probeHostProcessesUsing)({
        files: [dbPath, `${dbPath}-wal`, `${dbPath}-shm`],
        directories: [],
    });
    if (!holders.safe || probe.status !== "free")
        throw new Error(
            `Refusing merge: close OpenCode, Pi, OpenCode 2 and ck-mc. ${holders.blockers.join(", ")} ${holders.uncertainty ?? ""} ${probe.status === "in_use" ? `context.db holders: ${probe.pids.join(", ")}` : probe.status === "unknown" ? probe.reason : ""}`,
        );
    const backupRoot = resolve(options.backupRoot ?? storageDir);
    const backupVolume = existingDirectoryAncestor(backupRoot);
    const sidecarRoot = join(storageDir, "project-identities");
    const sidecarEntries = existsSync(sidecarRoot)
        ? readdirSync(sidecarRoot).filter((entry) => entry.endsWith(".json"))
        : [];
    const sidecarBytes = sidecarEntries.reduce(
        (size, entry) => size + statSync(join(sidecarRoot, entry)).size,
        0,
    );
    const diskSpace = checkDiskSpace(
        backupVolume,
        databaseBundleSizeBytes(dbPath) + sidecarBytes,
        deps.freeBytes ?? availableDiskBytes,
    );
    if (!diskSpace.sufficient)
        throw new Error(
            `merge_identity_disk_space: refusing identity merge: backup needs ${diskSpace.requiredBytes} bytes; have ${diskSpace.availableBytes} bytes on ${backupVolume}. Use --backup-root <dir> to choose a volume with enough free space.`,
        );
    ensureStorageDirectorySync(backupRoot, true);
    const backup = mkdtempSync(join(backupRoot, "identity-merge-backup-"));
    const quote = (value: string) => `'${value.replaceAll("'", "'\\''")}'`;
    console.log(`Backup directory: ${backup}`);
    console.log(
        `Restore with hosts closed: rm -f ${quote(`${dbPath}-wal`)} ${quote(`${dbPath}-shm`)}; cp ${quote(join(backup, "context.db"))} ${quote(dbPath)}; if test -f ${quote(join(backup, "context.db-wal"))}; then cp ${quote(join(backup, "context.db-wal"))} ${quote(`${dbPath}-wal`)}; fi`,
    );
    const sidecarBackup = join(backup, "project-identities");
    ensureStorageDirectorySync(sidecarBackup, true);
    let backupBytes = 0;
    for (const entry of sidecarEntries) {
        const content = readFileSync(join(sidecarRoot, entry));
        writeStorageFileAtomicSync(join(sidecarBackup, entry), content, true);
        backupBytes += content.byteLength;
    }
    console.log(
        `Restore identity sidecars too: rm -rf ${quote(sidecarRoot)}; cp -R ${quote(sidecarBackup)} ${quote(sidecarRoot)}`,
    );
    const copiedDatabaseFiles = copyDatabaseBundle(dbPath, join(backup, "context.db"), true);
    backupBytes += copiedDatabaseFiles.reduce((size, path) => size + statSync(path).size, 0);
    // The read-only open already checked the schema version. Use the raw writable opener
    // because the context opener may create store metadata before the merge transaction.
    db = openExistingDatabase(dbPath, { readonly: false });
    if (!db) throw new Error(`Context database disappeared: ${dbPath}`);
    try {
        // Rows may have moved since the read-only preview; check the pair again on the
        // handle that is about to write.
        configureContextDatabasePragmas(db);
        observed = observations(db, hostPath, storageDir);
        const { allowances, rewrittenRootDirs } = assertMergePairSafe(
            db,
            observed,
            storageDir,
            from,
            to,
        );
        const sourceDirs = observed
            .filter((row) => row.identities.some((item) => item.identity === from))
            .map((row) => row.directory);
        const targetDirs = observed
            .filter(
                (row) =>
                    row.identities.some((item) => item.identity === to) ||
                    rewrittenRootDirs.includes(row.directory),
            )
            .map((row) => row.directory);
        assertMergeDirectoriesSafe(db, from, to, sourceDirs, targetDirs, allowances);
        directories = [...new Set([...sourceDirs, ...targetDirs])];
        printReport(mergeProjectIdentities(db, from, to));
    } finally {
        db.close();
    }
    if (to.startsWith("git:"))
        for (const directory of directories) {
            const root = join(storageDir, "project-identities");
            ensureStorageDirectorySync(root);
            const path = join(
                root,
                `${createHash("sha256").update(projectDirectoryKey(directory)).digest("hex")}.json`,
            );
            writeStorageFileAtomicSync(
                path,
                JSON.stringify({ directory: projectDirectoryKey(directory), identity: options.to }),
            );
        }
    console.log(`Backup: ${backup} (${backupBytes} bytes)`);
    console.log("This backup can be deleted once the merge has been confirmed.");
    return 0;
}
