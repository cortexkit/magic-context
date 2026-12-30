import { describe, expect, it } from "bun:test";

import {
    byteSize,
    isAssistantTextEmptyAfterLegacyTagCleanup,
    isThinkingPart,
    peelLeadingMcTagNotation,
    prependTag,
    stripDanglingTagNotationGlobally,
    stripLegacyAssistantText,
    stripPersistedAssistantText,
    stripTagPrefix,
    stripTagSectionCharacters,
    stripWellFormedLeadingTagPrefix,
} from "./tag-content-primitives";

const SECTION = "\u00a7";

const DEGREE = "\u00b0";
const CYRILLIC_HA = "\u04a9"; // ҩ — a stray closer a model improvised in the wild

describe("dangling-open tag cleanup (§N + improvised closer, no closing §)", () => {
    it("strips §N$ — the agent opened the tag and closed with $ (would orphan '$')", () => {
        // Exact production shape: §103012$ → before this, stray-§ left "103012$".
        expect(stripPersistedAssistantText(`${SECTION}103012$ Fixed it`)).toBe("Fixed it");
    });

    it("strips §N + a non-ASCII improvised closer (§11865ҩ → '')", () => {
        expect(stripPersistedAssistantText(`${SECTION}11865${CYRILLIC_HA} done`)).toBe("done");
        expect(stripDanglingTagNotationGlobally(`mid ${SECTION}11865${CYRILLIC_HA} text`)).toBe(
            "mid  text",
        );
    });

    it("strips a dangling §N with NO closer, keeping the content after the space", () => {
        expect(stripPersistedAssistantText(`${SECTION}42 files changed`)).toBe("files changed");
    });

    it("strips a dangling leading §N$ via stripTagPrefix without orphaning", () => {
        expect(stripTagPrefix(`${SECTION}103012$ Fixed it`)).toBe("Fixed it");
    });

    it("does NOT eat a real letter following §N (only a non-word closer)", () => {
        // `i` is a word char, so it is NOT consumed as a closer.
        expect(stripDanglingTagNotationGlobally(`${SECTION}42important`)).toBe("important");
    });

    it("leaves well-formed §N§ to the pair/prefix passes (not mangled by dangling)", () => {
        expect(stripPersistedAssistantText(`${SECTION}42${SECTION} hi`)).toBe("hi");
        expect(stripTagPrefix(`${SECTION}42${SECTION} hi`)).toBe("hi");
    });

    it("preserves full decimal section references at leading and mid-text positions", () => {
        expect(
            stripPersistedAssistantText("§12.3 cites the specification; see §123.45 and §5.1."),
        ).toBe("§12.3 cites the specification; see §123.45 and §5.1.");
        expect(stripPersistedAssistantText("§123.45 begins this citation")).toBe(
            "§123.45 begins this citation",
        );

        // This pass removes only dangling tag notation. A decimal citation is
        // not a tag, so its complete leading text stays intact.
        expect(stripTagPrefix(`${SECTION}12.3 cites the specification`)).toBe(
            `${SECTION}12.3 cites the specification`,
        );
        expect(stripTagPrefix(`${SECTION}123.45 cites the specification`)).toBe(
            `${SECTION}123.45 cites the specification`,
        );
    });

    it("keeps dangling and well-formed numeric tags distinct from decimal references", () => {
        expect(stripPersistedAssistantText(`before ${SECTION}12${SECTION} after`)).toBe(
            "before  after",
        );
        expect(stripTagPrefix(`${SECTION}12${SECTION} after`)).toBe("after");

        expect(stripPersistedAssistantText(`end ${SECTION}12`)).toBe("end §12");
        expect(stripPersistedAssistantText(`${SECTION}12 before`)).toBe("before");
        expect(stripTagPrefix(`${SECTION}12 before`)).toBe("before");

        // A period without a following digit is still not part of a tag closer.
        expect(stripPersistedAssistantText(`${SECTION}12.`)).toBe("§12.");
        expect(stripTagPrefix(`${SECTION}12.`)).toBe(".");
    });

    it("does not touch bare digits (no leading §)", () => {
        expect(stripDanglingTagNotationGlobally("99 files, 2024 roadmap")).toBe(
            "99 files, 2024 roadmap",
        );
    });
});

describe("legacy and current reply cleanup", () => {
    const cases = [
        ["§ 433 BGB", "433 BGB", "§ 433 BGB"],
        ["Nach §433 BGB und §§ 5–7", "Nach  BGB und  5–7", "Nach §433 BGB und §§ 5–7"],
        ["§§ 5-7", "5-7", "§§ 5-7"],
        ["See §5 of the contract", "See  of the contract", "See §5 of the contract"],
        ["§5a", "a", "§5a"],
        ["(§5)", "(", "(§5)"],
        ["§5, §6", "", "§5, §6"],
        ["**§5**", "***", "**§5**"],
        ["§5.1", "5.1", "§5.1"],
        ["the § sign", "the  sign", "the § sign"],
        ["§42 files changed", "files changed", "files changed"],
        [" \t§42 files changed  \n", "files changed", "§42 files changed"],
        ["§42", "", "§42"],
        ["§42°", "", "§42°"],
        ["§", "", "§"],
        ["§§", "", "§§"],
        ["§5§", "", ""],
        ["§5§ §6§ word", "word", "word"],
        [" x §5§ y  ", "x  y", "x  y"],
        ['§15298">§15298§ hello', "hello", "hello"],
        ['§15298">§ hello', "hello", "hello"],
        ['§15298">§ §15298§ hello', "hello", "hello"],
        ['a §42"> b', "a  b", "a  b"],
        ['a §42">§ b', "a  b", "a  b"],
        ['a §42">§57§ b', "a  b", "a  b"],
        ["a §103012$ b", "a  b", "a  b"],
        ["a §11865ҩ b", "a  b", "a  b"],
        ["a §123.45$ b", "a 123.45$ b", "a §123.45$ b"],
        [" \tplain text\n ", "plain text", "plain text"],
    ];
    it.each(cases)("cleans %j under each rule", (raw, legacy, current) => {
        expect(stripLegacyAssistantText(raw)).toBe(legacy);
        expect(stripPersistedAssistantText(raw)).toBe(current);
        expect(isAssistantTextEmptyAfterLegacyTagCleanup(raw)).toBe(legacy === "");
        expect(stripLegacyAssistantText(raw, false)).toBe(legacy || raw);
        expect(stripPersistedAssistantText(raw, false)).toBe(current || raw);
    });

    it.each([..."$ҩ><^~={}#@\\"])("removes the improvised closer %s with all digits", (closer) => {
        const raw = `before §123${closer} after`;
        expect(stripLegacyAssistantText(raw)).toBe("before  after");
        expect(stripPersistedAssistantText(raw)).toBe("before  after");
    });
});

describe("stripTagPrefix (transform §N§ notation only)", () => {
    it("#given well-formed leading prefix #when stripTagPrefix runs #then removes it", () => {
        expect(stripTagPrefix(`${SECTION}42${SECTION} Hello`)).toBe("Hello");
    });

    it("#given malformed xml hybrid prefix #when stripTagPrefix runs #then removes it", () => {
        expect(stripTagPrefix(`${SECTION}15298">${SECTION}15298${SECTION} hello`)).toBe("hello");
    });

    it("#given accumulated bare digit residue #when stripTagPrefix runs #then preserves digits", () => {
        expect(stripTagPrefix(`2030  2030  2030${DEGREE} Run clippy`)).toBe(
            `2030  2030  2030${DEGREE} Run clippy`,
        );
    });

    it("#given legitimate leading numbers #when stripTagPrefix runs #then preserves them", () => {
        expect(stripTagPrefix("99 files are located in folder zzz")).toBe(
            "99 files are located in folder zzz",
        );

        expect(stripTagPrefix("6 8 9 tasks from todo list completed")).toBe(
            "6 8 9 tasks from todo list completed",
        );

        expect(stripTagPrefix("1. do this now, 2. do that next")).toBe(
            "1. do this now, 2. do that next",
        );

        expect(stripTagPrefix("2024 roadmap")).toBe("2024 roadmap");
    });

    it("#given mid-text tag after bare digits #when stripTagPrefix runs #then leaves mid-text tag", () => {
        expect(stripTagPrefix(`2030  ${SECTION}42${SECTION} Hello`)).toBe(
            `2030  ${SECTION}42${SECTION} Hello`,
        );
    });
});

describe("stripPersistedAssistantText (persistence boundary)", () => {
    it("#given leading well-formed prefixes #when strip runs #then removes pairs cleanly", () => {
        expect(
            stripPersistedAssistantText(`${SECTION}2030${SECTION} ${SECTION}2030${SECTION} Run`),
        ).toBe("Run");
    });

    it("#given mid-text cargo-cult pair #when strip runs #then removes whole pair", () => {
        expect(
            stripPersistedAssistantText(`Looking at ${SECTION}40827${SECTION} the result is X`),
        ).toBe("Looking at  the result is X");
    });

    it("#given tag after bare digits #when strip runs #then removes mid-text pair only", () => {
        expect(stripPersistedAssistantText(`2030  ${SECTION}42${SECTION} Hello`)).toBe(
            "2030   Hello",
        );
    });

    it("#given malformed hybrid mid-text #when strip runs #then removes hybrid", () => {
        expect(stripPersistedAssistantText(`Hello ${SECTION}40827">Oracle confirmed`)).toBe(
            "Hello Oracle confirmed",
        );
    });

    it("#given bare digit residue without ? #when strip runs #then leaves digits", () => {
        expect(stripPersistedAssistantText(`2030  2030  2030${DEGREE} Run clippy`)).toBe(
            `2030  2030  2030${DEGREE} Run clippy`,
        );

        expect(stripPersistedAssistantText("99  Actually executing now. Running fmt:")).toBe(
            "99  Actually executing now. Running fmt:",
        );
    });
});

describe("stripWellFormedLeadingTagPrefix", () => {
    it("#given leading ?N? prefix #when stripWellFormedLeadingTagPrefix runs #then removes it", () => {
        expect(stripWellFormedLeadingTagPrefix(`${SECTION}42${SECTION} Hello`)).toBe("Hello");
    });
});

describe("stripTagSectionCharacters", () => {
    it("#given ? characters #when stripTagSectionCharacters runs #then removes them", () => {
        expect(stripTagSectionCharacters(`${SECTION}42${SECTION}`)).toBe("42");
    });
});

describe("prependTag", () => {
    it("#given bare digit residue #when prependTag runs #then does not strip digits", () => {
        expect(prependTag(7, `2030  2030  2030${DEGREE} Run clippy`)).toBe(
            `${SECTION}7${SECTION} 2030  2030  2030${DEGREE} Run clippy`,
        );
    });

    it("#given existing well-formed prefix #when prependTag runs #then replaces with new tag", () => {
        expect(prependTag(9, `${SECTION}3${SECTION} Hello`)).toBe(`${SECTION}9${SECTION} Hello`);
    });

    it("#given malformed xml hybrid prefix #when prependTag runs #then strips before prepending", () => {
        expect(prependTag(11, `${SECTION}15298">${SECTION}15298${SECTION} hello`)).toBe(
            `${SECTION}11${SECTION} hello`,
        );
    });

    it("#given legitimate numbers #when prependTag runs #then preserves them", () => {
        expect(prependTag(5, "99 files are located")).toBe(
            `${SECTION}5${SECTION} 99 files are located`,
        );
    });
});

describe("peelLeadingMcTagNotation", () => {
    it("#given leading tag prefix #when peel runs #then splits prefix and body", () => {
        expect(peelLeadingMcTagNotation(`${SECTION}3${SECTION} hello`)).toEqual({
            tagPrefix: `${SECTION}3${SECTION} `,

            body: "hello",
        });
    });

    it("#given malformed leading prefix #when peel runs #then splits raw prefix before strip", () => {
        expect(peelLeadingMcTagNotation(`${SECTION}9">${SECTION}9${SECTION} body`)).toEqual({
            tagPrefix: `${SECTION}9">${SECTION}9${SECTION} `,

            body: "body",
        });
    });
});

describe("stripPersistedAssistantText edge cases", () => {
    it("keeps tag-only and model-authored blank bytes when empty content is unsafe", () => {
        for (const value of ["§58§", " §58§ \n", "§12§ §14§", "§42$", "§§", " \n\t ", ""]) {
            expect(stripPersistedAssistantText(value, false)).toBe(value);
        }
        expect(stripPersistedAssistantText("§12§ Done", false)).toBe("Done");
        expect(stripPersistedAssistantText("§58§", true)).toBe("");
    });

    it("#given malformed prefix with trailing space #when strip runs #then trims result", () => {
        expect(stripPersistedAssistantText(`${SECTION}15298">§15298§ `)).toBe("");
    });

    it("#given tag-only text with trailing space #when strip runs #then returns empty", () => {
        expect(stripPersistedAssistantText(`${SECTION}42${SECTION} `)).toBe("");
    });

    it("#given whitespace-only after strip #when strip runs #then trims to empty", () => {
        expect(stripPersistedAssistantText(`   `)).toBe("");
    });
});

describe("byteSize", () => {
    it("#given ascii string #when byteSize runs #then returns byte length", () => {
        expect(byteSize("hello")).toBe(5);
    });

    it("#given empty string #when byteSize runs #then returns 0", () => {
        expect(byteSize("")).toBe(0);
    });

    it("#given multibyte string #when byteSize runs #then returns encoded byte length", () => {
        expect(byteSize("§42§")).toBe(6);
    });
});

describe("isThinkingPart", () => {
    it("#given thinking part #when isThinkingPart runs #then returns true", () => {
        expect(isThinkingPart({ type: "thinking", thinking: "..." })).toBe(true);
    });

    it("#given reasoning part #when isThinkingPart runs #then returns true", () => {
        expect(isThinkingPart({ type: "reasoning", reasoning: "..." })).toBe(true);
    });

    it("#given text part #when isThinkingPart runs #then returns false", () => {
        expect(isThinkingPart({ type: "text", text: "hello" })).toBe(false);
    });

    it("#given null #when isThinkingPart runs #then returns false", () => {
        expect(isThinkingPart(null)).toBe(false);
    });

    it("#given primitive #when isThinkingPart runs #then returns false", () => {
        expect(isThinkingPart("string")).toBe(false);
    });
});

it("correct leading self-tag round-trips byte-identically through OpenCode storage and replay", () => {
    const reply = "§12§ Reading both files in parallel.\n\nThe next step follows.";
    expect(prependTag(12, stripPersistedAssistantText(reply))).toBe(reply);
});
