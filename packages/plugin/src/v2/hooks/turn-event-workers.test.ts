import { afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { DreamerConfigSchema } from "../../config/schema/magic-context";
import {
    deleteSessionActivity,
    readSessionActivity,
} from "../../features/magic-context/session-activity";
import { openDatabase } from "../../features/magic-context/storage";
import * as logger from "../../shared/logger";
import {
    __resetNotificationStateForTests,
    acknowledgeNotifications,
    drainNotifications,
} from "../../shared/rpc-notifications";
import { aborted, flushStream, retryClock } from "../event-subscription.fixture";
import { startDreamTrigger } from "./dream-trigger";
import type { V2Context } from "./types";
import { startUpdateChecks } from "./update-check";

const hour = 60 * 60 * 1000;
const activityAt = 1234;
const execution = (sessionID: string) => ({
    type: "session.execution.succeeded",
    data: { sessionID },
});

beforeEach(() => __resetNotificationStateForTests());
afterEach(() => __resetNotificationStateForTests());

function updateToasts() {
    const toasts = drainNotifications().filter(
        ({ type, payload }) =>
            type === "toast" &&
            String(payload.message).includes("Magic Context 999.0.0 is available"),
    );
    acknowledgeNotifications(toasts.map(({ id }) => id));
    return toasts;
}

function rejectingStream(error: Error): AsyncIterable<never> {
    return { [Symbol.asyncIterator]: () => ({ next: () => Promise.reject(error) }) };
}

function fixture(
    kind: "update" | "dream",
    stream: (signal: AbortSignal, attempt: number) => AsyncIterable<unknown>,
    bodyFailure?: (event: number) => string | undefined,
) {
    let attempts = 0;
    let bodyCalls = 0;
    const failBody = () => {
        const message = bodyFailure?.(bodyCalls++);
        if (message !== undefined) throw new Error(message);
    };
    const event: V2Context["event"] = {
        subscribe: ({ signal }) => stream(signal, ++attempts),
    };
    const check = mock(async () => "999.0.0");
    const readThrottle = mock(async () => stored);
    let stored: unknown;
    const db = kind === "dream" ? openDatabase() : null;
    if (kind === "dream" && !db) throw new Error("throwaway store unavailable");
    const directory = "/tmp/v2-project";
    const ledgerSessions: string[] = [];
    const worker =
        kind === "update"
            ? startUpdateChecks(
                  {
                      event,
                      storage: {
                          get: readThrottle,
                          set: async (_key, value) => {
                              failBody();
                              stored = value;
                          },
                      },
                  },
                  check,
              )
            : startDreamTrigger(
                  {
                      event,
                      location: { directory },
                      session: {
                          get: async () => ({ location: { directory } }),
                      } as V2Context["session"],
                  },
                  {
                      config: DreamerConfigSchema.parse({ disable: true }),
                      executor: { capabilities: { tools: false } } as never,
                      projectIdentity: () => "git:v2-turn-event-worker",
                      openReader: () => ({
                          rootSessionActivity(ids) {
                              failBody();
                              ledgerSessions.push(...ids);
                              return new Map(ids.map((id) => [id, activityAt]));
                          },
                          close() {},
                      }),
                  },
              );
    return {
        worker,
        attempts: () => attempts,
        check,
        readThrottle,
        expectHandled(...sessions: string[]) {
            if (db) {
                expect(sessions.map((id) => readSessionActivity(db, id))).toEqual(
                    sessions.map(() => activityAt),
                );
            } else {
                expect(check).toHaveBeenCalledTimes(sessions.length);
                expect(updateToasts()).toHaveLength(sessions.length);
            }
        },
        async cleanup() {
            await worker.dispose();
            if (db) deleteSessionActivity(db, ledgerSessions);
        },
    };
}

for (const kind of ["update", "dream"] as const) {
    const subscriptionEnded = `[magic-context] v2 ${kind} event subscription ended; retrying`;
    const handlerFailed =
        kind === "update"
            ? "[magic-context] v2 update check unavailable"
            : "[magic-context] v2 dream scheduling failed";

    for (const ending of ["EOF", "rejection"] as const) {
        test(`v2 ${kind} reconnects after ${ending} and handles a later event`, async () => {
            const clock = retryClock();
            const logs = spyOn(logger, "log").mockImplementation(() => {});
            const session = `ses-reconnect-${ending}`;
            const error = ending === "rejection" ? new Error("disconnected") : undefined;
            const f = fixture(kind, async function* (signal, attempt) {
                if (attempt === 1) {
                    if (error) throw error;
                    return;
                }
                yield execution(session);
                await aborted(signal);
            });
            try {
                await flushStream();
                await clock.advance(125);
                expect(f.attempts()).toBe(2);
                f.expectHandled(session);
                await f.worker.dispose();
                expect(logs.mock.calls.filter(([line]) => line === subscriptionEnded)).toEqual([
                    [subscriptionEnded, error],
                ]);
            } finally {
                await f.cleanup();
                logs.mockRestore();
                clock.restore();
            }
        });
    }

    test(`v2 ${kind} backs off across repeated failures and logs again after a stable stream`, async () => {
        const clock = retryClock();
        const logs = spyOn(logger, "log").mockImplementation(() => {});
        const stable = Promise.withResolvers<void>();
        const first = new Error("first failure");
        const afterRecovery = new Error("failure after recovery");
        const f = fixture(kind, async function* (signal, attempt) {
            if (attempt === 1) throw first;
            if (attempt <= 3) throw new Error("still failing");
            if (attempt === 4) {
                await stable.promise;
                throw afterRecovery;
            }
            yield { type: "unrelated" };
            await aborted(signal);
        });
        try {
            await flushStream();
            const attempts = [f.attempts()];
            for (const ms of [124, 1, 249, 1, 499, 1]) {
                await clock.advance(ms);
                attempts.push(f.attempts());
            }
            expect(attempts).toEqual([1, 1, 2, 2, 3, 3, 4]);
            const outageLogs = () => logs.mock.calls.filter(([line]) => line === subscriptionEnded);
            expect(outageLogs()).toEqual([[subscriptionEnded, first]]);

            await clock.advance(30_000);
            stable.resolve();
            await flushStream();
            expect(outageLogs()).toEqual([
                [subscriptionEnded, first],
                [subscriptionEnded, afterRecovery],
            ]);
            await clock.advance(125);
            expect(f.attempts()).toBe(5);
        } finally {
            stable.resolve();
            await f.cleanup();
            logs.mockRestore();
            clock.restore();
        }
    });

    test(`v2 ${kind} disposes during backoff without another subscription`, async () => {
        const clock = retryClock();
        const logs = spyOn(logger, "log").mockImplementation(() => {});
        const f = fixture(kind, () => rejectingStream(new Error("disconnected")));
        try {
            await flushStream();
            expect(clock.delays).toEqual([125]);
            let finished = false;
            const dispose = f.worker.dispose().then(() => {
                finished = true;
            });
            await flushStream();
            expect({ finished, attempts: f.attempts() }).toEqual({ finished: true, attempts: 1 });
            await clock.advance(125);
            await dispose;
            expect(f.attempts()).toBe(1);
            expect(logs.mock.calls.filter(([line]) => line === subscriptionEnded)).toHaveLength(1);
        } finally {
            await clock.advance(125);
            await f.cleanup();
            logs.mockRestore();
            clock.restore();
        }
    });

    test(`v2 ${kind} continues on the same subscription after a handler failure and deduplicates logs`, async () => {
        const clock = retryClock();
        const logs = spyOn(logger, "log").mockImplementation(() => {});
        const failures = [
            "write failed",
            undefined,
            "write failed",
            "write failed",
            "read failed",
            undefined,
        ];
        const sessions = failures.map((_, index) => `ses-handler-${index}`);
        const f = fixture(
            kind,
            async function* (signal) {
                for (const [index, session] of sessions.entries()) {
                    if (index === 2) clock.elapse(hour);
                    yield execution(session);
                }
                await aborted(signal);
            },
            (index) => failures[index],
        );
        try {
            await flushStream();
            expect(f.attempts()).toBe(1);
            f.expectHandled("ses-handler-1", "ses-handler-5");
            expect(
                logs.mock.calls
                    .filter(([line]) => line === handlerFailed)
                    .map(([, error]) => (error as Error).message),
            ).toEqual(["write failed", "write failed", "read failed"]);
            expect(logs.mock.calls.filter(([line]) => line === subscriptionEnded)).toEqual([]);
        } finally {
            await f.cleanup();
            logs.mockRestore();
            clock.restore();
        }
    });
}

test("v2 update retains its hourly throttle across a reconnect", async () => {
    const clock = retryClock();
    const expired = Promise.withResolvers<void>();
    const f = fixture("update", async function* (signal, attempt) {
        yield execution("ses-hourly-throttle");
        if (attempt === 1) return;
        await expired.promise;
        yield execution("ses-hourly-throttle");
        await aborted(signal);
    });
    try {
        await flushStream();
        expect(f.check).toHaveBeenCalledTimes(1);
        expect(updateToasts()).toHaveLength(1);
        await clock.advance(125);
        expect(f.attempts()).toBe(2);
        expect(f.check).toHaveBeenCalledTimes(1);
        expect(updateToasts()).toHaveLength(0);
        expect(f.readThrottle).toHaveBeenCalledTimes(1);

        await clock.advance(hour - 125);
        expired.resolve();
        await flushStream();
        expect(f.readThrottle).toHaveBeenCalledTimes(2);
        expect(f.check).toHaveBeenCalledTimes(2);
        expect(updateToasts()).toHaveLength(1);
    } finally {
        expired.resolve();
        await f.cleanup();
        clock.restore();
    }
});
