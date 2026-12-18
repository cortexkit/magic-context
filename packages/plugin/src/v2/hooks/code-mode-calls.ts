/**
 * OpenCode 2 reserves the tool name `execute` for Code Mode: a tool that runs a
 * script, and the script calls other tools. Those inner calls go through the
 * same `execute.before`/`execute.after` hooks as calls the model makes, with
 * the inner tool's name but the id of the outer `execute` call. Their results
 * go back to the script, never to the model, so the plugin must not append a
 * reminder to them or count them toward one.
 */
export const OPENCODE2_CODE_MODE_TOOL = "execute";

/** Outer Code Mode calls kept at once; an older id is forgotten past this. */
const MAX_OPEN_CODE_MODE_CALLS = 256;

export interface CodeModeCallTracker {
    /** Record a call from `execute.before`, after the call was accepted. */
    started(tool: string, id: string | undefined): void;
    /**
     * Report a call from `execute.after`. Returns true for a call a Code Mode
     * script made. The outer `execute` call's own completion forgets its id.
     * A call without an id is never treated as nested.
     */
    finished(tool: string, id: string | undefined): boolean;
}

export function createCodeModeCallTracker(): CodeModeCallTracker {
    // Insertion order makes the first entry the oldest, so a call whose
    // `execute.after` never arrives (an interrupted run) cannot grow the set
    // without bound.
    const open = new Set<string>();
    return {
        started(tool, id) {
            if (tool !== OPENCODE2_CODE_MODE_TOOL || id === undefined) return;
            open.delete(id);
            open.add(id);
            if (open.size > MAX_OPEN_CODE_MODE_CALLS) {
                const oldest = open.values().next().value;
                if (oldest !== undefined) open.delete(oldest);
            }
        },
        finished(tool, id) {
            if (id === undefined) return false;
            if (tool === OPENCODE2_CODE_MODE_TOOL) {
                open.delete(id);
                return false;
            }
            return open.has(id);
        },
    };
}
