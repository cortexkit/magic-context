import { expect, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
    cleanupTestTempDir,
    createTestTempDir,
    createTestTempDirFromPath,
} from "../../../plugin/src/shared/test-temp-dir";
import { generateIssueLogTemplates, OUTPUT } from "../../scripts/generate-issue-log-templates";
import { ISSUE_LOG_SOURCE_FILES, ISSUE_LOG_TEMPLATES } from "./issue-log-templates.generated";
import { IssuePrivacy } from "./issue-privacy";
import { parseLogLine } from "./log-lines";

function createRustSourceRoots(root: string) {
    for (const name of [
        "mc-base",
        "mc-db",
        "mc-ports",
        "mc-search",
        "mc-view",
        "mc-summary",
        "mc-dreamer",
        "mc-module",
    ])
        mkdirSync(join(root, "crates", name, "src"), { recursive: true });
}

test("every shipped logging call is represented by the regenerated template module", () => {
    expect(generateIssueLogTemplates()).toBe(
        readFileSync(new URL(`../../../../${OUTPUT}`, import.meta.url), "utf8"),
    );
    for (const directory of [
        "packages/plugin/src/plugin/",
        "packages/plugin/src/v2/",
        "packages/plugin/src/hooks/",
        "packages/pi-plugin/src/",
        "crates/mc-base/src/",
        "crates/mc-db/src/",
        "crates/mc-ports/src/",
        "crates/mc-search/src/",
        "crates/mc-view/src/",
        "crates/mc-summary/src/",
        "crates/mc-dreamer/src/",
        "crates/mc-module/src/",
    ]) {
        expect(ISSUE_LOG_SOURCE_FILES.some((path) => path.startsWith(directory))).toBe(true);
    }
    expect(ISSUE_LOG_SOURCE_FILES).toEqual([...new Set(ISSUE_LOG_SOURCE_FILES)].sort());
    for (const path of ISSUE_LOG_SOURCE_FILES) expect(path).toMatch(/\.(?:ts|rs)$/);
}, 30_000);

test("blank lines above a copied log call leave generated output byte-identical", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "issue-log-line-shift-"));
    const path = "packages/plugin/src/shared/write-transaction-timing.ts";
    const source = readFileSync(new URL(`../../../../${path}`, import.meta.url), "utf8");
    const shifted = source.replace("        log(", "\n\n        log(");
    expect(shifted).not.toBe(source);
    try {
        createRustSourceRoots(root);
        for (const directory of ["packages/plugin/src/shared", "packages/pi-plugin/src"])
            mkdirSync(join(root, directory), { recursive: true });
        writeFileSync(join(root, path), source);
        const original = generateIssueLogTemplates(root);
        expect(original).toContain("slow write transaction: site=");
        writeFileSync(join(root, path), shifted);
        expect(generateIssueLogTemplates(root)).toBe(original);
    } finally {
        cleanupTestTempDir(root);
    }
});

test("call and file traversal order leave generated templates unchanged", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "issue-log-call-order-"));
    const first = "packages/plugin/src/first.ts";
    const second = "packages/pi-plugin/src/second.ts";
    const rust = "crates/mc-module/src/example.rs";
    const put = (path: string, calls: string[]) => {
        mkdirSync(dirname(join(root, path)), { recursive: true });
        writeFileSync(join(root, path), calls.join("\n"));
    };
    const firstCalls = ["log(`shared ${sessionId}`);", "log(`shared ${path}`);"];
    // Canonically equivalent strings also need a traversal-independent tie-break.
    const secondCalls = ['log("same \u00e9e\u0301");', 'log("same e\u0301\u00e9");'];
    const rustCalls = ['tracing::info!("Rust first");', 'tracing::warn!("Rust second");'];
    try {
        createRustSourceRoots(root);
        put(first, firstCalls);
        put(second, secondCalls);
        put(rust, rustCalls);
        const original = generateIssueLogTemplates(root);
        put(first, [...firstCalls].reverse());
        put(second, [...secondCalls].reverse());
        put(rust, [...rustCalls].reverse());
        expect(generateIssueLogTemplates(root)).toBe(original);
        put(first, secondCalls);
        put(second, [...firstCalls, firstCalls[0]]);
        expect(generateIssueLogTemplates(root)).toBe(original);
    } finally {
        cleanupTestTempDir(root);
    }
});

test("extraction follows aliases, forwarding wrappers, concatenations and Rust field-first messages", async () => {
    const { dir: root, cleanup } = createTestTempDir("issue-log-source-");
    const put = (path: string, text: string) => {
        mkdirSync(dirname(join(root, path)), { recursive: true });
        writeFileSync(join(root, path), text);
    };
    try {
        createRustSourceRoots(root);
        put(
            "packages/plugin/src/logger.ts",
            "export function log(message: string) {}\nexport function sessionLog(sessionId: string, message: string) {}\n",
        );
        put(
            "packages/plugin/src/example.ts",
            [
                'import { log as renamed, sessionLog } from "./logger";',
                'function warning(message: string) { renamed("wrapper: " + message); }',
                'const reason: "cache_hit" | "hard_fold" = "cache_hit";',
                'sessionLog("ses_fixture", `elapsed ${duration}ms reason=${reason}`);',
                'warning("provider failed: " + error);',
                'renamed("a new fixed message");',
            ].join("\n"),
        );
        put(
            "packages/pi-plugin/src/example.ts",
            "function log(message: string) {}\nlog(`Pi pass: ${count} messages`);",
        );
        put(
            "crates/mc-db/src/example.rs",
            'tracing::warn!(session = %session_id, reason = "private", "Rust failed: {error}");',
        );
        const generated = generateIssueLogTemplates(root);
        put("templates.generated.ts", generated);
        const decoded = (await import(join(root, "templates.generated.ts"))) as {
            ISSUE_LOG_TEMPLATES: typeof ISSUE_LOG_TEMPLATES;
            ISSUE_LOG_SOURCE_FILES: typeof ISSUE_LOG_SOURCE_FILES;
        };
        expect(decoded.ISSUE_LOG_SOURCE_FILES).toEqual([
            "crates/mc-db/src/example.rs",
            "packages/pi-plugin/src/example.ts",
            "packages/plugin/src/example.ts",
        ]);
        const parts = decoded.ISSUE_LOG_TEMPLATES.flatMap((template) => template.parts);
        for (const wording of [
            "a new fixed message",
            "wrapper: provider failed: ",
            "elapsed ",
            "ms reason=cache_hit",
            "Pi pass: ",
            "Rust failed: ",
        ])
            expect(parts).toContain(wording);
        expect(parts).not.toContain("private");
    } finally {
        cleanup();
    }
});

test("all generated templates retain their static parts and omit canaries in every slot", () => {
    const privacy = new IssuePrivacy({});
    const canary =
        " PRIVATE_PROMPT_CANARY PRIVATE_FILE_CANARY PRIVATE_TOOL_CANARY error /home/PRIVATE_HOME_CANARY/private.env API_KEY=ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890 ";
    for (const template of ISSUE_LOG_TEMPLATES) {
        expect(template.parts.length).toBe(template.slots.length + 1);
        const message = template.parts.join(canary);
        const output = privacy.logLine(
            `[2026-09-05T10:41:07.130Z] [magic-context][ses_private700] ${message}`,
        );
        for (const part of template.parts) expect(output, JSON.stringify(template)).toContain(part);
        for (const token of [
            "PRIVATE_PROMPT_CANARY",
            "PRIVATE_FILE_CANARY",
            "PRIVATE_TOOL_CANARY",
            "PRIVATE_HOME_CANARY",
            "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890",
        ])
            expect(output).not.toContain(token);
    }
});

test("linked storage failures keep only fixed causes and anonymous paths", () => {
    const privacy = new IssuePrivacy({});
    const format = (reason: string) =>
        privacy.logLine(
            `[2026-09-05T10:41:07.130Z] [magic-context] storage permission tightening failures=1: storage root link /home/private-person/My Alias: ${reason}`,
        );
    for (const errno of ["ENOENT", "ELOOP", "EACCES", "EPERM", "ENOTDIR"]) {
        const line = format(errno);
        expect(line).toContain(`: ${errno}`);
        expect(line).not.toContain("private-person");
        expect(line).not.toContain("My Alias");
    }
    const nonDirectory = format("/Volumes/Private Disk/Not A Folder is not a directory");
    expect(nonDirectory).toContain("is not a directory");
    expect(nonDirectory).not.toContain("Private Disk");
    expect(nonDirectory).not.toContain("Not A Folder");
    const unknown = format("CUSTOM_ERRNO: private reason from the filesystem");
    expect(unknown).not.toContain("CUSTOM_ERRNO");
    expect(unknown).not.toContain("private reason");
});

test("template slots keep individual measurements, enums, models, versions and identity aliases", () => {
    const privacy = new IssuePrivacy({});
    const line = (text: string) =>
        privacy.logLine(`[2026-09-05T10:41:07.130Z] [magic-context][ses_private700] ${text}`);
    expect(line("transform completed in 29.5ms (10 messages, 2 targets, watermark: 8)")).toContain(
        "transform completed in 29.5ms (10 messages, 2 targets, watermark: 8)",
    );
    expect(
        line(
            'historian failure: source=validation reason="private-tool-output" chunkRange=12-18 fallbackModel=opencode/deepseek-v4.1-flash-free twoPass=true',
        ),
    ).toContain(
        'historian failure: source=validation reason="<text omitted>" chunkRange=12-18 fallbackModel=opencode/deepseek-v4.1-flash-free twoPass=true',
    );
    expect(
        line(
            "historian: prompt attempt 2 failed: TypeError: /home/private-canary sk-ant-api03-PRIVATE_CANARY",
        ),
    ).toContain("historian: prompt attempt 2 failed: <text omitted>");
    expect(line("unknown upstream wording TypeError: private-canary")).toContain(
        "TypeError: <text omitted>",
    );
    expect(line("unknown upstream wording TypeError: private-canary")).not.toContain(
        "unknown upstream wording",
    );
});

test("shared Oh My Pi refusal logs keep the Codex WebSocket remedies and version", () => {
    const guidance =
        "Magic Context could not safely prepare this turn because Oh My Pi 18.2.6 does not support checking ChatGPT (Codex) WebSocket follow-ups. Run `omp update` or turn off WebSockets with `omp config set providers.openaiWebsockets off`. Sending your message again works for this turn.";
    const diagnostic =
        "stage=provider dispatch elapsed=132ms recovery=no managed result; refused (provider request does not match this pass's managed dispatch (chained continuation: no completed managed response is recorded for this continuation); provider API=openai-codex-responses shape=input,previous_response_id)";
    const line = new IssuePrivacy({}).logLine(
        `[2026-09-05T10:41:07.130Z] [magic-context][pi] CONTEXT REFUSED ${guidance} ${JSON.stringify(diagnostic)}`,
    );
    expect(line).toContain(guidance);
});

test("raw message preserves quoted and duplicate fields without changing existing parsed values", () => {
    const message =
        'historian failure: source=validation reason="tool output with spaces" chunkRange=12-18 fallbackModel=opencode/model twoPass=true count=1 count=2';
    for (const envelope of [
        `[2026-09-05T10:41:07.130Z] [magic-context][ses_private] `,
        "2026-09-05T10:41:07.130Z INFO  magic-context session=opencode:ses_private tag=historian ",
        "2026-09-05T10:41:07.130Z INFO  magic-context.historian: [session=opencode:ses_private] ",
    ]) {
        const parsed = parseLogLine(envelope + message)!;
        const { rawMessage, ...existing } = parsed;
        expect(rawMessage).toBe(message);
        expect(existing).toMatchObject({
            session: "ses_private",
            message: "historian failure:",
            kv: {
                source: "validation",
                reason: "tool output with spaces",
                chunkRange: "12-18",
                fallbackModel: "opencode/model",
                twoPass: "true",
                count: "2",
            },
        });
    }
});

test("inserted path and identity values are aliased in place, not only in the fallback fields", () => {
    for (const [hint, value, alias] of [
        ["session", "ses_PRIVATE_ALIAS_CANARY", "session-2"],
        ["message", "msg_PRIVATE_ALIAS_CANARY", "session-2"],
        ["value", "pj-PRIVATE_ALIAS_CANARY", "project-1"],
        ["path", "/home/PRIVATE_ALIAS_CANARY/file.txt", "~/path-1"],
    ]) {
        const template = ISSUE_LOG_TEMPLATES.find(
            ({ slots }) => slots.length === 1 && slots[0] === hint,
        );
        if (!template) throw new Error(`No single-slot template for ${hint}`);
        const message = template.parts.join(value);
        const output = new IssuePrivacy({}).logLine(
            `[2026-09-05T10:41:07.130Z] [magic-context][ses_envelope] ${message}`,
        );
        expect(output).toContain(template.parts.join(alias));
        expect(output).not.toContain("PRIVATE_ALIAS_CANARY");
    }
    expect(
        new IssuePrivacy({}).logLine(
            "[2026-09-05T10:41:07.130Z] [magic-context][ses_envelope] historian: prompt attempt 1 failed: 1.2.3",
        ),
    ).toContain("historian: prompt attempt 1 failed: 1.2.3");
});
