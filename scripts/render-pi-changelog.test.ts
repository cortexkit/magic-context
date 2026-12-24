import { describe, expect, it } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
    DEFAULT_LIMIT,
    releaseNoteVersion,
    renderPiChangelog,
    runCli,
    selectReleaseNotes,
    shortenReleaseNote,
} from "./render-pi-changelog.mjs";

const REPO_ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const NOTES_DIR = join(REPO_ROOT, ".cortexkit", "release-notes");

type PiEntry = { major: number; minor: number; patch: number; content: string };

// Copy of Pi's parseChangelog (packages/coding-agent dist/utils/changelog.js):
// only a `## ` line with a version heading starts an entry; any other `## `
// line ends the current entry and drops the rest of it.
function parsePiChangelog(markdown: string): PiEntry[] {
    const entries: PiEntry[] = [];
    let version: { major: number; minor: number; patch: number } | null = null;
    let lines: string[] = [];
    const flush = () => {
        if (version && lines.length > 0) {
            entries.push({ ...version, content: lines.join("\n").trim() });
        }
    };
    for (const line of markdown.split("\n")) {
        if (line.startsWith("## ")) {
            flush();
            const match = line.match(/##\s+\[?(\d+)\.(\d+)\.(\d+)\]?/);
            if (match) {
                version = {
                    major: Number.parseInt(match[1], 10),
                    minor: Number.parseInt(match[2], 10),
                    patch: Number.parseInt(match[3], 10),
                };
                lines = [line];
            } else {
                version = null;
                lines = [];
            }
        } else if (version) {
            lines.push(line);
        }
    }
    flush();
    return entries;
}

function withNotesDir(files: Record<string, string>, fn: (dir: string) => void): void {
    const dir = mkdtempSync(join(tmpdir(), "render-pi-changelog-"));
    try {
        for (const [name, content] of Object.entries(files)) {
            writeFileSync(join(dir, name), content, "utf8");
        }
        fn(dir);
    } finally {
        rmSync(dir, { recursive: true, force: true });
    }
}

const note = (version: string, body: string) => `# v${version}\n\n${body}\n`;

describe("releaseNoteVersion", () => {
    it("accepts release and prerelease tags only", () => {
        expect(releaseNoteVersion("v0.49.157.md")).toBe("0.49.157");
        expect(releaseNoteVersion("v0.50.0-rc.1.md")).toBe("0.50.0-rc.1");
        expect(releaseNoteVersion("v0.50.0+build.5.md")).toBe("0.50.0+build.5");
        expect(releaseNoteVersion("v0.34.0-output-reserve.md")).toBe("0.34.0-output-reserve");
        expect(releaseNoteVersion("dashboard-v0.11.1.md")).toBeNull();
        expect(releaseNoteVersion("README.md")).toBeNull();
    });
});

describe("selectReleaseNotes", () => {
    it("orders by version number, not by string, and drops dashboard notes", () => {
        withNotesDir(
            {
                "v0.9.0.md": note("0.9.0", "Old"),
                "v0.10.0.md": note("0.10.0", "Ten"),
                "v0.11.0.md": note("0.11.0", "Eleven"),
                "dashboard-v0.12.0.md": note("0.12.0", "Dashboard"),
            },
            (dir) => {
                expect(selectReleaseNotes(dir).map((entry) => entry.version)).toEqual([
                    "0.11.0",
                    "0.10.0",
                    "0.9.0",
                ]);
                expect(selectReleaseNotes(dir, 2).map((entry) => entry.version)).toEqual([
                    "0.11.0",
                    "0.10.0",
                ]);
            },
        );
    });

    it("defaults to the newest 30 releases", () => {
        expect(DEFAULT_LIMIT).toBe(30);
        const files: Record<string, string> = {};
        for (let patch = 0; patch < 40; patch += 1) {
            const version = `0.49.${patch}`;
            files[`v${version}.md`] = note(version, `Notes for ${version}`);
        }
        withNotesDir(files, (dir) => {
            const selected = selectReleaseNotes(dir);
            expect(selected).toHaveLength(DEFAULT_LIMIT);
            expect(selected[0].version).toBe("0.49.39");
            expect(selected.at(-1)?.version).toBe("0.49.10");
        });
    });
    it("orders prereleases below their release and by semver precedence", () => {
        withNotesDir(
            {
                "v0.50.0.md": note("0.50.0", "Stable"),
                "v0.50.0-rc.2.md": note("0.50.0-rc.2", "Second candidate"),
                "v0.50.0-rc.1.md": note("0.50.0-rc.1", "First candidate"),
                "v0.50.0-beta.1.md": note("0.50.0-beta.1", "Beta"),
                "v0.49.9.md": note("0.49.9", "Older stable"),
            },
            (dir) => {
                expect(selectReleaseNotes(dir).map((entry) => entry.version)).toEqual([
                    "0.50.0",
                    "0.50.0-rc.2",
                    "0.50.0-rc.1",
                    "0.50.0-beta.1",
                    "0.49.9",
                ]);
                expect(
                    selectReleaseNotes(dir, 10, "v0.50.0-rc.1").map((entry) => entry.version),
                ).toEqual(["0.50.0-rc.1", "0.50.0-beta.1", "0.49.9"]);
            },
        );
    });
});

describe("shortenReleaseNote", () => {
    it("keeps one line per change from the change sections, with a link to the full notes", () => {
        const source = [
            "# v0.49.157",
            "",
            "This release fixes two things.",
            "",
            "## Upgrading",
            "",
            "- Run `npx @cortexkit/magic-context@latest doctor`.",
            "",
            "## Fixed",
            "",
            "- **A bug:** something was wrong. The details are long and stay in the full notes.",
            "- **A second bug.** Another long description.",
            "- A plain change line.",
            "  - nested detail that must not become its own line",
            "",
            "### Detail heading",
            "",
            "- not under a top-level section",
            "",
            "## What to expect after the update",
            "",
            "- **This consequence** stays in the full notes.",
            "",
            "## Added",
            "",
            "- **A feature:** with details.",
            "",
            "## Tested hosts",
            "",
            "- Pi 1.11.0.",
            "",
        ].join("\n");

        const shortened = shortenReleaseNote(source, "0.49.157");
        expect(shortened).toBe(
            [
                "## [0.49.157]",
                "",
                "### Fixed",
                "",
                "- **A bug:** something was wrong.",
                "- **A second bug.**",
                "- A plain change line.",
                "",
                "### Added",
                "",
                "- **A feature:** with details.",
                "",
                "[Full release notes](https://github.com/cortexkit/magic-context/releases/tag/v0.49.157)",
            ].join("\n"),
        );

        expect(shortened.length).toBeLessThan(source.length);

        const entries = parsePiChangelog(shortened);
        expect(entries).toHaveLength(1);
        expect(entries[0].content).toContain("- A plain change line.");
    });

    it("does not read bullets or headings inside code fences", () => {
        const source = [
            "# v0.49.157",
            "",
            "## Fixed",
            "",
            "- **Real change**",
            "",
            "```md",
            "## Not a section",
            "- **Not a change**",
            "```",
            "",
        ].join("\n");
        const shortened = shortenReleaseNote(source, "0.49.157");
        expect(shortened).toContain("- **Real change**");
        expect(shortened).not.toContain("Not a change");
        expect(shortened).not.toContain("Not a section");
    });

    it("keeps a label-style bold prefix and its first sentence", () => {
        const source = [
            "# v0.49.153",
            "",
            "Intro.",
            "",
            "## Fixed",
            "",
            "- **Dreamer:** If the primary model lacks a provider, the task skips the run instead of silently switching models. (#1156, thanks @TreedsSlop)",
            "- **OpenCode:** `doctor --issue` could show an old log when both versions were installed. It now checks both logs. (#1154, thanks @TreedsSlop)",
            "- **Config:** Works for tools (e.g. Pi) and others. More detail stays out.",
        ].join("\n");
        const shortened = shortenReleaseNote(source, "0.49.153");
        expect(shortened).toContain(
            "- **Dreamer:** If the primary model lacks a provider, the task skips the run instead of silently switching models.",
        );
        expect(shortened).toContain(
            "- **OpenCode:** `doctor --issue` could show an old log when both versions were installed.",
        );
        expect(shortened).toContain("- **Config:** Works for tools (e.g. Pi) and others.");
        expect(shortened).not.toContain("More detail stays out");
    });

    it("does not close a longer code fence with a shorter fence inside it", () => {
        const source = [
            "# v0.49.157",
            "",
            "## Fixed",
            "",
            "- **Real fix:** details.",
            "",
            "````md",
            "```md",
            "## Fake section",
            "- **Fake fix**",
            "```",
            "````",
            "",
            "- **After fence:** details.",
        ].join("\n");
        const shortened = shortenReleaseNote(source, "0.49.157");
        expect(shortened).toContain("- **Real fix:** details.");
        expect(shortened).toContain("- **After fence:** details.");
        expect(shortened).not.toContain("Fake");
    });

    it("keeps a trailing title after the version heading", () => {
        const shortened = shortenReleaseNote(
            "# v0.23.0 — Self-managing context\n\n## Fixed\n\n- **Change:** body.\n",
            "0.23.0",
        );
        expect(shortened.startsWith("## [0.23.0] — Self-managing context\n")).toBe(true);
        expect(parsePiChangelog(shortened)).toMatchObject([{ major: 0, minor: 23, patch: 0 }]);
    });

    it("keeps a prerelease title and links to its tag", () => {
        const shortened = shortenReleaseNote(
            "# v0.50.0-rc.1\n\n## Fixed\n\n- **Change:** body.\n",
            "0.50.0-rc.1",
        );
        expect(shortened.startsWith("## [0.50.0-rc.1]\n")).toBe(true);
        expect(shortened).toContain(
            "[Full release notes](https://github.com/cortexkit/magic-context/releases/tag/v0.50.0-rc.1)",
        );
    });

    it("rejects a note whose first line is not its version title", () => {
        expect(() => shortenReleaseNote("## v0.50.0\n\nBody.\n", "0.50.0")).toThrow(/v0\.50\.0/);
        expect(() => shortenReleaseNote("Body without a title\n", "0.50.0")).toThrow(/v0\.50\.0/);
    });
});

describe("renderPiChangelog", () => {
    it("writes every selected version, newest first, through Pi's parser", () => {
        withNotesDir(
            {
                "v0.10.0.md": note(
                    "0.10.0",
                    "Intro.\n\n## Fixed\n\n- **Ten fix:** body ten.\n\n## Known limits\n\n- **A limit**.",
                ),
                "v0.11.0.md": note("0.11.0", "Intro.\n\n## Fixed\n\n- **Eleven fix:** body eleven."),
            },
            (dir) => {
                const markdown = renderPiChangelog({ notesDir: dir });
                const entries = parsePiChangelog(markdown);
                expect(
                    entries.map((entry) => `${entry.major}.${entry.minor}.${entry.patch}`),
                ).toEqual(["0.11.0", "0.10.0"]);
                expect(entries[0].content).toContain("- **Eleven fix:** body eleven.");
                expect(entries[0].content).toContain(
                    "[Full release notes](https://github.com/cortexkit/magic-context/releases/tag/v0.11.0)",
                );
                expect(entries[1].content).toContain("- **Ten fix:** body ten.");
                expect(entries[1].content).not.toContain("A limit");
            },
        );
    });

    it("only includes notes up to the release being cut when a version is given", () => {
        withNotesDir(
            {
                "v0.12.0.md": note("0.12.0", "## Fixed\n\n- **Twelve:** body."),
                "v0.11.0.md": note("0.11.0", "## Fixed\n\n- **Eleven:** body."),
                "v0.10.0.md": note("0.10.0", "## Fixed\n\n- **Ten:** body."),
            },
            (dir) => {
                const entries = parsePiChangelog(
                    renderPiChangelog({ notesDir: dir, version: "v0.11.0" }),
                );
                expect(
                    entries.map((entry) => `${entry.major}.${entry.minor}.${entry.patch}`),
                ).toEqual(["0.11.0", "0.10.0"]);
                expect(() =>
                    renderPiChangelog({ notesDir: dir, version: "0.13.0" }),
                ).toThrow(/no release note found for v0\.13\.0/);
            },
        );
    });

    it("renders a prerelease note with its full version in the link", () => {
        withNotesDir(
            {
                "v0.50.0-rc.1.md": note("0.50.0-rc.1", "## Fixed\n\n- **RC:** body."),
                "v0.49.9.md": note("0.49.9", "## Fixed\n\n- **Stable:** body."),
            },
            (dir) => {
                const markdown = renderPiChangelog({ notesDir: dir });
                expect(markdown).toContain("## [0.50.0-rc.1]");
                expect(markdown).toContain(
                    "[Full release notes](https://github.com/cortexkit/magic-context/releases/tag/v0.50.0-rc.1)",
                );
                const entries = parsePiChangelog(markdown);
                expect(
                    entries.map((entry) => `${entry.major}.${entry.minor}.${entry.patch}`),
                ).toEqual(["0.50.0", "0.49.9"]);
            },
        );
    });

    it("renders the repository's newest 30 release notes as short entries", () => {
        const markdown = renderPiChangelog({ notesDir: NOTES_DIR });
        const entries = parsePiChangelog(markdown);
        expect(entries).toHaveLength(DEFAULT_LIMIT);
        const selected = selectReleaseNotes(NOTES_DIR);
        for (let index = 0; index < entries.length; index += 1) {
            const entry = entries[index];
            const selectedVersion = selected[index].version;
            const coreVersion = selectedVersion.split(/[-+]/, 1)[0];
            expect(`${entry.major}.${entry.minor}.${entry.patch}`).toBe(coreVersion);
            expect(entry.content).toContain("### ");
            expect(entry.content).toContain("\n- ");
            expect(entry.content).toContain(
                `[Full release notes](https://github.com/cortexkit/magic-context/releases/tag/v${selectedVersion})`,
            );
        }
    });
});

describe("runCli", () => {
    it("writes the rendered changelog to the requested path", () => {
        withNotesDir(
            {
                "v0.11.0.md": note("0.11.0", "## Fixed\n\n- **Eleven:** body."),
                "v0.10.0.md": note("0.10.0", "## Fixed\n\n- **Ten:** body."),
            },
            (dir) => {
                const out = join(dir, "CHANGELOG.md");
                const status = runCli(["--notes-dir", dir, "--out", out, "--limit", "2"]);
                expect(status).toBe(0);
                expect(readFileSync(out, "utf8")).toBe(
                    renderPiChangelog({ notesDir: dir, limit: 2 }),
                );
            },
        );
    });

    it("fails with a non-zero exit code when a selected note is malformed", () => {
        withNotesDir({ "v0.50.0.md": "## v0.50.0\n\nNo title line.\n" }, (dir) => {
            const out = join(dir, "CHANGELOG.md");
            expect(runCli(["--notes-dir", dir, "--out", out])).toBe(1);
        });
    });

    it("accepts a prerelease version for the release being cut", () => {
        withNotesDir(
            {
                "v0.50.0.md": note("0.50.0", "## Fixed\n\n- **Stable:** body."),
                "v0.50.0-rc.1.md": note("0.50.0-rc.1", "## Fixed\n\n- **RC:** body."),
                "v0.11.0.md": note("0.11.0", "## Fixed\n\n- **Eleven:** body."),
            },
            (dir) => {
                const out = join(dir, "CHANGELOG.md");
                expect(
                    runCli(["--notes-dir", dir, "--out", out, "--version", "v0.50.0-rc.1"]),
                ).toBe(0);
                const markdown = readFileSync(out, "utf8");
                expect(markdown).toContain("## [0.50.0-rc.1]");
                expect(markdown).not.toContain("## [0.50.0]");
            },
        );
    });

    it("fails when the release being cut has no release note", () => {
        withNotesDir({ "v0.11.0.md": note("0.11.0", "## Fixed\n\n- **Eleven:** body.") }, (dir) => {
            const out = join(dir, "CHANGELOG.md");
            expect(runCli(["--notes-dir", dir, "--out", out, "--version", "v0.12.0"])).toBe(1);
        });
    });

    it("rejects an invalid limit or version", () => {
        expect(runCli(["--limit", "0"])).toBe(2);
        expect(runCli(["--limit", "nope"])).toBe(2);
        expect(runCli(["--version", "latest"])).toBe(2);
        expect(runCli(["--bogus"])).toBe(2);
    });

});

describe("pi-plugin package", () => {
    it("lists CHANGELOG.md in the published files", () => {
        const pkg = JSON.parse(
            readFileSync(join(REPO_ROOT, "packages", "pi-plugin", "package.json"), "utf8"),
        ) as { files?: string[] };
        expect(pkg.files).toContain("CHANGELOG.md");
    });

    it("generates the changelog in publish-npm-pi before npm publish", () => {
        const workflow = readFileSync(
            join(REPO_ROOT, ".github", "workflows", "release.yml"),
            "utf8",
        );
        const start = workflow.indexOf("  publish-npm-pi:");
        const end = workflow.indexOf("\n  publish-npm-cli:", start);
        expect(start).toBeGreaterThan(-1);
        expect(end).toBeGreaterThan(start);
        const job = workflow.slice(start, end);
        const generate = job.indexOf("node scripts/render-pi-changelog.mjs");
        const publish = job.indexOf("npm publish");
        expect(generate).toBeGreaterThan(-1);
        expect(publish).toBeGreaterThan(generate);
        expect(job.slice(generate, publish)).toContain('--version "${GITHUB_REF_NAME}"');
    });

    it("verifies the changelog for the tag in the test job every publish job waits on", () => {
        const workflow = readFileSync(
            join(REPO_ROOT, ".github", "workflows", "release.yml"),
            "utf8",
        );
        const start = workflow.indexOf("\n  test:\n");
        const end = workflow.indexOf("\n  test-pi:", start);
        expect(start).toBeGreaterThan(-1);
        expect(end).toBeGreaterThan(start);
        const job = workflow.slice(start, end);
        expect(job).toContain("node scripts/render-pi-changelog.mjs");
        expect(job).toContain('--version "${GITHUB_REF_NAME}"');
    });
});
