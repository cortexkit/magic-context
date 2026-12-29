/**
 * The OpenCode 2 terminal UI in a project where another context manager is
 * configured. The server turns Magic Context off there and starts nothing, so
 * the terminal has to say so itself: one alert with the reasons, and a sidebar
 * that names the conflict instead of a panel that looks running. Without a
 * conflict the terminal must stay exactly as it was.
 */
import { afterEach, expect, test } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { getRpcGeneration } from "../../tui/data/context-db";
import { setupWithJsx, v2TuiConflictCheck } from "./index";
import type { V2SlotClaim, V2TuiContext } from "./types";

test.each([
    "new_plugin",
    "moving",
] as const)("ownership %s shows one toast without mounting the TUI", async (state) => {
    const root = createTestTempDir("own-app-tui-");
    const oldData = process.env.XDG_DATA_HOME;
    const oldConfig = process.env.OPENCODE_CONFIG_DIR;
    try {
        const config = join(root.dir, "config");
        const data = join(root.dir, "data");
        const records = join(data, "cortexkit", "setup", "own-apps");
        mkdirSync(config);
        mkdirSync(records, { recursive: true });
        process.env.OPENCODE_CONFIG_DIR = config;
        process.env.XDG_DATA_HOME = data;
        const now = Date.now();
        writeFileSync(
            join(records, "opencode2.json"),
            JSON.stringify({
                schema: "ck.own-app/v1",
                app: "opencode2",
                state,
                parts: ["magic-context"],
                config_dirs: [config],
                since_ms: now,
                ...(state === "moving" && { until_ms: now + 120_000 }),
            }),
        );
        const notices: string[] = [];
        // The only host API supplied is toast. A real mount or registration would throw.
        const ctx = {
            ui: { toast: { show: (toast: { message: string }) => notices.push(toast.message) } },
        } as unknown as V2TuiContext;
        const jsx = () => {
            throw new Error("inactive plugin must not render");
        };
        await (await setupWithJsx(ctx, jsx))();
        await (await setupWithJsx(ctx, jsx))();
        expect(notices).toEqual([
            state === "moving"
                ? "Setup is moving your data to the new CortexKit plugin. Close this window and open it again when Setup is done."
                : "The new CortexKit plugin does this now. You can remove this one from your settings.",
        ]);
    } finally {
        if (oldData === undefined) delete process.env.XDG_DATA_HOME;
        else process.env.XDG_DATA_HOME = oldData;
        if (oldConfig === undefined) delete process.env.OPENCODE_CONFIG_DIR;
        else process.env.OPENCODE_CONFIG_DIR = oldConfig;
        root.cleanup();
    }
});

const DCP_REASON =
    "opencode-dcp plugin is installed — it conflicts with Magic Context's context management";

const cleanups: (() => void)[] = [];
const originalLoadConfig = v2TuiConflictCheck.loadConfig;

afterEach(() => {
    v2TuiConflictCheck.loadConfig = originalLoadConfig;
    for (const cleanup of cleanups.splice(0)) cleanup();
});

function project(opencodeConfig: Record<string, unknown>): string {
    const { dir, cleanup } = createTestTempDir("mc-conflict-", "oc2-tui-");
    cleanups.push(cleanup);
    writeFileSync(join(dir, "opencode.json"), JSON.stringify(opencodeConfig));
    return dir;
}

function fixture(directory: string, alert?: () => Promise<void>) {
    const claims: V2SlotClaim[] = [];
    const alerts: { title: string; message: string }[] = [];
    let unregistered = 0;
    const context: V2TuiContext = {
        location: { directory },
        renderer: { requestRender() {} },
        data: {
            listen: () => () => {},
            location: { default: () => ({ directory }) },
        },
        keymap: { layer: () => {} },
        storage: {
            memory: <Value extends object>(_key: string, options: { initial: Value }) =>
                [
                    options.initial,
                    (mutation: (draft: Value) => void) => mutation(options.initial),
                ] as const,
        },
        ui: {
            router: { current: () => ({ type: "session", sessionID: "ses-conflict" }) },
            slot: (claim) => {
                claims.push(claim);
                return () => {
                    unregistered += 1;
                };
            },
            toast: { show() {} },
            dialog: {
                // Not async, so an implementation that throws does so synchronously,
                // the way a host without a dialog surface would.
                alert(options) {
                    alerts.push(options);
                    return alert ? alert() : Promise.resolve();
                },
                async confirm() {
                    return false;
                },
            },
        },
    };
    return { context, claims, alerts, unregistered: () => unregistered };
}

const jsx = (type: string, props: Record<string, unknown>) => ({ type, props });

function renderSidebar(claims: V2SlotClaim[]): unknown {
    const claim = claims.find((entry) => entry.append === "sidebar.content");
    if (claim?.append !== "sidebar.content") throw new Error("expected the sidebar claim");
    return claim.render({ sessionID: "ses-conflict" });
}

const DISABLED_SIDEBAR = {
    type: "text",
    props: {
        children: [
            "Magic Context · off",
            `• ${DCP_REASON}`,
            "Fix: npx @cortexkit/magic-context@latest doctor",
        ].join("\n"),
    },
};

test("a conflict opens one alert with the reasons and the doctor command", async () => {
    const { context, alerts } = fixture(project({ plugin: ["@tarquinen/opencode-dcp"] }));
    const cleanup = await setupWithJsx(context, jsx);
    try {
        expect(alerts).toEqual([
            {
                title: "⚠️ Magic Context Disabled",
                message: [
                    "Magic Context turned itself off for this project because another context manager is configured:",
                    "",
                    `• ${DCP_REASON}`,
                    "",
                    "OpenCode keeps working without Magic Context. To check and fix the configuration, run:",
                    "npx @cortexkit/magic-context@latest doctor",
                    "then restart OpenCode.",
                ].join("\n"),
            },
        ]);
    } finally {
        cleanup();
    }
});

test("a conflict makes the sidebar say Magic Context is off, on every paint, without a second alert", async () => {
    const { context, claims, alerts, unregistered } = fixture(
        project({ plugin: ["@tarquinen/opencode-dcp"] }),
    );
    const cleanup = await setupWithJsx(context, jsx);
    expect(claims.map((claim) => claim.append)).toEqual(["sidebar.content"]);
    expect(renderSidebar(claims)).toEqual(DISABLED_SIDEBAR);
    expect(renderSidebar(claims)).toEqual(DISABLED_SIDEBAR);
    expect(alerts).toHaveLength(1);
    cleanup();
    expect(unregistered()).toBe(1);
});

test("a conflict starts no RPC client, since the project has no Magic Context server", async () => {
    const { context } = fixture(project({ plugin: ["@tarquinen/opencode-dcp"] }));
    const before = getRpcGeneration();
    const cleanup = await setupWithJsx(context, jsx);
    expect(getRpcGeneration()).toBe(before);
    cleanup();
});

test("without a conflict the terminal is unchanged: no alert, the usual sidebar, the RPC client", async () => {
    const { context, claims, alerts } = fixture(project({}));
    const before = getRpcGeneration();
    const cleanup = await setupWithJsx(context, jsx);
    try {
        expect(alerts).toEqual([]);
        // The text the sidebar paints on a host without the OpenTUI runtime
        // registry before its first snapshot, exactly as before this change.
        expect(renderSidebar(claims)).toEqual({
            type: "text",
            props: { children: "Magic Context · loading…" },
        });
        expect(getRpcGeneration()).toBeGreaterThan(before);
    } finally {
        cleanup();
    }
});

test("Magic Context switched off in its config shows no conflict, as the server checks none", async () => {
    const directory = project({ plugin: ["@tarquinen/opencode-dcp"] });
    mkdirSync(join(directory, ".cortexkit"));
    writeFileSync(join(directory, ".cortexkit", "magic-context.jsonc"), '{ "enabled": false }');
    const { context, claims, alerts } = fixture(directory);
    const cleanup = await setupWithJsx(context, jsx);
    try {
        expect(alerts).toEqual([]);
        expect(renderSidebar(claims)).not.toEqual(DISABLED_SIDEBAR);
    } finally {
        cleanup();
    }
});

test("a failed conflict check is logged and leaves the terminal as it is without a conflict", async () => {
    v2TuiConflictCheck.loadConfig = () => {
        throw new Error("config read failed");
    };
    const { context, claims, alerts } = fixture(project({ plugin: ["@tarquinen/opencode-dcp"] }));
    const cleanup = await setupWithJsx(context, jsx);
    try {
        expect(alerts).toEqual([]);
        expect(renderSidebar(claims)).toEqual({
            type: "text",
            props: { children: "Magic Context · loading…" },
        });
    } finally {
        cleanup();
    }
});

test("an alert that fails does not fail setup, and the sidebar still names the conflict", async () => {
    const rejected = fixture(project({ plugin: ["@tarquinen/opencode-dcp"] }), () =>
        Promise.reject(new Error("dialog surface gone")),
    );
    const cleanupRejected = await setupWithJsx(rejected.context, jsx);
    await Bun.sleep(0);
    expect(renderSidebar(rejected.claims)).toEqual(DISABLED_SIDEBAR);
    cleanupRejected();

    const thrown = fixture(project({ plugin: ["@tarquinen/opencode-dcp"] }), () => {
        throw new Error("no dialog surface");
    });
    const cleanupThrown = await setupWithJsx(thrown.context, jsx);
    expect(renderSidebar(thrown.claims)).toEqual(DISABLED_SIDEBAR);
    cleanupThrown();
});
