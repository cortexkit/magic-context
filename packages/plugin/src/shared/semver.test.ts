import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import {
    compareReleaseNumbers,
    compareVersions,
    isFullVersion,
    isStrictVersion,
    prereleaseParts,
} from "./semver";

describe("full versions", () => {
    test.each(["1.2.3", "1.2.3-beta.1", "1.2.3+build", "1.2.3-a+b"])("%p is one", (text) => {
        expect(isFullVersion(text)).toBe(true);
        expect(isStrictVersion(text)).toBe(true);
    });

    test.each([
        "v1.2.3",
        "1.2",
        "1.2.3-",
        "1.2.3-a_b",
        "1.2.3+a+b",
        " 1.2.3",
        "1.2.3 ",
        "1.2.3\n",
        "latest",
        "",
    ])("%p is not one", (text) => {
        expect(isFullVersion(text)).toBe(false);
        expect(isStrictVersion(text)).toBe(false);
    });

    test.each([
        "01.2.3",
        "1.2.3-..",
        "1.2.3-01",
        `1.2.3-${"a".repeat(300)}`,
    ])("%p has the shape, but semver refuses it", (text) => {
        expect(isFullVersion(text)).toBe(true);
        expect(isStrictVersion(text)).toBe(false);
    });
});

describe("the simple comparison", () => {
    test.each([
        ["1.2.10", "1.2.3", 1],
        ["1.2.3", "1.10.0", -1],
        ["2.0.0", "1.99.99", 1],
        ["1.0.0", "1.0.0", 0],
        ["1.0.0-beta.1", "1.0.0", 0],
        ["1.0.0+a", "1.0.0-b", 0],
        ["01.2.3", "1.2.3", 0],
        ["banana", "1.0.0", null],
        ["1.0.0", "1.0", null],
    ] as const)("%p against %p gives %p", (a, b, order) => {
        expect(compareReleaseNumbers(a, b)).toBe(order);
    });
});

describe("the full semver order", () => {
    // The example of semver.org, with the versions this project uses around it.
    const ascending = [
        "0.49.158",
        "0.50.0-beta.1",
        "0.50.0-beta.2",
        "0.50.0-beta.10",
        "0.50.0-rc.1",
        "0.50.0",
        "1.0.0-1",
        "1.0.0-2",
        "1.0.0-10",
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
        "1.2.10",
        "1.10.0",
        "9007199254740993.0.0",
        "9007199254740994.0.0",
    ];

    test("orders every pair of an ascending list", () => {
        for (const [i, a] of ascending.entries()) {
            for (const [j, b] of ascending.entries()) {
                expect(`${a} ${b} ${compareVersions(a, b)}`).toBe(`${a} ${b} ${Math.sign(i - j)}`);
            }
        }
    });

    test("ignores build parts", () => {
        expect(compareVersions("1.0.0+a", "1.0.0+b")).toBe(0);
        expect(compareVersions("1.0.0-beta.1+z", "1.0.0-beta.1")).toBe(0);
    });

    test("gives null when semver refuses one of the texts", () => {
        expect(compareVersions("latest", "1.0.0")).toBeNull();
        expect(compareVersions("1.0.0", "01.0.0")).toBeNull();
    });
});

test("pre-release parts leave out the build part", () => {
    expect(prereleaseParts("1.0.0-beta.1+x-y")).toEqual(["beta", "1"]);
    expect(prereleaseParts("1.0.0+build-beta")).toEqual([]);
    expect(prereleaseParts("banana")).toEqual([]);
});

test("the module imports nothing, so no caller can get into an import cycle", () => {
    expect(readFileSync(join(import.meta.dir, "semver.ts"), "utf8")).not.toMatch(/^import/m);
});
