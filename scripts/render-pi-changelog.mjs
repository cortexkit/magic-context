#!/usr/bin/env node
/**
 * Render packages/pi-plugin/CHANGELOG.md from the curated release notes in
 * .cortexkit/release-notes/.
 *
 * Pi reads a package's changelog (package.json `pi.changelogPath`, default
 * "CHANGELOG.md") at the start of a fresh session and shows entries newer than
 * the last recorded package version under "Extension Updates". Pi prints every
 * unseen entry in full, so this file carries a short form of each release note:
 * one bullet per change (its first sentence) under the note's change sections,
 * plus a link to the full notes on GitHub.
 *
 * The format Pi parses is narrow: only a `## [x.y.z]` line starts an entry, and
 * any other `## ` line ends it, dropping the rest. So the note's `# vX.Y.Z`
 * title becomes `## [X.Y.Z]` and the emitted section headings are `### `.
 *
 * Usage: node scripts/render-pi-changelog.mjs [--notes-dir <dir>] [--out <file>] [--limit <n>] [--version <x.y.z>]
 */

import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

export const DEFAULT_LIMIT = 30;

const REPO_ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const DEFAULT_NOTES_DIR = join(REPO_ROOT, ".cortexkit", "release-notes");
const DEFAULT_OUT = join(REPO_ROOT, "packages", "pi-plugin", "CHANGELOG.md");

const SEMVER_PATTERN = "\\d+\\.\\d+\\.\\d+(?:-[0-9A-Za-z_.-]+)?(?:\\+[0-9A-Za-z_.-]+)?";
const NOTE_FILE_RE = new RegExp(`^v(${SEMVER_PATTERN})\\.md$`);
const TITLE_RE = new RegExp(`^# v?(${SEMVER_PATTERN})(?:\\s+(.*))?$`);
const SEMVER_PARTS_RE = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z_.-]+))?(?:\+([0-9A-Za-z_.-]+))?$/;
const FENCE_RE = /^\s{0,3}(`{3,}|~{3,})(.*)$/;

// Sections whose top-level bullets list what changed. Upgrading instructions,
// tested hosts, limits and "what to expect" stay in the full notes.
const CHANGE_SECTIONS = new Set([
    "Added",
    "Changed",
    "Compatibility",
    "Deprecated",
    "Fixed",
    "Fixes",
    "New",
    "Performance",
    "Removed",
    "Security",
    "What's Fixed",
    "What's New",
]);

export function releaseNoteVersion(fileName) {
    const match = NOTE_FILE_RE.exec(fileName);
    if (!match) return null;
    return match[1];
}

function parseSemver(version) {
    const match = SEMVER_PARTS_RE.exec(version);
    if (!match) {
        throw new Error(`invalid version: ${String(version)}`);
    }
    return {
        core: [
            Number.parseInt(match[1], 10),
            Number.parseInt(match[2], 10),
            Number.parseInt(match[3], 10),
        ],
        prerelease: match[4] ?? null,
        build: match[5] ?? null,
    };
}

function compareSemver(a, b) {
    const av = parseSemver(a);
    const bv = parseSemver(b);
    for (let index = 0; index < 3; index += 1) {
        if (av.core[index] !== bv.core[index]) return av.core[index] - bv.core[index];
    }
    if (av.prerelease === null && bv.prerelease === null) return 0;
    if (av.prerelease === null) return 1;
    if (bv.prerelease === null) return -1;
    const aParts = av.prerelease.split(".");
    const bParts = bv.prerelease.split(".");
    const length = Math.max(aParts.length, bParts.length);
    for (let index = 0; index < length; index += 1) {
        if (aParts[index] === undefined) return -1;
        if (bParts[index] === undefined) return 1;
        if (aParts[index] === bParts[index]) continue;
        const aNumeric = /^\d+$/.test(aParts[index]);
        const bNumeric = /^\d+$/.test(bParts[index]);
        if (aNumeric && bNumeric) return Number(aParts[index]) - Number(bParts[index]);
        if (aNumeric) return -1;
        if (bNumeric) return 1;
        return aParts[index] < bParts[index] ? -1 : 1;
    }
    return 0;
}

function compareVersionsDesc(a, b) {
    const cmp = compareSemver(a.version, b.version);
    if (cmp !== 0) return -cmp;
    return b.version.localeCompare(a.version);
}

function normalizeVersion(value) {
    const version = String(value).trim().replace(/^v/i, "");
    if (!SEMVER_PARTS_RE.test(version)) {
        throw new Error(`invalid version: ${String(value)}`);
    }
    return version;
}

export function selectReleaseNotes(notesDir, limit = DEFAULT_LIMIT, version) {
    if (!Number.isInteger(limit) || limit < 1) {
        throw new RangeError(`limit must be a positive integer, got ${String(limit)}`);
    }
    let notes = [];
    for (const fileName of readdirSync(notesDir)) {
        const noteVersion = releaseNoteVersion(fileName);
        if (noteVersion) {
            notes.push({ version: noteVersion, fileName, path: join(notesDir, fileName) });
        }
    }
    notes.sort(compareVersionsDesc);
    if (version !== undefined) {
        const current = normalizeVersion(version);
        if (!notes.some((note) => note.version === current)) {
            throw new Error(`no release note found for v${current} in ${notesDir}`);
        }
        notes = notes.filter((note) => compareVersionsDesc(note, { version: current }) >= 0);
    }
    return notes.slice(0, limit);
}

function firstSentence(text) {
    const boundary = /[.!?](?:\*\*|\*|`|_)?(?=\s|$)/g;
    let match;
    while ((match = boundary.exec(text)) !== null) {
        const before = text.slice(0, match.index);
        // Ignore periods in common abbreviations and single-letter initials.
        if (/(?:^|[\s(])(?:e\.g|i\.e|etc|vs|Mr|Mrs|Ms|Dr|St|[A-Z])$/i.test(before)) {
            continue;
        }
        return text.slice(0, match.index + match[0].length).trim();
    }
    return text.trim();
}

function changeLine(bullet) {
    const body = bullet.slice(2).trim();
    return `- ${firstSentence(body)}`;
}

export function shortenReleaseNote(text, version) {
    const lines = text.replace(/^\uFEFF/, "").split(/\r?\n/);
    const title = TITLE_RE.exec(lines[0] ?? "");
    if (!title) {
        throw new Error(`release note for v${version} has no "# v${version}" title line`);
    }
    const titleVersion = normalizeVersion(title[1]);
    if (titleVersion !== version) {
        throw new Error(
            `release note for v${version} has the title of v${titleVersion}: ${lines[0]}`,
        );
    }
    const suffix = title[2] ? ` ${title[2]}` : "";

    const groups = new Map();
    let section = null;
    let fence = null;
    for (const line of lines.slice(1)) {
        const fenceMatch = FENCE_RE.exec(line);
        const fenceInfo = fenceMatch
            ? { char: fenceMatch[1][0], length: fenceMatch[1].length, rest: fenceMatch[2].trim() }
            : null;
        if (fence !== null) {
            if (
                fenceInfo &&
                fenceInfo.char === fence.char &&
                fenceInfo.length >= fence.length &&
                fenceInfo.rest === ""
            ) {
                fence = null;
            }
            continue;
        }
        if (fenceInfo) {
            fence = fenceInfo;
            continue;
        }
        if (/^#{2,6} /.test(line)) {
            section = line.startsWith("## ") ? line.slice(3).trim() : null;
            continue;
        }
        if (!section || !CHANGE_SECTIONS.has(section)) continue;
        // Only top-level bullets: nested bullets are detail under one change.
        if (!line.startsWith("- ")) continue;
        if (!groups.has(section)) groups.set(section, []);
        groups.get(section).push(changeLine(line));
    }

    const parts = [`## [${version}]${suffix}`];
    for (const [name, items] of groups) {
        parts.push(`### ${name}\n\n${items.join("\n")}`);
    }
    parts.push(
        `[Full release notes](https://github.com/cortexkit/magic-context/releases/tag/v${version})`,
    );
    return parts.join("\n\n");
}

export function renderPiChangelog({
    notesDir = DEFAULT_NOTES_DIR,
    limit = DEFAULT_LIMIT,
    version,
} = {}) {
    const notes = selectReleaseNotes(notesDir, limit, version);
    if (notes.length === 0) {
        throw new Error(`no release notes found in ${notesDir}`);
    }
    const entries = notes.map((note) =>
        shortenReleaseNote(readFileSync(note.path, "utf8"), note.version),
    );
    return [
        "# Changelog",
        "",
        "Short release notes for @cortexkit/pi-magic-context, generated from .cortexkit/release-notes/ by scripts/render-pi-changelog.mjs. Each entry links to the full notes.",
        "",
        entries.join("\n\n"),
        "",
    ].join("\n");
}

/** Run the command line; returns the process exit code. */
export function runCli(args, options = {}) {
    let notesDir = options.notesDir ?? DEFAULT_NOTES_DIR;
    let out = options.out ?? DEFAULT_OUT;
    let limit = options.limit ?? DEFAULT_LIMIT;
    let version = options.version;

    for (let index = 0; index < args.length; index += 1) {
        const arg = args[index];
        const eq = arg.startsWith("--") ? arg.indexOf("=") : -1;
        const flag = eq === -1 ? arg : arg.slice(0, eq);
        const inlineValue = eq === -1 ? undefined : arg.slice(eq + 1);
        let value;
        if (
            flag === "--notes-dir" ||
            flag === "--out" ||
            flag === "--limit" ||
            flag === "--version"
        ) {
            value = inlineValue ?? args[(index += 1)];
            if (value === undefined) {
                console.error(`missing value for ${flag}`);
                return 2;
            }
        } else {
            console.error(
                "usage: node scripts/render-pi-changelog.mjs [--notes-dir <dir>] [--out <file>] [--limit <n>] [--version <x.y.z>]",
            );
            return 2;
        }
        if (flag === "--notes-dir") notesDir = resolve(value);
        else if (flag === "--out") out = resolve(value);
        else if (flag === "--version") {
            try {
                version = normalizeVersion(value);
            } catch {
                console.error(`--version must look like semver, got ${value}`);
                return 2;
            }
        } else {
            if (!/^\d+$/.test(value) || Number(value) < 1) {
                console.error(`--limit must be a positive integer, got ${value}`);
                return 2;
            }
            limit = Number(value);
        }
    }

    let markdown;
    let count;
    try {
        count = selectReleaseNotes(notesDir, limit, version).length;
        markdown = renderPiChangelog({ notesDir, limit, version });
    } catch (error) {
        console.error(error instanceof Error ? error.message : String(error));
        return 1;
    }
    writeFileSync(out, markdown, "utf8");
    console.log(`wrote ${out}: ${count} release note(s)`);
    return 0;
}

const invokedPath = process.argv[1] ? pathToFileURL(resolve(process.argv[1])).href : "";
if (invokedPath === import.meta.url) {
    process.exit(runCli(process.argv.slice(2)));
}
