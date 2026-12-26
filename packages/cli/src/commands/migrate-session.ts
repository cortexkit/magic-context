/**
 * `doctor migrate-session` — re-home ONE OpenCode session to a different
 * working directory / project, across BOTH databases.
 *
 * OpenCode (`opencode.db`):
 *   - UPDATE session SET project_id, directory, path, workspace_id=NULL.
 *     OpenCode 2 reads the chat's folder from `session_v2`. A store it converted
 *     has the chat in both tables, and both rows are updated.
 *   - The target project row must ALREADY exist (we never fabricate OpenCode
 *     rows): non-git target → the shared `global` project; a target anywhere in
 *     a git repo, also a subfolder or a linked worktree → the repo's project row
 *     (open OpenCode in the repo once so it registers).
 *
 * Magic Context (`context.db`):
 *   - Session-scoped state (tags, compartments, session_meta) is keyed by
 *     session_id and follows automatically. We proactively re-stamp the
 *     project-stamped session rows (session_projects, compartment chunk
 *     embeddings) to the new identity and clear the cached m[0]/m[1] so the
 *     next load re-materializes under the new project.
 *   - Memories are project-scoped; the caller chooses whether/how they follow
 *     (move/copy × all/originated, or leave) — see MemoryAction.
 *
 * V1 is OpenCode-only. Pi sessions are JSONL (a different re-home mechanism).
 */

import { execFileSync } from "node:child_process";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import path, { join } from "node:path";
import { loadPluginConfig } from "@magic-context/core/config";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
    copyMemoriesToProject,
    moveMemoriesToProject,
    selectRelocatableMemoryIds,
} from "@magic-context/core/features/magic-context/memory/relocate-memory";
import { bumpProjectMemoryEpoch } from "@magic-context/core/features/magic-context/storage-project-state";
import {
    getDefaultSubcConnectionFile,
    SubcModuleTransport,
} from "@magic-context/core/hooks/magic-context/module-transport";
import { getMagicContextStorageDir } from "@magic-context/core/shared/data-path";
import {
    assertOpenCodeStoreGeneration,
    isOpenCodeV2Store,
} from "@magic-context/core/shared/opencode-db-path";
import type { Database as DatabaseType } from "@magic-context/core/shared/sqlite";

import { hasHelpFlag, renderHelp } from "../lib/cli-help";
import { commandTokens, findOption } from "../lib/cli-options";
import {
    backupDatabaseSnapshot,
    getPersistedSchemaVersion,
    openExistingContextDatabase,
    openExistingContextDatabaseForMutation,
    openExistingDatabase,
} from "../lib/database-access";
import { getOpenCodeDatabasePath } from "../lib/migration-paths";
import { openCode2HoldsChat } from "../lib/opencode-chat";
import { promptIO } from "../lib/prompts";
import { assertNoUnmigratedAuthority } from "../lib/single-store-safety";

type DatabaseLike = Pick<DatabaseType, "prepare" | "close" | "exec">;

export type MemoryAction =
    | "move-all"
    | "move-originated"
    | "copy-all"
    | "copy-originated"
    | "leave";

const VALID_MEMORY_ACTIONS: ReadonlySet<string> = new Set<MemoryAction>([
    "move-all",
    "move-originated",
    "copy-all",
    "copy-originated",
    "leave",
]);

/** The git repository that a folder belongs to. */
export interface GitCheckout {
    /** The top folder of the checkout that holds the folder: a linked worktree has its own. */
    topLevel: string;
    /** The repository's main folder, the same for all its worktrees. */
    mainFolder: string;
    /** The project id that OpenCode keeps in the repository's git folder. */
    openCodeProjectId?: string;
}

export interface MigrateSessionDeps {
    opencodeDb: DatabaseLike;
    contextDb: DatabaseLike;
    /** Resolve a directory to the Magic Context project identity (git:<sha> | dir:<hash>). */
    resolveIdentity: (directory: string) => string;
    /** The repository around a folder, or null when it is in none. */
    findGitCheckout: (directory: string) => GitCheckout | null;
    /** Canonicalize a path (realpath). */
    realpath: (p: string) => string;
    now?: number;
}

export interface MigrateSessionPlan {
    sessionId: string;
    /** The label under which Magic Context keeps the chat's rows now. */
    harness: "opencode" | "opencode2";
    currentDirectory: string | null;
    targetDirectory: string;
    /** OpenCode project id the session will attach to. */
    ocProjectId: string;
    ocWorktree: string;
    /** True when a dedicated OpenCode project row was found for the target or its
     *  repository; false when we fell back to the shared `global` project. */
    ocProjectResolvedFromRow: boolean;
    /** session.path = relative(top folder of the checkout, directory), with `/`. */
    sessionPath: string;
    /** Magic Context identity the session is currently keyed under. */
    fromMcIdentity: string;
    /** Magic Context identity the session will be keyed under after the move. */
    toMcIdentity: string;
    /** The target is a git repository or a folder in one. */
    targetIsGit: boolean;
    /** Injectable (active + permanent) memory count under fromMcIdentity. */
    injectableMemoryCount: number;
    /** Of those, how many originated from this session (source_session_id). */
    originatedMemoryCount: number;
}

export interface MigrateSessionResult {
    plan: MigrateSessionPlan;
    memoryAction: MemoryAction;
    dryRun: boolean;
    /** Memory rows relocated/copied under the new identity. */
    memoriesRelocated: number;
    /** Memory rows merged into a pre-existing equivalent at the target. */
    memoriesMerged: number;
    /** Memory rows skipped because the target already held them (copy only). */
    memoriesSkipped: number;
    chunkEmbeddingsRestamped: number;
    epochsBumped: string[];
}

export interface MigrateSessionSafetyModule {
    sessionStatus(args: { sessionId: string; projectRoot: string }): Promise<unknown>;
}

export interface MigrateSessionSafetyResult {
    warnings: string[];
}

type SessionTable = "session" | "session_v2";

function columnNames(db: DatabaseLike, table: SessionTable | "project"): Set<string> {
    const rows = db.prepare(`PRAGMA table_info(${table})`).all() as Array<{ name?: string }>;
    return new Set(rows.map((r) => r.name).filter((n): n is string => typeof n === "string"));
}

/** The tables that hold a row of the chat, OpenCode 2's first. */
function tablesOfSession(db: DatabaseLike, sessionId: string): SessionTable[] {
    return (["session_v2", "session"] as const).filter(
        (table) =>
            columnNames(db, table).size > 0 &&
            Boolean(db.prepare(`SELECT 1 FROM ${table} WHERE id = ?`).get(sessionId)),
    );
}

/** A folder as OpenCode 2 stores it: with `/` also on Windows, where OpenCode 1 stored `\`. */
function openCode2Folder(folder: string): string {
    return process.platform === "win32" ? folder.replaceAll("\\", "/") : folder;
}

function isModuleCacheStatePresent(status: unknown): boolean {
    if (!status || typeof status !== "object") return false;
    // session.status is a read-only query. Its nullable row_version comes directly
    // from mc_cache_state, so a number proves the module still owns this session's
    // transform cache without asking the CLI to delete or rewrite module state.
    const rowVersion = (status as { row_version?: unknown }).row_version;
    return typeof rowVersion === "number";
}

/** Check for uncopied module-owned rows before writing either database. */
export async function assertMigrateSessionIsSafeToRehome(args: {
    plan: MigrateSessionPlan;
    contextDb: DatabaseType;
    module: MigrateSessionSafetyModule;
}): Promise<MigrateSessionSafetyResult> {
    assertNoUnmigratedAuthority(args.contextDb);

    let sessionStatus: unknown;
    try {
        sessionStatus = await args.module.sessionStatus({
            sessionId: args.plan.sessionId,
            // A missing OpenCode directory cannot identify the old worktree, but
            // session.status is read-only and scoped by session id, so the target
            // root still lets us inspect the module's durable cache row.
            projectRoot: args.plan.currentDirectory ?? args.plan.targetDirectory,
        });
    } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        return {
            warnings: [
                `Module session-cache state was not checked because the module is unreachable: ${message}. No uncopied module-owned rows remain in the context store.`,
            ],
        };
    }

    if (isModuleCacheStatePresent(sessionStatus)) {
        throw new Error(
            `Migration refused: the module still holds transform cache state for session ${args.plan.sessionId}. ` +
                "Use TypeScript transform mode for the session's project, or run `ck session delete` after preserving any needed state, then re-run this migration.",
        );
    }

    return { warnings: [] };
}

interface ProjectRow {
    id: string;
    worktree: string;
}

/**
 * Find OpenCode's project for a folder. OpenCode has one project for a repository
 * and stores the folder where it was first opened, which can be a linked worktree.
 * It also keeps the project's id in the repository's git folder.
 *
 * An empty repository can be stored as the folder of `global`; that is not a
 * project of its own.
 */
function findProjectRow(
    opencodeDb: DatabaseLike,
    targetDirectory: string,
    checkout: GitCheckout | null,
): ProjectRow | undefined {
    // A repository gets a new project id when its remote changes, and the old project
    // stays with the same folder. OpenCode 2 records which one was used last.
    const newestFirst = columnNames(opencodeDb, "project").has("time_active")
        ? "ORDER BY time_active DESC"
        : "";
    const folderQuery = opencodeDb.prepare(
        `SELECT id, worktree FROM project WHERE worktree IN (?, ?) AND id <> 'global' ${newestFirst}`,
    );
    const byFolder = {
        get: (folder: string) => folderQuery.get(folder, openCode2Folder(folder)),
    };
    const byId = opencodeDb.prepare(
        "SELECT id, worktree FROM project WHERE id = ? AND id <> 'global'",
    );
    // `.get()` returns undefined (node:sqlite) or null (bun:sqlite) for no row.
    let row = byFolder.get(targetDirectory) as ProjectRow | null | undefined;
    if (!row && checkout) {
        if (checkout.openCodeProjectId) {
            row = byId.get(checkout.openCodeProjectId) as ProjectRow | null | undefined;
        }
        row ??= byFolder.get(checkout.mainFolder) as ProjectRow | null | undefined;
        row ??= byFolder.get(checkout.topLevel) as ProjectRow | null | undefined;
    }
    return row ?? undefined;
}

/**
 * Resolve everything the move needs and validate it WITHOUT writing. Throws a
 * clear, actionable error on any precondition failure.
 */
export function planMigrateSession(
    sessionId: string,
    rawTargetDirectory: string,
    deps: MigrateSessionDeps,
): MigrateSessionPlan {
    const tables = tablesOfSession(deps.opencodeDb, sessionId);
    const harness = openCode2HoldsChat(deps.opencodeDb, sessionId) ? "opencode2" : "opencode";
    const table = harness === "opencode2" ? "session_v2" : (tables.at(-1) ?? "session");
    if (tables.length === 0) {
        throw new Error(`Session ${sessionId} not found in opencode.db.`);
    }
    const sessionRow = deps.opencodeDb
        .prepare(`SELECT directory FROM ${table} WHERE id = ?`)
        .get(sessionId) as { directory: string | null };

    const targetDirectory = deps.realpath(rawTargetDirectory);
    const checkout = deps.findGitCheckout(targetDirectory);

    // Resolve the OpenCode project the session will attach to from OpenCode's
    // ACTUAL registration — we never fabricate project rows. A dedicated row
    // exists only for a repo OpenCode could derive a non-global id for (remote,
    // cached repo id, or ≥1 commit); a plain dir AND an empty `git init` repo
    // (no commits/remote) both resolve to the shared `global` project. So we
    // look the row up and fall back to `global`, rather than branching on
    // whether the target is in a repo.
    const projectRow = findProjectRow(deps.opencodeDb, targetDirectory, checkout);
    let ocProjectId: string;
    let ocWorktree: string;
    const ocProjectResolvedFromRow = projectRow !== undefined;
    if (projectRow) {
        ocProjectId = projectRow.id;
        ocWorktree = projectRow.worktree;
    } else {
        const globalRow = deps.opencodeDb
            .prepare("SELECT id, worktree FROM project WHERE id = 'global'")
            .get() as { id: string; worktree: string } | undefined;
        if (!globalRow) {
            throw new Error(
                "The OpenCode 'global' project row is missing.\n" +
                    "Open the target folder in OpenCode once to create a project for it, then re-run.",
            );
        }
        ocProjectId = "global";
        ocWorktree = globalRow.worktree || "/";
    }

    // OpenCode lists a folder's chats by this path. It is relative to the checkout
    // that holds the folder, not to the project's main folder: a linked worktree has
    // the same paths as the main one.
    const pathBase = projectRow && checkout ? checkout.topLevel : ocWorktree;
    const sessionPath = path.relative(pathBase, targetDirectory).replaceAll("\\", "/");

    // The Magic Context identity this session is CURRENTLY keyed under is the
    // authoritative session_projects row if present (what MC actually used),
    // falling back to recomputing from the current directory.
    // A chat that went on in the other version of OpenCode can have a row for each.
    const ownershipRow = deps.contextDb
        .prepare(
            `SELECT project_path FROM session_projects
              WHERE session_id = ? AND harness IN ('opencode', 'opencode2')
              ORDER BY harness = ? DESC`,
        )
        .get(sessionId, harness) as { project_path: string } | undefined;
    const fromMcIdentity =
        ownershipRow?.project_path ??
        (sessionRow.directory ? deps.resolveIdentity(sessionRow.directory) : "");
    const toMcIdentity = deps.resolveIdentity(targetDirectory);

    const injectableMemoryCount = (
        deps.contextDb
            .prepare(
                "SELECT COUNT(*) AS c FROM memories WHERE project_path = ? AND status IN ('active','permanent')",
            )
            .get(fromMcIdentity) as { c: number }
    ).c;
    const originatedMemoryCount = (
        deps.contextDb
            .prepare(
                "SELECT COUNT(*) AS c FROM memories WHERE project_path = ? AND status IN ('active','permanent') AND source_session_id = ?",
            )
            .get(fromMcIdentity, sessionId) as { c: number }
    ).c;

    return {
        sessionId,
        harness,
        currentDirectory: sessionRow.directory,
        targetDirectory,
        ocProjectId,
        ocWorktree,
        ocProjectResolvedFromRow,
        sessionPath,
        fromMcIdentity,
        toMcIdentity,
        targetIsGit: checkout !== null,
        injectableMemoryCount,
        originatedMemoryCount,
    };
}

/**
 * Apply the move. Each database is mutated inside its own transaction. Caller
 * is responsible for backups and for ensuring OpenCode is stopped.
 */
export function applyMigrateSession(
    plan: MigrateSessionPlan,
    memoryAction: MemoryAction,
    deps: MigrateSessionDeps,
): MigrateSessionResult {
    const now = deps.now ?? Date.now();

    // 1. OpenCode side — update every table that has the chat, and only the columns that
    // exist (schema-resilient).
    // The two databases are separate files, so a single ACID transaction across
    // them is impossible. To avoid a split-brain (OpenCode moved, context.db not),
    // capture the session's PRIOR column values now; if the (larger, second)
    // context.db transaction fails, we compensate by restoring OpenCode to these
    // values so the user is never left half-migrated.
    type SessionValues = Record<string, string | null>;
    const rows = tablesOfSession(deps.opencodeDb, plan.sessionId).map((table) => {
        const cols = columnNames(deps.opencodeDb, table);
        const target: SessionValues = {
            directory:
                table === "session_v2"
                    ? openCode2Folder(plan.targetDirectory)
                    : plan.targetDirectory,
        };
        if (cols.has("project_id")) target.project_id = plan.ocProjectId;
        if (cols.has("path")) target.path = plan.sessionPath;
        if (cols.has("workspace_id")) target.workspace_id = null;
        const read = () =>
            deps.opencodeDb
                .prepare(`SELECT ${Object.keys(target).join(", ")} FROM ${table} WHERE id = ?`)
                .get(plan.sessionId) as SessionValues | null | undefined;
        const write = (values: SessionValues) =>
            deps.opencodeDb
                .prepare(
                    `UPDATE ${table} SET ${Object.keys(values)
                        .map((column) => `${column} = ?`)
                        .join(", ")} WHERE id = ?`,
                )
                .run(...Object.values(values), plan.sessionId);
        return { table, target, prior: { ...read() } as SessionValues, read, write };
    });
    // If the session row vanished between planning and applying (it shouldn't —
    // the precondition is "OpenCode stopped"), refuse rather than mutate context
    // for a session OpenCode no longer has and leave nothing to compensate with.
    if (rows.length === 0) {
        throw new Error(
            `Session ${plan.sessionId} not found in opencode.db — aborting (is OpenCode still running, or was the session deleted?).`,
        );
    }

    const writeOpenCode = (values: "target" | "prior"): void => {
        deps.opencodeDb.exec("BEGIN IMMEDIATE");
        try {
            for (const { table, write, read, ...row } of rows) {
                write(row[values]);
                if (values === "prior") continue;
                // Read back before the commit, so that a row that does not keep the new
                // values leaves nothing changed.
                const after = read();
                const wrong = Object.keys(row.target).find(
                    (column) => after?.[column] !== row.target[column],
                );
                if (wrong !== undefined)
                    throw new Error(
                        `OpenCode's ${table} row for ${plan.sessionId} did not take the new ${wrong}, so nothing was moved. Close OpenCode completely, then re-run.`,
                    );
            }
            deps.opencodeDb.exec("COMMIT");
        } catch (error) {
            try {
                deps.opencodeDb.exec("ROLLBACK");
            } catch {
                // ignore — nothing committed yet, the throw below is what matters
            }
            throw error;
        }
    };
    const compensateOpenCode = (): void => {
        try {
            writeOpenCode("prior");
        } catch {
            // Best-effort: the original error is what we rethrow. If even the
            // compensation fails the user still has their pre-run backup.
        }
    };

    writeOpenCode("target");

    // 2. Magic Context side — re-stamp + memory action in one transaction.
    let memoriesRelocated = 0;
    let memoriesMerged = 0;
    let memoriesSkipped = 0;
    let chunkEmbeddingsRestamped = 0;
    const epochsBumped: string[] = [];

    // BEGIN is INSIDE the try: if it throws (e.g. DB locked), OpenCode is already
    // committed, so we must still compensate. `txBegan` gates the rollback so we
    // never ROLLBACK a transaction that never started.
    let txBegan = false;
    try {
        deps.contextDb.exec("BEGIN IMMEDIATE");
        txBegan = true;
        // session_projects ownership → new identity (upsert).
        deps.contextDb
            .prepare(
                `INSERT INTO session_projects (session_id, harness, project_path, updated_at)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT(session_id, harness)
                 DO UPDATE SET project_path = excluded.project_path, updated_at = excluded.updated_at`,
            )
            .run(plan.sessionId, plan.harness, plan.toMcIdentity, now);
        // A row from the time in the other version of OpenCode must not keep the chat in
        // the old project. Its time stays, because it tells which row is the newer one.
        deps.contextDb
            .prepare(
                "UPDATE session_projects SET project_path = ? WHERE session_id = ? AND harness IN ('opencode', 'opencode2')",
            )
            .run(plan.toMcIdentity, plan.sessionId);
        const ownership = deps.contextDb
            .prepare(
                "SELECT project_path FROM session_projects WHERE session_id = ? AND harness = ?",
            )
            .get(plan.sessionId, plan.harness) as { project_path: string } | null | undefined;
        if (ownership?.project_path !== plan.toMcIdentity) {
            throw new Error(
                `Magic Context's project row for ${plan.sessionId} did not change, so nothing was moved.`,
            );
        }

        // compartment chunk embeddings are project-stamped but session-scoped.
        const chunkResult = deps.contextDb
            .prepare(
                "UPDATE compartment_chunk_embeddings SET project_path = ? WHERE session_id = ?",
            )
            .run(plan.toMcIdentity, plan.sessionId) as { changes?: number };
        chunkEmbeddingsRestamped = chunkResult.changes ?? 0;

        // Force m[0]/m[1] re-materialization under the new project on next load.
        deps.contextDb
            .prepare(
                "UPDATE session_meta SET cached_m0_bytes = NULL, cached_m1_bytes = NULL WHERE session_id = ?",
            )
            .run(plan.sessionId);

        // Memory action.
        if (
            memoryAction !== "leave" &&
            plan.fromMcIdentity &&
            plan.fromMcIdentity !== plan.toMcIdentity
        ) {
            const originatedOnly =
                memoryAction === "move-originated" || memoryAction === "copy-originated";
            const ids = selectRelocatableMemoryIds(
                deps.contextDb as DatabaseType,
                plan.fromMcIdentity,
                originatedOnly ? { sourceSessionId: plan.sessionId } : {},
            );
            const isMove = memoryAction === "move-all" || memoryAction === "move-originated";
            const result = isMove
                ? moveMemoriesToProject(
                      deps.contextDb as DatabaseType,
                      ids,
                      plan.fromMcIdentity,
                      plan.toMcIdentity,
                      now,
                  )
                : copyMemoriesToProject(
                      deps.contextDb as DatabaseType,
                      ids,
                      plan.toMcIdentity,
                      now,
                  );
            memoriesRelocated = result.relocated;
            memoriesMerged = result.merged;
            memoriesSkipped = result.skipped;

            // Epoch bumps: the target always gains memories; the source loses
            // them only on a move.
            if (result.relocated > 0 || result.merged > 0) {
                bumpProjectMemoryEpoch(deps.contextDb as DatabaseType, plan.toMcIdentity, now);
                epochsBumped.push(plan.toMcIdentity);
                if (isMove) {
                    bumpProjectMemoryEpoch(
                        deps.contextDb as DatabaseType,
                        plan.fromMcIdentity,
                        now,
                    );
                    epochsBumped.push(plan.fromMcIdentity);
                }
            }
        }

        deps.contextDb.exec("COMMIT");
    } catch (error) {
        // Roll back context.db only if a transaction actually began, and never let
        // a failing ROLLBACK mask the original error OR skip compensation.
        if (txBegan) {
            try {
                deps.contextDb.exec("ROLLBACK");
            } catch {
                // ignore — compensation below is what keeps the two DBs consistent
            }
        }
        // OpenCode was already committed; undo it so the two databases stay
        // consistent (no split-brain). Runs for ANY post-OpenCode-commit failure,
        // including a BEGIN that never started a transaction.
        compensateOpenCode();
        throw error;
    }

    return {
        plan,
        memoryAction,
        dryRun: false,
        memoriesRelocated,
        memoriesMerged,
        memoriesSkipped,
        chunkEmbeddingsRestamped,
        epochsBumped,
    };
}

// ── CLI wrapper ─────────────────────────────────────────────────────────────

function defaultOpenCodeDbPath(): string {
    return getOpenCodeDatabasePath();
}
function defaultContextDbPath(): string {
    return join(getMagicContextStorageDir(), "context.db");
}

function readOpenCodeProjectId(gitFolder: string): string | undefined {
    try {
        return readFileSync(join(gitFolder, "opencode"), "utf8").trim() || undefined;
    } catch {
        // OpenCode has not opened this repository, or an older version did.
        return undefined;
    }
}

export function findGitCheckout(directory: string): GitCheckout | null {
    try {
        const [topLevel = "", commonDir = ""] = execFileSync(
            "git",
            ["rev-parse", "--show-toplevel", "--git-common-dir"],
            {
                cwd: directory,
                encoding: "utf8",
                timeout: 5_000,
                stdio: ["ignore", "pipe", "ignore"],
                windowsHide: true,
            },
        ).split(/\r?\n/u);
        const top = path.resolve(directory, topLevel);
        const gitFolder = path.resolve(directory, commonDir);
        return {
            topLevel: top,
            // The git folder of a submodule or a bare repository is not in its checkout.
            mainFolder: path.basename(gitFolder) === ".git" ? path.dirname(gitFolder) : top,
            openCodeProjectId: readOpenCodeProjectId(gitFolder),
        };
    } catch {
        // Not a repository, or git is missing or refuses to read it. The nearest
        // `.git` still tells the person's repository from a plain folder.
        for (let current = directory; ; current = path.dirname(current)) {
            if (existsSync(join(current, ".git"))) {
                return { topLevel: current, mainFolder: current };
            }
            if (path.dirname(current) === current) return null;
        }
    }
}

function realDeps(opencodeDb: DatabaseLike, contextDb: DatabaseLike): MigrateSessionDeps {
    return {
        opencodeDb,
        contextDb,
        resolveIdentity: resolveProjectIdentity,
        findGitCheckout,
        realpath: (p) => realpathSync(p),
    };
}

function printMigrateSessionHelp(): void {
    console.log(renderHelp("doctor migrate-session"));
}

async function promptMemoryAction(plan: MigrateSessionPlan): Promise<MemoryAction> {
    const all = plan.injectableMemoryCount;
    const originated = plan.originatedMemoryCount;
    promptIO.note(
        `${all} memory${all === 1 ? "" : "ies"} live under the current project ` +
            `(${plan.fromMcIdentity}); ${originated} of them originated from this session.`,
        "Memories",
    );
    const choice = await promptIO.selectOne("How should memories be handled?", [
        {
            label: `Move only memories originated from this session (${originated})`,
            value: "move-originated",
            recommended: true,
        },
        { label: `Move all memories of this project (${all})`, value: "move-all" },
        {
            label: `Copy only memories originated from this session (${originated})`,
            value: "copy-originated",
        },
        { label: `Copy all memories of this project (${all})`, value: "copy-all" },
        { label: "Leave memories as is", value: "leave" },
    ]);
    return choice as MemoryAction;
}

export async function runMigrateSessionCli(args: string[]): Promise<number> {
    if (hasHelpFlag(args)) {
        printMigrateSessionHelp();
        return 0;
    }
    const options = commandTokens("doctor migrate-session", args);
    for (const token of options) {
        if (token.kind === "option" && token.takesValue && !token.value) {
            console.error(`Missing value for ${token.name}`);
            printMigrateSessionHelp();
            return 1;
        }
    }
    const sessionId = findOption(options, "--session")?.value;
    const toDir = findOption(options, "--to")?.value;
    const dryRun = Boolean(findOption(options, "--dry-run"));
    const skipConfirm = Boolean(findOption(options, "--yes"));
    const memoriesFlag = findOption(options, "--memories")?.value;

    if (!sessionId) {
        console.error("Missing required flag: --session <id>");
        printMigrateSessionHelp();
        return 1;
    }
    if (!toDir) {
        console.error("Missing required flag: --to <dir>");
        printMigrateSessionHelp();
        return 1;
    }
    if (memoriesFlag !== undefined && !VALID_MEMORY_ACTIONS.has(memoriesFlag)) {
        console.error(`Invalid --memories value: ${memoriesFlag}`);
        printMigrateSessionHelp();
        return 1;
    }
    const expandedTo = toDir.startsWith("~")
        ? join(homedir(), toDir.slice(1).replace(/^[/\\]/, ""))
        : toDir;
    if (!existsSync(expandedTo)) {
        console.error(`Target directory does not exist: ${expandedTo}`);
        return 1;
    }

    const opencodeDbPath = defaultOpenCodeDbPath();
    const contextDbPath = defaultContextDbPath();
    let opencodeDb: DatabaseLike | null = null;
    let contextDb: DatabaseLike | null = null;
    let contextSchemaVersionBefore: number | null = null;
    try {
        opencodeDb = openExistingDatabase(opencodeDbPath, { readonly: dryRun });
        if (opencodeDb === null) {
            throw new Error(
                `OpenCode database not found at ${opencodeDbPath}; nothing to migrate.`,
            );
        }
        if (!isOpenCodeV2Store(opencodeDb)) {
            assertOpenCodeStoreGeneration(opencodeDb, "v1", opencodeDbPath);
        }
        contextDb = dryRun
            ? openExistingContextDatabase(contextDbPath, { readonly: true })
            : openExistingContextDatabaseForMutation(contextDbPath);
        if (contextDb === null) {
            throw new Error(
                `Magic Context database not found at ${contextDbPath}; nothing to migrate.`,
            );
        }

        contextSchemaVersionBefore = getPersistedSchemaVersion(contextDb as DatabaseType);

        // The collision-merge path relies on foreign-key cascades when source
        // memories are deleted. These pragmas must be enabled before planning or writing.
        try {
            opencodeDb.exec("PRAGMA busy_timeout=5000");
            contextDb.exec("PRAGMA foreign_keys=ON");
            contextDb.exec("PRAGMA busy_timeout=5000");
        } catch {
            // Best-effort; the move's own transactions remain the final safety net.
        }
        const deps = realDeps(opencodeDb, contextDb);
        const plan = planMigrateSession(sessionId, expandedTo, deps);
        const loaded = loadPluginConfig(plan.currentDirectory ?? plan.targetDirectory);
        const transport = new SubcModuleTransport(
            loaded.subc?.connection_file ?? getDefaultSubcConnectionFile(),
        );
        const safety = await assertMigrateSessionIsSafeToRehome({
            plan,
            contextDb: contextDb as DatabaseType,
            module: {
                sessionStatus: ({ sessionId: statusSessionId, projectRoot }) =>
                    transport.call({
                        sessionId: statusSessionId,
                        projectRoot,
                        method: "session.status",
                        body: {
                            method: "session.status",
                            v: 1,
                            session_id: statusSessionId,
                        },
                    }),
            },
        });
        for (const warning of safety.warnings) {
            promptIO.log.warn(warning);
        }

        promptIO.note(
            [
                `session:        ${plan.sessionId}`,
                `from:           ${plan.currentDirectory ?? "(unknown)"}`,
                `to:             ${plan.targetDirectory}`,
                `OpenCode project: ${plan.ocProjectId}${plan.targetIsGit ? " (git)" : " (global / non-git)"}`,
                `MC identity:    ${plan.fromMcIdentity}  →  ${plan.toMcIdentity}`,
            ].join("\n"),
            "Session move plan",
        );

        // OpenCode lists chats by project, so a chat of a repository that lands in
        // the shared `global` project is not listed when the person opens the
        // repository. Warn and let them abort to register the repository first.
        // In OpenCode 2 a folder outside any repository has a project of its own, too.
        if ((plan.targetIsGit || plan.harness === "opencode2") && !plan.ocProjectResolvedFromRow) {
            promptIO.log.warn(
                plan.targetIsGit
                    ? `${plan.targetDirectory} is in a git repository that has no project in OpenCode yet, ` +
                          `so the session would go to the shared 'global' project and OpenCode would not list it for the repository. ` +
                          `For a dedicated project: make sure the repository has a commit or a remote, open OpenCode there once, then re-run.`
                    : `${plan.targetDirectory} has no project in OpenCode yet, ` +
                          `so the session would go to the shared 'global' project and OpenCode would not list it for the folder. ` +
                          `For a project of its own: open OpenCode there once, then re-run.`,
            );
            if (!dryRun) {
                if (skipConfirm) {
                    promptIO.log.warn("Proceeding — the session will attach to 'global'.");
                } else {
                    const proceed = await promptIO.confirm(
                        "Proceed attaching the session to the shared 'global' project?",
                        false,
                    );
                    if (!proceed) {
                        promptIO.log.warn(
                            "Aborted. Open OpenCode in the target folder once, then re-run.",
                        );
                        return 1;
                    }
                }
            }
        }

        const memoryAction: MemoryAction =
            (memoriesFlag as MemoryAction | null) ?? (await promptMemoryAction(plan));

        if (dryRun) {
            const willMove = memoryAction === "move-all" || memoryAction === "move-originated";
            const willCopy = memoryAction === "copy-all" || memoryAction === "copy-originated";
            const count = memoryAction.endsWith("originated")
                ? plan.originatedMemoryCount
                : plan.injectableMemoryCount;
            promptIO.log.info(
                `[dry-run] Would update opencode.db session row → project ${plan.ocProjectId}, dir ${plan.targetDirectory}.`,
            );
            promptIO.log.info(
                `[dry-run] Would re-stamp session_projects + chunk embeddings to ${plan.toMcIdentity} and clear cached m[0]/m[1].`,
            );
            promptIO.log.info(
                `[dry-run] Memories: ${
                    memoryAction === "leave"
                        ? "left as is"
                        : `${willMove ? "move" : willCopy ? "copy" : "?"} ${count}`
                }.`,
            );
            promptIO.log.info("[dry-run] No changes written.");
            return 0;
        }

        // --yes is documented as skipping this confirmation, for scripted runs.
        const ok =
            skipConfirm ||
            (await promptIO.confirm(
                "This edits opencode.db + context.db directly. Is OpenCode (TUI / Desktop / serve) fully stopped?",
                false,
            ));
        if (skipConfirm) {
            promptIO.log.warn("--yes: assuming OpenCode (TUI / Desktop / serve) is fully stopped.");
        }
        if (!ok) {
            promptIO.log.warn("Aborted. Stop OpenCode, then re-run.");
            return 1;
        }

        // Checkpoint committed WAL pages, prove both files can be write-locked,
        // and snapshot them through SQLite while the locks prevent new writers.
        opencodeDb.exec("PRAGMA wal_checkpoint(FULL)");
        contextDb.exec("PRAGMA wal_checkpoint(FULL)");
        opencodeDb.exec("BEGIN IMMEDIATE");
        let contextLocked = false;
        const stamp = new Date().toISOString().replace(/[:.]/g, "-");
        const ocBackup = `${opencodeDbPath}.bak-${stamp}`;
        const ctxBackup = `${contextDbPath}.bak-${stamp}`;
        try {
            contextDb.exec("BEGIN IMMEDIATE");
            contextLocked = true;
            await backupDatabaseSnapshot(opencodeDb as DatabaseType, opencodeDbPath, ocBackup);
            await backupDatabaseSnapshot(contextDb as DatabaseType, contextDbPath, ctxBackup);
        } finally {
            if (contextLocked) contextDb.exec("ROLLBACK");
            opencodeDb.exec("ROLLBACK");
        }
        promptIO.log.info(`Backed up: ${ocBackup}`);
        promptIO.log.info(`Backed up: ${ctxBackup}`);

        const result = applyMigrateSession(plan, memoryAction, deps);

        promptIO.log.success("Session re-homed.");
        console.log(`  OpenCode: project ${plan.ocProjectId}, directory ${plan.targetDirectory}`);
        console.log(`  MC identity: ${plan.fromMcIdentity} → ${plan.toMcIdentity}`);
        console.log(`  chunk embeddings re-stamped: ${result.chunkEmbeddingsRestamped}`);
        console.log(
            `  memories: ${result.memoriesRelocated} ${
                memoryAction.startsWith("copy") ? "copied" : "moved"
            }` +
                (result.memoriesMerged ? `, ${result.memoriesMerged} merged` : "") +
                (result.memoriesSkipped
                    ? `, ${result.memoriesSkipped} skipped (already present)`
                    : ""),
        );
        if (result.epochsBumped.length > 0) {
            console.log(`  memory epoch bumped: ${result.epochsBumped.join(", ")}`);
        }
        console.log(
            `Magic Context schema: v${contextSchemaVersionBefore} → v${getPersistedSchemaVersion(contextDb as DatabaseType)}`,
        );
        console.log("Restart OpenCode to pick up the moved session.");
        console.log(
            "If another harness is running, restart it too so every process reloads the same schema fence.",
        );
        return 0;
    } catch (error) {
        console.error(error instanceof Error ? error.message : String(error));
        return 1;
    } finally {
        opencodeDb?.close();
        contextDb?.close();
    }
}
