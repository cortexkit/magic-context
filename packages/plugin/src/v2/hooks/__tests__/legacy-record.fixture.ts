import { expect, spyOn } from "bun:test";
import { realpathSync } from "node:fs";
import { join } from "node:path";
import * as headLogger from "../../../shared/logger";
import * as supersession from "../../fold/instruction-supersession";
import { NativeFoldReplay } from "../../fold/native-replay";
import * as replayV3 from "../../fold/native-replay-v3";
import { foldDigest } from "../../fold/owner";
import type { V2Context } from "../types";
import type { oc2ContextFixture } from "./oc2-context.fixture";

// Checkpoint records as 0.49.95 and 0.49.96 wrote them, which carry no
// covered-row coordinate, and the old releases' view of later records.
//
// By default the records are rebuilt by hand from a record this code wrote
// (see `writeLegacyRecords`), and the old release is this code with the
// old validators and without the left-out rows. With MC_OLD_RELEASE_ROOT set
// to a checkout of 0.49.96 (dependencies linked), the old release is that
// checkout's own module graph: its context hook serves the old requests and
// writes the old records, over the same stores.
const oldReleaseRoot = process.env.MC_OLD_RELEASE_ROOT;
export const realOldRelease = oldReleaseRoot !== undefined && oldReleaseRoot !== "";

type Register = (context: V2Context) => Promise<{ dispose(): Promise<void> | void }>;
let oldModules: Promise<Record<string, Record<string, unknown>>> | undefined;
const preparedFixtures = new WeakMap<object, Register>();

/** The old release's context hook for this fixture's stores. */
async function oldReleaseHook(f: Fixture): Promise<Register> {
    const prepared = preparedFixtures.get(f);
    if (prepared) return prepared;
    const src = join(realpathSync(oldReleaseRoot!), "packages/plugin/src");
    oldModules ??= (async () => {
        const names = {
            context: "v2/hooks/context.ts",
            config: "config/index.ts",
            schema: "config/schema/magic-context.ts",
            harness: "shared/harness.ts",
            logger: "shared/logger.ts",
            storage: "features/magic-context/storage.ts",
            lkg: "hooks/magic-context/lkg-slot.ts",
            ctxReduce: "hooks/magic-context/ctx-reduce-availability.ts",
            dbPath: "shared/opencode-db-path.ts",
            media: "v2/fold/host-media.ts",
            dreamTimer: "plugin/dream-timer.ts",
        };
        const entries = await Promise.all(
            Object.entries(names).map(async ([name, path]) => [
                name,
                await import(join(src, path)),
            ]),
        );
        return Object.fromEntries(entries);
    })();
    const old = await oldModules;
    const call = (module: string, name: string, ...args: unknown[]) =>
        (old[module]![name] as (...values: unknown[]) => unknown)(...args);
    call("harness", "setHarness", "opencode2");
    call("dbPath", "resetOpenCodeDbPathStateForTesting");
    const config = (
        old.schema!.MagicContextConfigSchema as { parse(value: unknown): unknown }
    ).parse(f.configInput);
    const spies = [
        spyOn(
            old.config as { loadPluginConfigDetailed(): unknown },
            "loadPluginConfigDetailed",
        ).mockReturnValue({
            config,
        }),
        // The old release's log lines land with this release's, so a test
        // reads both the same way.
        spyOn(
            old.logger as { sessionLog(...args: unknown[]): void },
            "sessionLog",
        ).mockImplementation((...args: unknown[]) =>
            (headLogger.sessionLog as (...values: unknown[]) => void)(...args),
        ),
    ];
    f.onCleanup(async () => {
        for (const spy of spies) spy.mockRestore();
        call("dreamTimer", "_resetDreamTimerForTests");
        call("storage", "closeDatabase");
        call("lkg", "resetLkgSlotsForTest");
        call("ctxReduce", "resetCtxReduceRegisteredGloballyForTest");
        call("dbPath", "resetOpenCodeDbPathStateForTesting");
        call("media", "resetHostMediaForTests");
    });
    const register: Register = async (context) => {
        // A restart into the old release is a new process of it.
        call("lkg", "resetLkgSlotsForTest");
        call("ctxReduce", "resetCtxReduceRegisteredGloballyForTest");
        return (await call("context", "registerContext", context)) as Awaited<ReturnType<Register>>;
    };
    preparedFixtures.set(f, register);
    return register;
}

/** Later restarts run the old release (`old`) or this one. */
async function selectRelease(f: Fixture, old: boolean) {
    f.useRelease(old ? ((await oldReleaseHook(f)) as never) : undefined);
}

export type Fixture = Awaited<ReturnType<typeof oc2ContextFixture>>;
export type Pass = Awaited<ReturnType<Fixture["pass"]>>;

// Both old releases accepted only these replay keys.
const legacyReplayKeys = [
    "floor",
    "controls",
    "blocked",
    "upgrade",
    "withoutRecentContext",
    "retiredInstructionThrough",
    "retiredInstructionIDs",
];
export const replayRecordKeys = (session: string) => [
    `native-fold/v3/${encodeURIComponent(session)}`,
    `native-fold-state/v3/${encodeURIComponent(session)}`,
];
/** What a sent request recorded as left out because of an old checkpoint record. */
export const recordedLeftOut = (f: Fixture) => supersession.instructionsLeftOut(f.db, f.session);

export async function admittedReplay(f: Fixture): Promise<replayV3.ReplayStateV3> {
    const record = (await f.hostStorage.get(replayRecordKeys(f.session)[0]!)) as {
        payload: string;
    };
    return JSON.parse(record.payload).replay;
}
export async function admittedRecord(f: Fixture): Promise<replayV3.AdmissionV3 | undefined> {
    const record = (await f.hostStorage.get(replayRecordKeys(f.session)[0]!)) as
        | { payload: string }
        | null
        | undefined;
    return record ? JSON.parse(record.payload) : undefined;
}

/** An edit there invalidates the record's history proof, without moving the cut. */
export async function hiddenConversationRows(f: Fixture) {
    const record = await admittedRecord(f);
    if (!record) throw new Error("Expected a checkpoint admission record");
    const cut = f.raw
        .prepare("SELECT seq FROM session_message WHERE session_id=? AND id=?")
        .get(f.session, record.proof.admissionID) as { seq: number };
    return f.rows.filter(
        (row) => row.type !== "system" && row.seq > record.replay.floor.after && row.seq < cut.seq,
    );
}
export async function rewriteAdmission(f: Fixture, edit: (value: replayV3.AdmissionV3) => void) {
    const key = replayRecordKeys(f.session)[0]!;
    const record = (await f.hostStorage.get(key)) as { payload: string };
    const value = JSON.parse(record.payload);
    edit(value);
    const payload = JSON.stringify(value);
    await f.hostStorage.set(key, { payload, digest: foldDigest(payload) });
}
/** Rewrites both durable replay records as a 0.49.95 or 0.49.96 checkpoint left them. */
export async function writeLegacyRecords(f: Fixture) {
    for (const key of replayRecordKeys(f.session)) {
        const record = (await f.hostStorage.get(key)) as { payload: string } | undefined;
        if (!record) continue;
        const value = JSON.parse(record.payload);
        delete value.replay.reclaimCoveredInstructionsThrough;
        expect(Object.keys(value.replay).every((name) => legacyReplayKeys.includes(name))).toBe(
            true,
        );
        const payload = JSON.stringify(value);
        await f.hostStorage.set(key, { payload, digest: foldDigest(payload) });
    }
}
/**
 * Serves summary-covered notices, then completes an automatic checkpoint as an
 * old release wrote it. `served` is a notice after the summary boundary, which
 * the old release kept sending after its checkpoint.
 */
export async function legacyCheckpoint(f: Fixture, notices: string[], served?: string) {
    if (realOldRelease) {
        await selectRelease(f, true);
        await f.restart();
    }
    for (const notice of notices) f.instruction(notice);
    f.user("Covered boundary", 1000);
    f.compartment(f.rows.length - 1);
    f.respond();
    if (served) f.instruction(served);
    f.user("Continue the review.", 1000);
    const before = await f.pass();
    for (const notice of notices) expect(before.bytes).toContain(notice);
    await f.nativeFold(3, 0, "");
    if (realOldRelease) {
        // The old release wrote this record itself; the next restart is this release.
        await selectRelease(f, false);
        await writeLegacyRecords(f);
        expect(recordedLeftOut(f)).toBeUndefined();
        return before;
    }
    // This release writes the coordinate; removing it is what makes the record old.
    expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeNumber();
    await writeLegacyRecords(f);
    expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeUndefined();
    expect(recordedLeftOut(f)).toBeUndefined();
    return before;
}
export const permitted = (pass: Pass, allowed: boolean) =>
    expect(pass.logs).toContainEqual(
        expect.stringContaining(`rewrite permission: allowed=${allowed}`),
    );
export const servedChecks = (pass: Pass) =>
    pass.logs.filter((line) => line.includes("served check:"));
/**
 * Validators that also apply the old releases' closed replay key list, on every
 * read path that checks a replay record; the current checks still apply to
 * everything else. Installed only when `install` is called.
 */
export function legacyValidators() {
    const rejected: string[] = [];
    const legacyReplay = (value: unknown) =>
        !!value &&
        typeof value === "object" &&
        Object.keys(value).every((name) => legacyReplayKeys.includes(name));
    const { validAdmissionV3, validCapturedReplayV3, validReplayState } = replayV3;
    let spies: { mockRestore(): void }[] = [];
    return {
        rejected,
        install() {
            spies = [
                spyOn(replayV3, "validReplayState").mockImplementation(
                    ((value: unknown) =>
                        legacyReplay(value) && validReplayState(value)) as typeof validReplayState,
                ),
                spyOn(replayV3, "validAdmissionV3").mockImplementation(((value: unknown) => {
                    const replay = (value as { replay?: unknown } | undefined)?.replay;
                    if (!legacyReplay(replay)) rejected.push("admission");
                    return legacyReplay(replay) && validAdmissionV3(value);
                }) as typeof validAdmissionV3),
                spyOn(replayV3, "validCapturedReplayV3").mockImplementation(((value: unknown) => {
                    const replay = (value as { replay?: unknown } | undefined)?.replay;
                    if (!legacyReplay(replay)) rejected.push("captured");
                    return legacyReplay(replay) && validCapturedReplayV3(value);
                }) as typeof validCapturedReplayV3),
            ];
        },
        restore() {
            for (const spy of spies) spy.mockRestore();
            spies = [];
        },
    };
}
/**
 * An old release. Installing it makes later restarts and their requests the
 * old release's; restoring it makes the next restart this release's again.
 */
export function oldRelease(f: Fixture) {
    const validators = legacyValidators();
    let spies: { mockRestore(): void }[] = [];
    const ignoreLeftOut = () => [
        spyOn(supersession, "instructionsLeftOut").mockReturnValue(undefined),
        spyOn(supersession, "recordInstructionsLeftOut").mockReturnValue(true),
            spyOn(NativeFoldReplay.prototype, "leftOutForPass").mockResolvedValue({}),
    ];
    return {
        rejected: validators.rejected,
        async install() {
            if (realOldRelease) return selectRelease(f, true);
            validators.install();
            spies = ignoreLeftOut();
        },
        /**
         * From the old release's own first checkpoint on, its records are
         * ones it can read; this code then stands for it without the old
         * validators, still without the left-out rows.
         */
        relax() {
            if (realOldRelease) return;
            validators.restore();
        },
        async restore() {
            if (realOldRelease) return selectRelease(f, false);
            validators.restore();
            for (const spy of spies) spy.mockRestore();
            spies = [];
        },
    };
}
/**
 * Lets the work a pass defers to after its request finish, as it does in a
 * plugin process that lives past the request: the last-good request is saved
 * that way.
 */
export async function settle() {
    for (let n = 0; n < 3; n++) await new Promise((resolve) => setImmediate(resolve));
}
/** A request as the old release sends it; `run` is how the test sends it. */
export async function oldReleasePass(f: Fixture, run: () => Promise<Pass> = () => f.pass()) {
    if (realOldRelease) {
        await selectRelease(f, true);
        await f.restart();
        const pass = await run();
        await settle();
        await selectRelease(f, false);
        await f.restart();
        return pass;
    }
    // This code serves an old record as the old release did; it only must
    // not record what it left out.
    const spy = spyOn(supersession, "recordInstructionsLeftOut").mockReturnValue(true);
    try {
        const pass = await run();
        await settle();
        return pass;
    } finally {
        spy.mockRestore();
    }
}
/** Publishes a summary over one more turn, so the next checkpoint's floor moves. */
export function publishHistory(f: Fixture) {
    f.respond();
    f.user("Another reviewed turn.", 1000);
    f.compartment(f.rows.length - 1);
    f.respond();
    f.user("Keep this live tail after the summary.", 1000);
}
/** Makes the host's next write of `key` throw once; returns how many writes failed. */
export function failNextWrite(f: Fixture, key: string) {
    const set = f.hostStorage.set.bind(f.hostStorage);
    let failed = 0;
    const spy = spyOn(f.hostStorage, "set").mockImplementation((async (
        name: string,
        value: unknown,
    ) => {
        if (name === key && failed === 0) {
            failed++;
            throw new Error("injected host storage failure");
        }
        return set(name, value as never);
    }) as typeof f.hostStorage.set);
    return {
        get failed() {
            return failed;
        },
        restore: () => spy.mockRestore(),
    };
}
