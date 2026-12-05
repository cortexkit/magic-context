import { spyOn } from "bun:test";
import * as timers from "node:timers/promises";

export function aborted(signal: AbortSignal): Promise<void> {
    if (signal.aborted) return Promise.resolve();
    return new Promise((resolve) =>
        signal.addEventListener("abort", () => resolve(), { once: true }),
    );
}

export function flushStream() {
    return new Promise<void>((done) => setImmediate(done));
}

export function retryClock(time = 0) {
    const pending = new Map<() => void, number>();
    const delays: number[] = [];
    const now = spyOn(Date, "now").mockImplementation(() => time);
    const jitter = spyOn(Math, "random").mockReturnValue(0);
    const wait = spyOn(timers, "setTimeout").mockImplementation(
        <T>(ms = 0, value?: T, options?: { signal?: AbortSignal }): Promise<T> => {
            const signal = options?.signal;
            delays.push(ms);
            return new Promise<T>((resolve, reject) => {
                const abort = () => {
                    pending.delete(finish);
                    reject(new Error("retry aborted"));
                };
                const finish = () => {
                    pending.delete(finish);
                    signal?.removeEventListener("abort", abort);
                    resolve(value as T);
                };
                pending.set(finish, time + ms);
                signal?.addEventListener("abort", abort, { once: true });
                if (signal?.aborted) abort();
            });
        },
    );
    return {
        delays,
        elapse(ms: number) {
            time += ms;
        },
        async advance(ms: number) {
            time += ms;
            for (const [finish, at] of [...pending]) if (at <= time) finish();
            await flushStream();
        },
        restore() {
            wait.mockRestore();
            jitter.mockRestore();
            now.mockRestore();
        },
    };
}
