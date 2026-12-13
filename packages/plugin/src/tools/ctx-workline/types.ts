import type { ContextDatabase } from "../../features/magic-context/storage";
import type { ImitatedReducedArgs } from "../unwrap-imitated-reduced-args";

export type CtxWorklineAction = "apply" | "join" | "leave" | "list" | "claim" | "release";

export interface CtxWorklineArgs extends ImitatedReducedArgs {
    action: CtxWorklineAction;
    /** Workline name for apply and join; empty string otherwise. */
    name?: string;
    /** Exactly five UPPER_SNAKE_CASE category names for apply; empty list otherwise. */
    categories?: string[];
    /** One or more memory ids for claim and release; empty list otherwise. */
    ids?: number[];
}

export interface CtxWorklineToolDeps {
    db: ContextDatabase;
    /** When true (primary Pi entry only), a pi-subagents child session is refused. */
    denySubagentSessions?: boolean;
    /**
     * Drop the cached m[0]/m[1] of the given sessions so their next pass
     * re-renders. Injected by the host registration: Pi clears its per-process
     * and DB caches here; a host without a cache may pass a no-op.
     */
    /**
     * Drop the cached m[0]/m[1] of the given sessions AND mark the project as
     * changed for every other process sharing the DB (Pi bumps the project memory
     * epoch, which the other process compares on its next pass).
     */
    invalidateSessions: (sessionIds: string[], projectPath: string, reason: string) => void;
    /**
     * Directory -> project identity, the same resolution ctx_memory files rows
     * under. Without it the caller must pass the identity as projectPath.
     */
    resolveProjectPath?: (directory: string) => string | undefined;
}
