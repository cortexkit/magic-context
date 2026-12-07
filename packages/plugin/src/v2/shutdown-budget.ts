export const SHUTDOWN_WAIT_MS = 5000;

export function shutdownTurn(): Promise<false> {
    return new Promise((resolve) => setImmediate(resolve, false));
}
