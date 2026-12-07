import { expect, it, spyOn } from "bun:test";
import {
    getOrCreateSessionMeta,
    insertTag,
    markProtectedTailPolicyV3Seeded,
} from "../../features/magic-context/storage";
import { checkCompartmentTrigger } from "../../hooks/magic-context/compartment-trigger";
import { setBoundedRawMessageProvider } from "../../hooks/magic-context/read-session-chunk";
import * as logger from "../../shared/logger";
import { V2StoreReader, V2StoreReaderPool } from "../store-reader";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { createV2RawMessageProvider, createV2RawMessageReader } from "./store";

for (const readPath of ["anchored", "full"] as const) {
    it(`logs the ${readPath} OpenCode 2 trigger read only above the fixed threshold`, async () => {
        const f = await oc2ContextFixture(1089, { area: `historian-trigger-timing-${readPath}` });
        const path = process.env.OPENCODE_DB!;
        const pool = new V2StoreReaderPool();
        const unregister = setBoundedRawMessageProvider(
            f.session,
            createV2RawMessageProvider(
                createV2RawMessageReader(() => pool.open(path), path),
                f.session,
            ),
        );
        const log = spyOn(logger, "sessionLog");
        const realPage = V2StoreReader.prototype.messagePage;
        let time = 0;
        let delay = 0;
        let rows = 0;
        const clock = spyOn(performance, "now").mockImplementation(() => time);
        const page = spyOn(V2StoreReader.prototype, "messagePage").mockImplementation(function (
            this: V2StoreReader,
            ...args: Parameters<V2StoreReader["messagePage"]>
        ) {
            time += delay;
            delay = 0;
            const result = realPage.apply(this, args);
            rows += result.length;
            return result;
        });
        const priorEnv = process.env.NODE_ENV;
        process.env.NODE_ENV = "production";
        try {
            if (readPath === "anchored") {
                f.compartment(2);
                f.providerFold();
            }
            markProtectedTailPolicyV3Seeded(f.db, f.session, 1);
            insertTag(f.db, f.session, f.rows[2]!.id, "message", 4000, 1, 0, null, 0, null, null, {
                tokenCount: 1000,
                inputTokenCount: 0,
                reasoningTokenCount: 0,
            });
            const meta = getOrCreateSessionMeta(f.db, f.session);
            const trigger = (elapsed: number) => {
                log.mockClear();
                rows = 0;
                delay = elapsed;
                const result = checkCompartmentTrigger(
                    f.db,
                    f.session,
                    meta,
                    { percentage: 10, inputTokens: 12_800 },
                    10,
                    65,
                    1000,
                    undefined,
                    undefined,
                    undefined,
                    128_000,
                );
                const lines = log.mock.calls
                    .filter(
                        ([session, text]) =>
                            session === f.session &&
                            String(text).startsWith("historian trigger raw read:"),
                    )
                    .map(([, text]) => text);
                expect(rows).toBe(readPath === "anchored" ? 26 : 28);
                return { result, rows, lines };
            };
            const below = trigger(19);
            const at = trigger(20);
            const above = trigger(21);
            expect(below.lines).toEqual([]);
            expect(at).toEqual(below);
            expect(above).toEqual({
                ...below,
                lines: [
                    `historian trigger raw read: path=${readPath} rows=${below.rows} duration_ms=21.0`,
                ],
            });
        } finally {
            if (priorEnv === undefined) delete process.env.NODE_ENV;
            else process.env.NODE_ENV = priorEnv;
            page.mockRestore();
            clock.mockRestore();
            log.mockRestore();
            unregister();
            pool.close();
            await f.cleanup();
        }
    });
}
