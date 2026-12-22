/** Start on the UTC calendar date, well away from date changes and nightly jobs. */
export function hostTimeZone(now = new Date()): string {
    // Etc/GMT signs are west of UTC, the opposite of a UTC offset.
    const hoursWest = now.getUTCHours() - 12;
    return `Etc/GMT${hoursWest >= 0 ? "+" : ""}${hoursWest}`;
}

/** Use the fixture's zone if it deliberately supplies one, not the runner's TZ. */
export function withHostTimeZone<T extends NodeJS.ProcessEnv>(env: T): T & { TZ: string } {
    return { ...env, TZ: env.TZ ?? hostTimeZone() };
}

/** For tests that instantiate the host SDK in the test process. */
export function useInProcessHostTimeZone(): () => void {
    const previous = process.env.TZ;
    const previousLocalZone = new Intl.DateTimeFormat().resolvedOptions().timeZone;
    process.env.TZ = hostTimeZone();
    return () => {
        // Bun does not reset its local clock when TZ is deleted.
        process.env.TZ = previous || previousLocalZone;
        if (previous === undefined) delete process.env.TZ;
        else process.env.TZ = previous;
    };
}

if (import.meta.main) console.log(hostTimeZone());
