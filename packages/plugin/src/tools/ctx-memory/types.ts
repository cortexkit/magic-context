import type { MemorySourceType } from "../../features/magic-context/memory";
import type { RustToolBackends } from "../../plugin/rust-tool-backends";
import type { Database } from "../../shared/sqlite";
import type { ImitatedReducedArgs } from "../unwrap-imitated-reduced-args";

// Actions a DREAMER (curator) run may use. The primary agent's surface is the
// smaller `CTX_MEMORY_PRIMARY_ACTIONS` in constants.ts (write + update):
// consolidation is the dreamer's job. The dreamer keeps `archive` (the single
// soft-remove action, status='archived'; the former `delete` was an exact alias
// and was removed), `merge`, `get` (the id-shaped read the dreamer's manifests
// need) and, through ctx_memory_list, `list`. Memory verification (file
// mapping) and classification (importance/scope/shareable) are not tool
// actions — the verify and classify tasks apply them host-side.
export const CTX_MEMORY_ACTIONS = ["write", "update", "archive", "merge", "get"] as const;

export const CTX_MEMORY_DREAMER_ACTIONS = [...CTX_MEMORY_ACTIONS, "list"] as const;

export type CtxMemoryAction = (typeof CTX_MEMORY_DREAMER_ACTIONS)[number];

export interface CtxMemoryArgs extends ImitatedReducedArgs {
    action?: CtxMemoryAction;
    content?: string;
    category?: string;
    /**
     * Target memory id(s). One unified parameter for all id-taking actions:
     * update requires exactly one, archive one or more (batch), merge two or
     * more, get one or more (≤20, batch read). The former scalar `id` param
     * was folded in here.
     */
    ids?: number[];
    limit?: number;
    reason?: string;
    /** ID of the memory that replaces this one after duplicate memories are consolidated. */
    superseded_by?: number;
}

export interface CtxMemoryToolDeps {
    db: Database;
    ensureProjectRegistered?: (directory: string, db: Database) => Promise<void>;
    /**
     * Resolve the project identity for the active session's directory.
     *
     * Why a function instead of a baked string: OpenCode's top-level
     * `ctx.directory` is the directory the OpenCode process was started
     * in (often `$HOME` when launched via `opencode -s <id>` from outside
     * the project). The session's actual working directory is exposed
     * per-call via `toolContext.directory`. Resolving here ensures
     * `ctx_memory` operates on the session's project, not the launch
     * directory's project.
     */
    resolveProjectPath: (directory: string) => string | undefined;
    /** `memory.fold_into_category_entry` for the active session's project. */
    foldIntoCategoryEntry?: (directory: string) => boolean;
    memoryEnabled?: boolean;
    embeddingEnabled?: boolean;
    allowedActions?: CtxMemoryAction[];
    sourceType?: MemorySourceType;
    rustToolBackends?: RustToolBackends;
}
