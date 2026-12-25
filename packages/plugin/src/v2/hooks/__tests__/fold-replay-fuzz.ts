import type { SessionContext } from "../types";
import { replaceCodeModeCatalog } from "./code-mode-catalog.fixture";
import {
    drainLastGoodSaves,
    installTransientFailure,
    oc2ContextFixture,
} from "./oc2-context.fixture";

/** One step of a generated OpenCode 2 session. `pass` answers the last request and builds the next. */
export type FuzzOp =
    | { op: "instruction"; catalog: number }
    | { op: "user" }
    | { op: "answer" }
    /** A new summary ending `back` rows before the newest row. */
    | { op: "compartment"; back: number }
    /**
     * The host asks for a checkpoint before (`fold`) or after (`native`) it stores
     * its row, and puts the text of `kept` or `recent` rows into the checkpoint.
     */
    | { op: "fold"; kept: number }
    | { op: "native"; manual: boolean; recent: boolean }
    | { op: "restart" }
    | { op: "system" }
    /**
     * `hot`: the provider reported usage so high that the next pass must reduce the request.
     * `busy`: the pass fails with a database error, so the last good request is replayed.
     */
    | { op: "pass"; hot: boolean; busy?: boolean };

/** `tags`: the agent may call ctx_reduce, so every row goes out with its §N§ tag. */
export type FuzzSession = { seed: number; signed: boolean; tags?: boolean; ops: FuzzOp[] };
export type FuzzProblem = { kind: string; pass: number; detail: string };

const catalogs = [0, 1, 2].map((index) => replaceCodeModeCatalog([`CATALOG_${index}`]));
const catalogMetadata = { notice: "instructions", instructionSources: ["core/codemode"] };

function random(seed: number) {
    let state = seed;
    return () => {
        state = (state + 0x6d2b79f5) | 0;
        let t = Math.imul(state ^ (state >>> 15), 1 | state);
        t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
}

export function generateFuzzSession(seed: number): FuzzSession {
    const next = random(seed);
    // Drawn separately, so a seed keeps the steps it had without tags and database errors.
    const separate = random(~seed);
    const tags = separate() < 0.5;
    const pick = (n: number) => Math.floor(next() * n);
    const signed = next() < 0.6;
    const ops: FuzzOp[] = [];
    const passes = 9 + pick(8);
    for (let pass = 0; pass < passes; pass++) {
        const count = 1 + pick(4);
        let folded = false;
        for (let index = 0; index < count; index++) {
            const kind = next();
            if (kind < 0.42)
                ops.push({ op: "instruction", catalog: pick(2) + (next() < 0.15 ? 1 : 0) });
            else if (kind < 0.57) ops.push({ op: "user" });
            else if (kind < 0.75) ops.push({ op: "answer" });
            else if (kind < 0.85) ops.push({ op: "compartment", back: pick(4) });
            else if (kind < 0.95 && !folded) {
                folded = true;
                ops.push(
                    kind < 0.9
                        ? { op: "fold", kept: pick(4) }
                        : { op: "native", manual: next() < 0.4, recent: next() < 0.5 },
                );
            } else ops.push({ op: "restart" });
        }
        const kind = next();
        if (kind >= 0.3 && kind < 0.36) ops.push({ op: "system" });
        ops.push({ op: "pass", hot: kind < 0.3, ...(separate() < 0.2 ? { busy: true } : {}) });
    }
    return { seed, signed, tags, ops };
}

type Request = {
    messages: string[];
    ids: (string | undefined)[];
    system: string;
    hostSystem: string;
    signed: number[];
};

const label = (message: string | undefined): string => {
    if (message === undefined) return "end";
    const parsed = JSON.parse(message) as { id?: string; role: string };
    if (parsed.id?.startsWith("__magic_context_v2_")) return parsed.id.slice(19, 21);
    if (parsed.id?.startsWith("fold-") || parsed.id?.startsWith("native-")) return "checkpoint";
    if (parsed.role === "system") return `i${message.match(/CATALOG_(\d)/)?.[1] ?? "?"}`;
    return `${parsed.role === "user" ? "u" : "a"}${parsed.id?.split("-").at(-1) ?? "?"}`;
};
const group = (name: string) => name.replace(/^i.$/, "instruction").replace(/^[ua].+$/, "row");

/**
 * Run a session against the real context hook. A pass without rebuild
 * permission, and a request replayed after a database error, must repeat the
 * last request byte for byte and only add to it. No pass may keep signed
 * thinking behind bytes it changed.
 */
export async function runFuzzSession(session: FuzzSession, trace?: (line: string) => void) {
    const provider = session.signed ? "anthropic" : "openai";
    const model = session.signed ? "claude-opus-5-5" : "gpt-4.1";
    const f = await oc2ContextFixture(900000 + session.seed, {
        area: "fold-fuzz",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        provider,
        model,
        instructionEpochs: true,
    });
    const transient = installTransientFailure();
    const addTags = (draft: SessionContext) => {
        if (session.tags)
            draft.tools.ctx_reduce = { description: "Reduce context", input: { type: "object" } };
    };
    const problems: FuzzProblem[] = [];
    let previous: Request | undefined;
    let reply = 0;
    let pass = 0;
    let catalog = -1;
    let sinceFold = -1;
    let line: string[] = [];
    try {
        f.compartment(4);
        await f.pass(addTags);
        await drainLastGoodSaves();
        for (const op of session.ops) {
            line.push(
                op.op === "instruction"
                    ? `i${op.catalog}`
                    : op.op === "native"
                      ? `native${op.manual ? "-manual" : ""}`
                      : op.op,
            );
            if (op.op === "instruction") {
                // The host writes an update only when the instructions changed.
                if (op.catalog === catalog) continue;
                catalog = op.catalog;
                f.instruction(catalogs[op.catalog]!, catalogMetadata);
            } else if (op.op === "user") f.user(`User ${reply++}`, 1000);
            else if (op.op === "answer")
                f.respondStored({
                    content: [
                        ...(session.signed
                            ? [
                                  {
                                      type: "reasoning",
                                      text: `SIGNED ${reply}`,
                                      native: { signature: `sig-${reply}` },
                                  },
                              ]
                            : []),
                        { type: "text", text: `Reply ${reply++}` },
                    ],
                    model: { providerID: provider, id: model },
                    finish: "stop",
                    time: { created: 1, completed: 2 },
                    tokens: {
                        input: 10000,
                        output: 50,
                        reasoning: 0,
                        cache: { read: 0, write: 0 },
                    },
                });
            else if (op.op === "compartment") {
                let end = f.rows.length - 1 - op.back;
                while (end > f.coveredThrough && f.rows[end]!.type === "system") end--;
                if (end > f.coveredThrough) f.compartment(end);
            } else if (op.op === "fold") {
                await f.fold(op.kept);
                sinceFold = 0;
            } else if (op.op === "native") {
                await f.nativeFold(
                    3,
                    0,
                    op.recent ? undefined : "",
                    op.manual ? "manual" : undefined,
                );
                sinceFold = 0;
            } else if (op.op === "restart") await f.restart();
            else if (op.op === "system") f.setSystem(`System ${pass}`);
            else {
                f.respond(1, op.hot ? 900000 : 10000);
                let hostSystem = "";
                transient.state.failNext = op.busy === true;
                const result = await f.attempt((draft) => {
                    addTags(draft);
                    hostSystem = JSON.stringify(draft.system);
                });
                // On a host, the last-good save runs long before the next step.
                await drainLastGoodSaves();
                transient.state.failNext = false;
                const log = result.logs.join("\n");
                const permitted = log.includes("rewrite permission: allowed=true");
                const messages = result.draft.messages;
                const current: Request = {
                    messages: messages.map((message) => JSON.stringify(message)),
                    ids: messages.map((message) => message.id),
                    system: JSON.stringify(result.draft.system),
                    hostSystem,
                    signed: messages.flatMap((message, index) =>
                        message.content.some((part) => part.type === "reasoning") ? [index] : [],
                    ),
                };
                trace?.(
                    `${pass}: ${line.join(" ")} => ${result.error ? `REFUSED ${String(result.error).slice(0, 120)}` : permitted ? "rebuild" : log.includes("lkg_replay_served") ? "replay" : "defer"} [${current.messages.map(label).join(" ")}]`,
                );
                if (process.env.FUZZ_LOGS) trace?.(log);
                line = [];
                if (sinceFold >= 0) sinceFold++;
                const at = sinceFold === 1 ? "first" : sinceFold > 1 ? "later" : "unfolded";
                if (!result.error) {
                    if (previous && !permitted) {
                        let same = 0;
                        while (
                            same < previous.messages.length &&
                            previous.messages[same] === current.messages[same]
                        )
                            same++;
                        if (
                            previous.system !== current.system &&
                            previous.hostSystem === hostSystem
                        )
                            problems.push({ kind: `system:${at}`, pass, detail: "" });
                        else if (same < previous.messages.length) {
                            const before = previous.messages[same]!;
                            const after = current.messages[same];
                            const names = [group(label(before)), group(label(after))];
                            problems.push({
                                kind: `bytes:${at}:${names.join(">")}`,
                                pass,
                                detail: `${same}/${previous.messages.length}\n    - ${before.slice(0, 300)}\n    + ${after?.slice(0, 300)}`,
                            });
                        }
                    }
                    if (previous && session.signed)
                        for (const index of previous.signed) {
                            const now = current.ids.indexOf(previous.ids[index]);
                            if (now < 0 || !current.signed.includes(now)) continue;
                            if (
                                previous.system !== current.system ||
                                JSON.stringify(previous.messages.slice(0, index)) !==
                                    JSON.stringify(current.messages.slice(0, now))
                            ) {
                                problems.push({
                                    kind: `signed:${at}:${permitted ? "rebuild" : "defer"}:${previous.hostSystem !== hostSystem ? "host-system" : previous.system !== current.system ? "system" : "messages"}`,
                                    pass,
                                    detail: `${previous.ids[index]}`,
                                });
                                break;
                            }
                        }
                    previous = current;
                } else if (process.env.FUZZ_REFUSALS)
                    problems.push({
                        kind: `refused:${at}`,
                        pass,
                        detail: String(
                            (result.error as Error).cause ?? (result.error as Error).message,
                        ),
                    });
                pass++;
            }
        }
    } finally {
        transient.restore();
        await f.cleanup();
    }
    return problems;
}

/** Remove steps while a problem of the same kind remains. */
export async function shrinkFuzzSession(session: FuzzSession, kind: string) {
    const fails = async (ops: FuzzOp[]) => {
        try {
            return (await runFuzzSession({ ...session, ops })).some((p) => p.kind === kind);
        } catch {
            return false;
        }
    };
    let ops = session.ops;
    for (let size = Math.ceil(ops.length / 2); size >= 1; size = size > 1 ? size >> 1 : 0) {
        for (let at = ops.length - size; at >= 0; at -= size) {
            const fewer = [...ops.slice(0, Math.max(0, at)), ...ops.slice(at + size)];
            if (await fails(fewer)) ops = fewer;
        }
        if (size === 1) {
            // Removing one step can make an earlier one unnecessary.
            for (let at = ops.length - 1; at >= 0; at--) {
                const fewer = ops.filter((_, index) => index !== at);
                if (await fails(fewer)) ops = fewer;
            }
        }
    }
    return { ...session, ops };
}
