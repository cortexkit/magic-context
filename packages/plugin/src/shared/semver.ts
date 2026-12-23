/**
 * Version texts and their order.
 *
 * This module imports nothing, so the plugin entry, `doctor` and the OpenCode 2
 * code can all use it without pulling in other plugin modules or risking an
 * import cycle at startup.
 */

const FULL_VERSION = /^(\d+)\.(\d+)\.(\d+)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/;

const NUMBER = "(?:0|[1-9]\\d*)";
const PRERELEASE_PART = `(?:${NUMBER}|\\d*[A-Za-z-][0-9A-Za-z-]*)`;
const STRICT_VERSION = new RegExp(
    `^(${NUMBER})\\.(${NUMBER})\\.(${NUMBER})` +
        `(?:-(${PRERELEASE_PART}(?:\\.${PRERELEASE_PART})*))?` +
        "(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$",
);
/** npm refuses longer versions. */
const MAX_VERSION_LENGTH = 256;

/** Whether a text has the shape `1.2.3`, with an optional pre-release and build part. */
export function isFullVersion(text: string): boolean {
    return FULL_VERSION.test(text);
}

/**
 * Compare only the three numbers of two versions; pre-release and build parts
 * are ignored, so `1.0.0-beta.1` equals `1.0.0`. Null when one of the texts is
 * not a full version.
 */
export function compareReleaseNumbers(a: string, b: string): number | null {
    const left = FULL_VERSION.exec(a);
    const right = FULL_VERSION.exec(b);
    if (!left || !right) return null;
    for (let part = 1; part <= 3; part++) {
        const difference = Number(left[part]) - Number(right[part]);
        if (difference !== 0) return Math.sign(difference);
    }
    return 0;
}

interface StrictVersion {
    numbers: string[];
    prerelease: string[];
}

function parseStrictVersion(text: string): StrictVersion | null {
    if (text.length > MAX_VERSION_LENGTH) return null;
    const match = STRICT_VERSION.exec(text);
    if (!match) return null;
    return {
        numbers: [match[1] ?? "", match[2] ?? "", match[3] ?? ""],
        prerelease: match[4]?.split(".") ?? [],
    };
}

/** Whether semver itself accepts the text. `01.2.3` and `1.2.3-..` are refused. */
export function isStrictVersion(text: string): boolean {
    return parseStrictVersion(text) !== null;
}

/** The dot-separated pre-release parts: `["beta", "1"]` for `1.0.0-beta.1`, else empty. */
export function prereleaseParts(version: string): string[] {
    return parseStrictVersion(version)?.prerelease ?? [];
}

function compareTexts(a: string, b: string): number {
    if (a === b) return 0;
    return a < b ? -1 : 1;
}

/** Compare digit strings without leading zeros. Safe for numbers of any size. */
function compareDigits(a: string, b: string): number {
    return Math.sign(a.length - b.length) || compareTexts(a, b);
}

function comparePrereleasePart(a: string, b: string): number {
    const aIsNumber = /^\d+$/.test(a);
    const bIsNumber = /^\d+$/.test(b);
    if (aIsNumber && bIsNumber) return compareDigits(a, b);
    if (aIsNumber !== bIsNumber) return aIsNumber ? -1 : 1;
    return compareTexts(a, b);
}

/**
 * Compare two versions by the full semver order, in which `0.50.0-beta.1` is
 * older than `0.50.0-beta.2`, and that is older than `0.50.0`. Build parts do
 * not count. Null when semver refuses one of the texts.
 */
export function compareVersions(a: string, b: string): number | null {
    const left = parseStrictVersion(a);
    const right = parseStrictVersion(b);
    if (!left || !right) return null;
    for (const [index, number] of left.numbers.entries()) {
        const order = compareDigits(number, right.numbers[index] ?? "");
        if (order !== 0) return order;
    }
    if (left.prerelease.length === 0 || right.prerelease.length === 0) {
        // A release is newer than its own pre-releases.
        return Math.sign(right.prerelease.length - left.prerelease.length);
    }
    for (const [index, part] of left.prerelease.entries()) {
        const other = right.prerelease[index];
        if (other === undefined) return 1;
        const order = comparePrereleasePart(part, other);
        if (order !== 0) return order;
    }
    return left.prerelease.length < right.prerelease.length ? -1 : 0;
}
