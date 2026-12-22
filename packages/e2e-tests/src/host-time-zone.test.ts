import { expect, test } from "bun:test";
import { hostTimeZone, useInProcessHostTimeZone, withHostTimeZone } from "./host-time-zone";

test("the host zone starts at local noon on the UTC date for every UTC hour", () => {
    for (let hour = 0; hour < 24; hour++) {
        const now = new Date(Date.UTC(2026, 11, 31, hour, 59, 59));
        const format = new Intl.DateTimeFormat("en-CA", {
            timeZone: hostTimeZone(now),
            year: "numeric",
            month: "2-digit",
            day: "2-digit",
            hour: "2-digit",
            minute: "2-digit",
            hourCycle: "h23",
        });
        const parts = Object.fromEntries(format.formatToParts(now).map(({ type, value }) => [type, value]));
        expect(parts).toMatchObject({ year: "2026", month: "12", day: "31", hour: "12", minute: "59" });
    }
});

test("an explicit fixture timezone takes precedence", () => {
    expect(withHostTimeZone({ TZ: "Europe/Madrid" }).TZ).toBe("Europe/Madrid");
    expect(withHostTimeZone({}).TZ).toMatch(/^Etc\/GMT[+-]\d+$/);
});

test("an in-process host restores the runner's timezone", () => {
    const previousTZ = process.env.TZ;
    const date = new Date("2026-07-12T12:00:00Z");
    const previousOffset = date.getTimezoneOffset();
    const restore = useInProcessHostTimeZone();
    try {
        expect(process.env.TZ).toMatch(/^Etc\/GMT[+-]\d+$/);
    } finally {
        restore();
    }
    expect(process.env.TZ).toBe(previousTZ);
    expect(date.getTimezoneOffset()).toBe(previousOffset);
});
