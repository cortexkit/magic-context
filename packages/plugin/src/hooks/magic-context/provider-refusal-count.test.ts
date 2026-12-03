import { expect, jest, spyOn, test } from "bun:test";
import { detectOverflow } from "../../features/magic-context/overflow-detection";
import {
    isProviderSizeRefusal,
    ProviderRefusalCounts,
    type ProviderRefusalPass,
    readOpenCodeRefusalMessage,
    refusalHistoryDigest,
    snapshotRefusalHistory,
} from "./provider-refusal-count";

// A count is used only by a pass that shows the refused request's messages again.
// Every pass here sees the same one-message history unless a test says otherwise.
const HISTORY = snapshotRefusalHistory(
    [{ info: { role: "user" }, parts: [{ type: "text", text: "Inspect the reports." }] }],
    readOpenCodeRefusalMessage,
);

function begin(
    counts: ProviderRefusalCounts,
    ...args: Parameters<ProviderRefusalCounts["begin"]>
): ProviderRefusalPass {
    const pass = counts.begin(...args);
    pass.observeHistory(HISTORY);
    return pass;
}

const ROUTE = "openai/gpt-5.2";
const OTHER_ROUTE = "openai/gpt-5.1";
const SESSION = "refusal-session";

test("preparing a request without a provider refusal does not authorize measured reclaim", () => {
    const counts = new ProviderRefusalCounts();
    begin(counts, SESSION).save(ROUTE, 900);
    expect(begin(counts, SESSION).take(ROUTE)).toBeUndefined();
});

test("a counted refusal is consumed once even if the recovery pass does not send", () => {
    const counts = new ProviderRefusalCounts();
    begin(counts, SESSION).save(ROUTE, 900);
    counts.refusal(SESSION, ROUTE);
    const recovery = begin(counts, SESSION);
    expect(recovery.take(ROUTE)).toBe(900);
    expect(recovery.take(ROUTE)).toBeUndefined();
    counts.refusal(SESSION, ROUTE);
    expect(begin(counts, SESSION).take(ROUTE)).toBeUndefined();
});

test("a second refused request has its own count", () => {
    const counts = new ProviderRefusalCounts();
    begin(counts, SESSION).save(ROUTE, 900);
    counts.refusal(SESSION, ROUTE);
    const recovery = begin(counts, SESSION);
    expect(recovery.take(ROUTE)).toBe(900);
    recovery.save(ROUTE, 850);
    counts.refusal(SESSION, ROUTE);
    expect(begin(counts, SESSION).take(ROUTE)).toBe(850);
});

test("restart loses the refused count until a fresh request fails", () => {
    const oldProcess = new ProviderRefusalCounts();
    begin(oldProcess, SESSION).save(ROUTE, 900);
    oldProcess.refusal(SESSION, ROUTE);
    const newProcess = new ProviderRefusalCounts();
    const next = begin(newProcess, SESSION);
    expect(next.take(ROUTE)).toBeUndefined();
    next.save(ROUTE, 850);
    newProcess.refusal(SESSION, ROUTE);
    expect(begin(newProcess, SESSION).take(ROUTE)).toBe(850);
});

test("a refusal for another model cannot arm recovery", () => {
    const counts = new ProviderRefusalCounts();
    begin(counts, SESSION).save(ROUTE, 900);
    counts.refusal(SESSION, OTHER_ROUTE);
    expect(begin(counts, SESSION).take(ROUTE)).toBeUndefined();
});

test("switching models after a refusal discards the old count", () => {
    const counts = new ProviderRefusalCounts();
    begin(counts, SESSION).save(ROUTE, 900);
    counts.refusal(SESSION, ROUTE);
    expect(begin(counts, SESSION).take(OTHER_ROUTE)).toBeUndefined();
});

test("a late preparation or response cannot authorize removal on a newer pass", () => {
    const counts = new ProviderRefusalCounts();
    const earlier = begin(counts, SESSION);
    earlier.save(ROUTE, 880);
    const current = begin(counts, SESSION);
    earlier.save(ROUTE, 900);
    current.save(ROUTE, 850);
    counts.refusal(SESSION, ROUTE, earlier);
    expect(begin(counts, SESSION).take(ROUTE)).toBeUndefined();
});

test("exact HTTP evidence replaces the best-effort count for the same refused pass", () => {
    const counts = new ProviderRefusalCounts();
    const pass = begin(counts, SESSION);
    pass.save(ROUTE, 900);
    counts.refusal(SESSION, ROUTE);
    counts.refusal(SESSION, ROUTE, pass, 1000);
    counts.refusal(SESSION, ROUTE);
    expect(begin(counts, SESSION).take(ROUTE)).toBe(1000);
});

test("a structured OpenCode overflow error does not need familiar wording", () => {
    expect(
        isProviderSizeRefusal({ name: "ContextOverflowError", data: { message: "Refused" } }),
    ).toBe(true);
});

test("a structured provider overflow code does not need familiar wording", () => {
    const body = JSON.stringify({ error: { code: "context_length_exceeded", message: "Refused" } });
    expect(
        isProviderSizeRefusal({ status: 400, message: "Provider refused", responseBody: body }),
    ).toBe(true);
});

test("a rate limit quoting overflow wording does not authorize measured reclaim", () => {
    expect(isProviderSizeRefusal({ status: 429, message: "prompt is too long" })).toBe(false);
});

test("an unstructured context refusal uses the existing overflow detector", () => {
    expect(isProviderSizeRefusal("prompt is too long")).toBe(true);
});

const LITELLM = "input (485974 tokens) is longer than the model's context length (262144)";

test.each<[string, unknown]>([
    ["missing API key", { status: 400, message: `Missing API key; example: ${LITELLM}` }],
    ["invalid credentials", { status: 400, message: `Invalid credentials; see docs: ${LITELLM}` }],
    ["Pi rate limit", `429 Too Many Requests: quota exceeded: ${LITELLM}`],
    ["Pi server error", `500 Internal Server Error: ${LITELLM}`],
    [
        "HTTP 500",
        { status: 500, message: "Internal server error after 413 ms while loading model context" },
    ],
    ["connection reset", new Error("read ECONNRESET after 413 bytes of request payload")],
    [
        "abort",
        new DOMException("The operation was aborted (413 ms into prompt stream)", "AbortError"),
    ],
    [
        "content policy",
        {
            status: 400,
            error: {
                code: "content_policy_violation",
                message: "Your prompt was blocked by content safety rule 413.",
            },
        },
    ],
    [
        "tool-call array validation",
        {
            status: 400,
            error: {
                type: "invalid_request_error",
                message: "messages[4].tool_calls: array length 130 exceeds the limit of 128",
            },
        },
    ],
    [
        "snake-case rate limit",
        { status_code: 429, message: "Request rate exceeds the limit of 60 per minute" },
    ],
    [
        "token rate limit",
        { status: 429, message: "Prompt exceeds the limit of 60000 tokens per minute" },
    ],
    ["plain Copilot rate limit", "429 Prompt exceeds the limit of 64000 tokens"],
    [
        "response authentication status",
        { message: "ContextWindowExceededError: example in auth docs", response: { status: 401 } },
    ],
    ["cancelled request", { name: "CanceledError", message: "prompt is too long" }],
    ["network failure", { code: "ETIMEDOUT", message: "prompt is too long" }],
])("measured refusal rejects %s without changing released detection", (_, error) => {
    expect(detectOverflow(error).isOverflow).toBe(true);
    expect(isProviderSizeRefusal(error)).toBe(false);
});

test.each([
    401, 403, 404, 408, 422, 429, 500, 503,
])("nested numeric-string status %d vetoes a structured size code", (status) => {
    const error = {
        code: "context_length_exceeded",
        status: 400,
        data: { response: { body: JSON.stringify({ status_code: String(status) }) } },
    };
    expect(isProviderSizeRefusal(error)).toBe(false);
});

test("a numeric or text status in a Google-style error code vetoes measured reclaim", () => {
    for (const code of [503, "503"]) {
        const error = { error: { code, message: "prompt is too long" } };
        expect(detectOverflow(error).isOverflow).toBe(true);
        expect(isProviderSizeRefusal(error)).toBe(false);
    }
});

test.each([
    { status: 400, message: LITELLM },
    { status: 400, message: "Prompt exceeds the limit of 64000 tokens" },
    { status: 413, message: "413 payload too large" },
    { statusCode: "413", message: "Request exceeds the limit of 128" },
    "413 payload too large",
    "400 prompt is too long",
    { status: 400, message: "Request exceeds the limit of 128; context length exceeded" },
])("measured refusal keeps recognised size wording with sufficient evidence: %j", (error) => {
    expect(isProviderSizeRefusal(error)).toBe(true);
});

test("a frozen request is counted only once, on its provider refusal", () => {
    const counts = new ProviderRefusalCounts();
    const requests: number[] = [];
    begin(counts, SESSION, 100).freeze(ROUTE, () => {
        requests.push(900);
        return 900;
    });
    expect(requests).toEqual([]);
    const failed = counts.latest(SESSION, 110);
    counts.refusal(SESSION, ROUTE, failed);
    counts.refusal(SESSION, ROUTE, failed);
    expect(requests).toEqual([900]);
    expect(begin(counts, SESSION).take(ROUTE)).toBe(900);
});

test("an older reply cannot count the frozen bytes of a replacement pass", () => {
    const counts = new ProviderRefusalCounts();
    const earlier = begin(counts, SESSION, 100);
    earlier.freeze(ROUTE, () => {
        throw new Error("superseded request counted");
    });
    begin(counts, SESSION, 120).freeze(ROUTE, () => 850);
    expect(counts.latest(SESSION, 110)).toBeUndefined();
    counts.refusal(SESSION, ROUTE, earlier);
    expect(begin(counts, SESSION).take(ROUTE)).toBeUndefined();
});

test.each([
    ["prior accepted assistant", "accepted", false, undefined],
    ["new failed assistant", "new", false, 850],
    ["prior assistant after restart", "accepted", true, undefined],
    ["new assistant after restart", "new", true, undefined],
] as const)("OpenCode 2 terminal fallback rejects stale or unprepared evidence: %s", (_, assistantID, restarted, expected) => {
    const originalProcess = new ProviderRefusalCounts();
    begin(originalProcess, SESSION, undefined, "accepted").save(ROUTE, 850);
    const counts = restarted ? new ProviderRefusalCounts() : originalProcess;
    const matchingPass = counts.latestForTerminalFailure(SESSION, assistantID);
    if (matchingPass) counts.refusal(SESSION, ROUTE, matchingPass);
    expect(begin(counts, SESSION).take(ROUTE)).toBe(expected);
});

test("an overlapping side outcome cannot use the main draft, and the next main pass can", () => {
    const counts = new ProviderRefusalCounts();
    const main = begin(counts, SESSION, 100);
    main.save(ROUTE, 900);
    counts.markOutcomeAmbiguous(SESSION);
    expect(counts.latest(SESSION, 110)).toBeUndefined();
    counts.refusal(SESSION, ROUTE, main);
    const next = begin(counts, SESSION, 120);
    expect(next.take(ROUTE)).toBeUndefined();
    next.save(ROUTE, 800);
    counts.refusal(SESSION, ROUTE, counts.latest(SESSION, 130));
    expect(begin(counts, SESSION, 140).take(ROUTE)).toBe(800);
});

type Row = {
    info: { id: string; role: string };
    parts: Record<string, unknown>[];
};

const userRow = (id: string, text: string): Row => ({
    info: { id, role: "user" },
    parts: [{ type: "text", text }],
});
const toolRow = (id: string, output: string): Row => ({
    info: { id, role: "assistant" },
    parts: [
        {
            type: "tool",
            tool: "bash",
            callID: id,
            state: { status: "completed", input: { command: id }, output },
        },
    ],
});
/** The refused request: an older prompt, one tool turn, and the newest prompt. */
const refusedRows = (): Row[] => [
    userRow("u1", "Inspect the reports."),
    toolRow("a1", "report one"),
    userRow("u2", "AAAA"),
];
const snapshot = (rows: Row[]) => snapshotRefusalHistory(rows, readOpenCodeRefusalMessage);

function refuseRows(counts: ProviderRefusalCounts, rows: Row[]): void {
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(rows));
    pass.save(ROUTE, 900);
    counts.refusal(SESSION, ROUTE);
}

function retryRows(counts: ProviderRefusalCounts, rows: Row[]): number | undefined {
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(rows));
    return pass.take(ROUTE);
}

const text = (row: Row) => row.parts[0] as { text: string };
const state = (row: Row) => (row.parts[0] as { state: Record<string, unknown> }).state;

test.each<[string, (rows: Row[]) => Row[], number | undefined]>([
    ["unchanged history", (rows) => rows, 900],
    [
        "messages appended after the refused request",
        (rows) => [...rows, toolRow("failed", ""), userRow("u3", "Continue.")],
        900,
    ],
    [
        "the newest prompt replaced by text of the same length",
        (rows) => {
            text(rows[2]!).text = "BBBB";
            return rows;
        },
        undefined,
    ],
    [
        "the newest prompt replaced by longer text",
        (rows) => {
            text(rows[2]!).text = "completely different and longer";
            return rows;
        },
        undefined,
    ],
    [
        "the newest prompt shortened",
        (rows) => {
            text(rows[2]!).text = "A";
            return rows;
        },
        undefined,
    ],
    [
        "an older prompt edited",
        (rows) => {
            text(rows[0]!).text = "Inspect the notes!!";
            return rows;
        },
        undefined,
    ],
    [
        "a tool result edited",
        (rows) => {
            state(rows[1]!).output = "report two";
            return rows;
        },
        undefined,
    ],
    [
        "a tool input edited",
        (rows) => {
            state(rows[1]!).input = { command: "other" };
            return rows;
        },
        undefined,
    ],
    ["a message removed", (rows) => [rows[0]!, rows[2]!], undefined],
    ["messages reordered", (rows) => [rows[1]!, rows[0]!, rows[2]!], undefined],
    ["the newest prompt rewound", (rows) => rows.slice(0, 2), undefined],
    [
        "the refused messages no longer at the start",
        (rows) => [userRow("u0", "Earlier."), ...rows],
        undefined,
    ],
])("a refused count belongs to the content of its request: %s", (_, edit, expected) => {
    const counts = new ProviderRefusalCounts();
    refuseRows(counts, refusedRows());
    expect(retryRows(counts, edit(refusedRows()))).toBe(expected);
});

test("an in-place edit of the same message objects after a refusal cannot hide itself", () => {
    const counts = new ProviderRefusalCounts();
    const rows = refusedRows();
    refuseRows(counts, rows);
    // A host that hands over the same objects again, edited in place.
    text(rows[2]!).text = "BBBB";
    expect(retryRows(counts, rows)).toBeUndefined();
});

test("the transform's own writes into the host's objects after the snapshot are not an edit", () => {
    const counts = new ProviderRefusalCounts();
    const rows = refusedRows();
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(rows));
    // What a pass does to the request after its snapshot: tags and placeholders.
    text(rows[0]!).text = `\u00a71\u00a7 ${text(rows[0]!).text}`;
    state(rows[1]!).output = "[dropped \u00a72\u00a7]";
    pass.save(ROUTE, 900);
    counts.refusal(SESSION, ROUTE);
    expect(retryRows(counts, refusedRows())).toBe(900);
});

test("history is digested only when a refusal arms and when a pending count is checked", () => {
    const serialize = spyOn(refusalHistoryDigest, "serialize");
    const hash = spyOn(refusalHistoryDigest, "hash");
    const calls = () => [serialize.mock.calls.length, hash.mock.calls.length];
    try {
        const counts = new ProviderRefusalCounts();
        // Ordinary passes, accepted or failed for another reason: nothing is digested.
        const accepted = counts.begin(SESSION);
        accepted.observeHistory(snapshot(refusedRows()));
        accepted.save(ROUTE, 900);
        expect(accepted.take(ROUTE)).toBeUndefined();
        counts.forget(SESSION);
        const failed = counts.begin(SESSION);
        failed.observeHistory(snapshot(refusedRows()));
        failed.save(ROUTE, 900);
        counts.discardPreparation(SESSION, failed);
        expect(retryRows(counts, refusedRows())).toBeUndefined();
        expect(calls()).toEqual([0, 0]);
        // The refusal arms: one digest per refused message.
        refuseRows(counts, refusedRows());
        expect(calls()).toEqual([3, 3]);
        // The pending count is checked as far as the refused messages reach.
        expect(retryRows(counts, [...refusedRows(), userRow("u3", "Continue.")])).toBe(900);
        expect(calls()).toEqual([6, 6]);
        // A difference in the first message stops the check there.
        refuseRows(counts, refusedRows());
        const edited = refusedRows();
        text(edited[0]!).text = "Edited.";
        const before = calls();
        expect(retryRows(counts, edited)).toBeUndefined();
        expect(calls()).toEqual([before[0]! + 1, before[1]! + 1]);
        // The next ordinary pass digests nothing again.
        const after = calls();
        expect(retryRows(counts, refusedRows())).toBeUndefined();
        expect(calls()).toEqual(after);
    } finally {
        serialize.mockRestore();
        hash.mockRestore();
    }
});

test("a request that ended without a size refusal keeps no history to count against", () => {
    const counts = new ProviderRefusalCounts();
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(refusedRows()));
    counts.discardPreparation(SESSION, pass);
    // Even exact evidence arriving afterwards has no history to belong to.
    counts.refusal(SESSION, ROUTE, pass, 1000);
    expect(retryRows(counts, refusedRows())).toBeUndefined();
});

test("a pass that never shows its history cannot use a pending count", () => {
    const counts = new ProviderRefusalCounts();
    refuseRows(counts, refusedRows());
    expect(counts.begin(SESSION).take(ROUTE)).toBeUndefined();
});
test("missing data in a frozen request does not remeasure a later envelope", () => {
    const counts = new ProviderRefusalCounts();
    let measured = 0;
    begin(counts, SESSION).freeze(ROUTE, () => {
        measured++;
        return undefined;
    });
    counts.refusal(SESSION, ROUTE);
    counts.refusal(SESSION, ROUTE);
    expect(measured).toBe(1);
    expect(begin(counts, SESSION).take(ROUTE)).toBeUndefined();
});

test.each<[string, (counts: ProviderRefusalCounts, pass: ProviderRefusalPass) => void, boolean]>([
    ["a request in flight", () => {}, true],
    ["an accepted request", (counts) => counts.forget(SESSION), false],
    [
        "a request that failed for another reason",
        (counts, pass) => counts.discardPreparation(SESSION, pass),
        false,
    ],
    ["an overlapping side request", (counts) => counts.markOutcomeAmbiguous(SESSION), false],
    ["a refusal that armed its count", (counts) => counts.refusal(SESSION, ROUTE), false],
    [
        "a refusal whose own wire request will be counted next",
        (counts, pass) => counts.discardDraft(SESSION, pass),
        true,
    ],
])("the raw history snapshot lives only while its request is in flight: %s", (_, outcome, retained) => {
    const counts = new ProviderRefusalCounts();
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(refusedRows()));
    pass.save(ROUTE, 900);
    outcome(counts, pass);
    expect(counts.retainsHistorySnapshot(SESSION)).toBe(retained);
});

test("the next pass replaces the previous pass's snapshot", () => {
    const counts = new ProviderRefusalCounts();
    counts.begin(SESSION).observeHistory(snapshot(refusedRows()));
    expect(counts.retainsHistorySnapshot(SESSION)).toBe(true);
    const next = counts.begin(SESSION);
    expect(counts.retainsHistorySnapshot(SESSION)).toBe(false);
    next.observeHistory(snapshot(refusedRows()));
    expect(counts.retainsHistorySnapshot(SESSION)).toBe(true);
});

test("a pass to another model discards the count, so switching back finds none", () => {
    const counts = new ProviderRefusalCounts();
    refuseRows(counts, refusedRows());
    const onOtherModel = counts.begin(SESSION);
    onOtherModel.observeHistory(snapshot(refusedRows()));
    expect(onOtherModel.take(OTHER_ROUTE)).toBeUndefined();
    expect(retryRows(counts, refusedRows())).toBeUndefined();
});

test("an idle session keeps a pending count only in its small form after the grace period", () => {
    const counts = new ProviderRefusalCounts();
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(refusedRows()));
    pass.freeze(ROUTE, () => 900);
    expect(counts.retainsFrozenDraft(SESSION)).toBe(true);
    counts.refusal(SESSION, ROUTE);
    jest.useFakeTimers();
    try {
        counts.endRun(SESSION);
        jest.advanceTimersByTime(5_100);
        expect(counts.retainsHistorySnapshot(SESSION)).toBe(false);
        expect(counts.retainsFrozenDraft(SESSION)).toBe(false);
        // The user's next message, long after idle, still recovers.
        expect(retryRows(counts, refusedRows())).toBe(900);
    } finally {
        jest.useRealTimers();
    }
});

test("a repeated run end cannot extend the grace period", () => {
    const counts = new ProviderRefusalCounts();
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(refusedRows()));
    pass.freeze(ROUTE, () => 900);
    jest.useFakeTimers();
    try {
        counts.endRun(SESSION);
        jest.advanceTimersByTime(4_900);
        counts.endRun(SESSION);
        jest.advanceTimersByTime(200);
        expect(counts.retainsHistorySnapshot(SESSION)).toBe(false);
        expect(counts.retainsFrozenDraft(SESSION)).toBe(false);
    } finally {
        jest.useRealTimers();
    }
});

test("a wire count already in progress can arm within the grace period", () => {
    const counts = new ProviderRefusalCounts();
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(refusedRows()));
    counts.discardDraft(SESSION, pass);
    counts.endRun(SESSION);
    expect(counts.retainsHistorySnapshot(SESSION)).toBe(true);
    counts.refusal(SESSION, ROUTE, pass, 1000);
    expect(counts.retainsHistorySnapshot(SESSION)).toBe(false);
    expect(retryRows(counts, refusedRows())).toBe(1000);
});

test("a wire count still in progress at grace expiry cannot arm later", () => {
    const counts = new ProviderRefusalCounts();
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(refusedRows()));
    counts.discardDraft(SESSION, pass);
    jest.useFakeTimers();
    try {
        counts.endRun(SESSION);
        jest.advanceTimersByTime(5_100);
        expect(counts.retainsHistorySnapshot(SESSION)).toBe(false);
        counts.refusal(SESSION, ROUTE, pass, 1000);
        expect(retryRows(counts, refusedRows())).toBeUndefined();
    } finally {
        jest.useRealTimers();
    }
});

test("preparation and exact evidence arriving after grace expiry cannot replace an armed count", () => {
    const counts = new ProviderRefusalCounts();
    const pass = counts.begin(SESSION);
    pass.observeHistory(snapshot(refusedRows()));
    pass.save(ROUTE, 900);
    counts.refusal(SESSION, ROUTE, pass);
    jest.useFakeTimers();
    try {
        counts.endRun(SESSION);
        jest.advanceTimersByTime(5_100);
        pass.observeHistory(snapshot(refusedRows()));
        expect(counts.retainsHistorySnapshot(SESSION)).toBe(false);
        pass.freeze(ROUTE, () => 1_000);
        expect(counts.retainsFrozenDraft(SESSION)).toBe(false);
        counts.refusal(SESSION, ROUTE, pass, 1000);
        expect(retryRows(counts, refusedRows())).toBe(900);
    } finally {
        jest.useRealTimers();
    }
});

test("a replacement request cancels the grace timer and releases the previous request immediately", () => {
    const counts = new ProviderRefusalCounts();
    const pass = begin(counts, SESSION);
    pass.freeze(ROUTE, () => 900);
    const schedule = spyOn(globalThis, "setTimeout");
    const cancel = spyOn(globalThis, "clearTimeout");
    try {
        counts.endRun(SESSION);
        const timer = schedule.mock.results[0]!.value;
        counts.begin(SESSION);
        expect(cancel).toHaveBeenCalledWith(timer);
        expect(counts.retainsHistorySnapshot(SESSION)).toBe(false);
        expect(counts.retainsFrozenDraft(SESSION)).toBe(false);
    } finally {
        schedule.mockRestore();
        cancel.mockRestore();
        counts.forget(SESSION);
    }
});

test("the run-end grace timer does not keep the process alive", () => {
    const counts = new ProviderRefusalCounts();
    begin(counts, SESSION);
    const schedule = spyOn(globalThis, "setTimeout");
    try {
        counts.endRun(SESSION);
        const timer = schedule.mock.results[0]!.value as unknown as NodeJS.Timeout;
        expect(timer.hasRef()).toBe(false);
    } finally {
        schedule.mockRestore();
        counts.forget(SESSION);
    }
});
