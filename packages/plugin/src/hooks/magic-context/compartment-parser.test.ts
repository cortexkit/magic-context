import { describe, expect, it, spyOn } from "bun:test";
import * as logger from "../../shared/logger";
import { parseCompartmentOutput } from "./compartment-parser";
import { selectHistorianFactsForPublication } from "./compartment-runner-validation";

describe("parseCompartmentOutput — v2 5-category facts", () => {
    it("logs every unknown category block and counts rejected facts", () => {
        const logged = spyOn(logger, "log").mockImplementation(() => {});
        // Another file can module-mock the logger. Bun then reuses that mock
        // for spyOn, including calls made before this test installed its spy.
        logged.mockClear();
        try {
            const parsed = parseCompartmentOutput(`<output><facts>
<PROJECT_RULES>\n* Keep valid fact.\n</PROJECT_RULES>
<PROJECT_RULS>\n* Lost one\n* Lost two\n</PROJECT_RULS>
<USER_DIRECTIVES>\n* Legacy fact\n</USER_DIRECTIVES>
<project-ruls>\n* Lowercase typo\n</project-ruls>
</facts></output>`);
            expect(parsed.facts).toHaveLength(1);
            expect(parsed.droppedFactBlocks).toBe(3);
            expect(parsed.droppedFacts).toBe(4);
            expect(logged.mock.calls.map(([message]) => message)).toEqual([
                "[historian] Dropped <facts> category PROJECT_RULS (2 facts)",
                "[historian] Dropped <facts> category USER_DIRECTIVES (1 facts)",
                "[historian] Dropped <facts> category project-ruls (1 facts)",
            ]);
        } finally {
            logged.mockRestore();
        }
    });
    it("logs only fallback tags containing facts", () => {
        const logged = spyOn(logger, "log").mockImplementation(() => {});
        logged.mockClear();
        try {
            const parsed = parseCompartmentOutput(`<output>
<PROJECT_RULS>\n* One\n* Two\n</PROJECT_RULS>
<unprocessed_from>12</unprocessed_from>
</output>`);
            expect(parsed.facts).toEqual([]);
            expect(parsed.unprocessedFrom).toBe(12);
            expect(parsed.droppedFactBlocks).toBe(1);
            expect(parsed.droppedFacts).toBe(2);
            expect(logged.mock.calls.map(([message]) => message)).toEqual([
                "[historian] Dropped <facts> category PROJECT_RULS (2 facts)",
            ]);
        } finally {
            logged.mockRestore();
        }
    });

    it("parses each of the 5 world categories", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="1" end="2" title="Setup" episode_type="infra" importance="40">
<p1>did setup</p1><p2>setup</p2><p3>setup</p3><p4/>
</compartment>
</compartments>
<facts>
<PROJECT_RULES>
* Always commit + build after every fix.
</PROJECT_RULES>
<ARCHITECTURE>
* Storage is a single SQLite DB.
</ARCHITECTURE>
<CONSTRAINTS>
* Provider rejects empty assistant messages.
</CONSTRAINTS>
<CONFIG_VALUES>
* execute_threshold defaults to 65.
</CONFIG_VALUES>
<NAMING>
* The helper is named requireTenantContext.
</NAMING>
</facts>
<meta>
<unprocessed_from>3</unprocessed_from>
</meta>
</output>`);

        const cats = parsed.facts.map((f) => f.category);
        expect(cats).toEqual([
            "PROJECT_RULES",
            "ARCHITECTURE",
            "CONSTRAINTS",
            "CONFIG_VALUES",
            "NAMING",
        ]);
        expect(parsed.facts[0]).toEqual({
            category: "PROJECT_RULES",
            content: "Always commit + build after every fix.",
        });
    });

    it("does NOT parse legacy 9-cat fact categories (they exited historian output)", () => {
        const parsed = parseCompartmentOutput(`
<output>
<facts>
<USER_DIRECTIVES>
* Keep the magic-context rename broad.
</USER_DIRECTIVES>
<WORKFLOW_RULES>
* Use scripts/release.sh.
</WORKFLOW_RULES>
<ARCHITECTURE_DECISIONS>
* This should not parse as a fact.
</ARCHITECTURE_DECISIONS>
</facts>
</output>`);
        expect(parsed.facts).toEqual([]);
    });

    it("unescapes escaped XML in titles, compartments, and facts", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="5" end="6" title="Team&apos;s &quot;rules&quot;">Keep &lt;instruction&gt; blocks &amp; notes safe.</compartment>
</compartments>
<facts>
<PROJECT_RULES>
* Preserve Sam&apos;s decision &amp; keep &lt;magic-context&gt; wording.
</PROJECT_RULES>
</facts>
<meta>
<messages_processed>5-6</messages_processed>
</meta>
</output>`);

        expect(parsed.compartments).toEqual([
            {
                startMessage: 5,
                endMessage: 6,
                title: `Team's "rules"`,
                content: "Keep <instruction> blocks & notes safe.",
                importance: undefined,
                episodeType: undefined,
            },
        ]);
        expect(parsed.facts).toContainEqual({
            category: "PROJECT_RULES",
            content: "Preserve Sam's decision & keep <magic-context> wording.",
        });
    });
});

describe("parseCompartmentOutput — v2 tiers/importance/episode_type", () => {
    it("extracts four tiers, importance, and episode_type", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="10" end="20" title="Tiered" episode_type="design,feature" importance="88">
<p1>full narrative with U: line</p1>
<p2>condensed</p2>
<p3>outcome</p3>
<p4>anchorA; anchorB</p4>
</compartment>
</compartments>
</output>`);
        const c = parsed.compartments[0];
        expect(c.importance).toBe(88);
        expect(c.episodeType).toBe("design,feature");
        expect(c.p1).toBe("full narrative with U: line");
        expect(c.p2).toBe("condensed");
        expect(c.p3).toBe("outcome");
        expect(c.p4).toBe("anchorA; anchorB");
        expect(c.content).toBe("full narrative with U: line"); // mirrors P1
    });

    it("handles self-closing <p4/> as empty tier", () => {
        const parsed = parseCompartmentOutput(`
<compartment start="1" end="2" title="x" importance="30">
<p1>a</p1><p2>b</p2><p3>c</p3><p4/>
</compartment>`);
        expect(parsed.compartments[0].p4).toBe("");
    });
});

describe("parseCompartmentOutput — events (v2, stored not rendered)", () => {
    it("parses causal_incident and trajectory_correction kind-agnostically", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="1" end="9" title="x" importance="50"><p1>a</p1><p2>b</p2><p3>c</p3><p4/></compartment>
</compartments>
<events>
<causal_incident at_compartment="1">
<summary>thing broke</summary>
<affected_surface>module X</affected_surface>
<symptom>500s</symptom>
<cause_summary>missing guard</cause_summary>
<disposition>fixed</disposition>
<evidence>logs</evidence>
<fix_summary>added guard</fix_summary>
</causal_incident>
<trajectory_correction at_compartment="1">
<summary>pivoted approach</summary>
<before_strategy>old way</before_strategy>
<correction_source>user</correction_source>
<correction_signal>U: "do it differently"</correction_signal>
<after_strategy>new way</after_strategy>
<evidence>final impl</evidence>
</trajectory_correction>
</events>
</output>`);

        expect(parsed.events).toHaveLength(2);
        const [incident, correction] = parsed.events;
        expect(incident.kind).toBe("causal_incident");
        expect(incident.atCompartment).toBe(1);
        expect(incident.fields.summary).toBe("thing broke");
        expect(incident.fields.disposition).toBe("fixed");
        expect(incident.fields.fix_summary).toBe("added guard");
        expect(correction.kind).toBe("trajectory_correction");
        expect(correction.fields.before_strategy).toBe("old way");
        expect(correction.fields.correction_signal).toBe('U: "do it differently"');
    });

    it("returns [] when no events block (the common case)", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="1" end="2" title="x" importance="50"><p1>a</p1><p2>b</p2><p3>c</p3><p4/></compartment>
</compartments>
</output>`);
        expect(parsed.events).toEqual([]);
    });

    it("anchors at_compartment as a 1-based index into the EMITTED compartment list (discard-last contract)", () => {
        // The incremental runner's discard-last filter keeps an event iff
        // `atCompartment <= persistedCompartments.length` (compartment-runner-incremental.ts).
        // That is ONLY correct if at_compartment is a 1-based index into the
        // emitted compartment list. This test pins that contract: if the parser
        // ever changed to 0-based or absolute message ordinals, the filter would
        // silently mis-classify events and this assertion would break first.
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="1" end="5" title="first" importance="50"><p1>a</p1><p2>b</p2><p3>c</p3><p4/></compartment>
<compartment start="6" end="9" title="second (provisional tail)" importance="50"><p1>a</p1><p2>b</p2><p3>c</p3><p4/></compartment>
</compartments>
<events>
<causal_incident at_compartment="1">
<summary>anchored to the first (kept) compartment</summary>
<disposition>fixed</disposition>
</causal_incident>
<causal_incident at_compartment="2">
<summary>anchored to the second (discarded tail) compartment</summary>
<disposition>fixed</disposition>
</causal_incident>
</events>
</output>`);
        expect(parsed.events).toHaveLength(2);
        // First event anchors to emitted compartment #1 (1-based).
        expect(parsed.events[0].atCompartment).toBe(1);
        // Second anchors to emitted compartment #2.
        expect(parsed.events[1].atCompartment).toBe(2);

        // Simulate discard-last keeping only the first compartment (k=1 persisted).
        const persistedLength = 1;
        const publishable = parsed.events.filter(
            (e) => e.atCompartment == null || e.atCompartment <= persistedLength,
        );
        // The event on the discarded tail (#2) is dropped; the kept-compartment
        // event (#1) survives.
        expect(publishable).toHaveLength(1);
        expect(publishable[0].fields.summary).toContain("first");
    });

    it("does not mis-read fact categories or compartments as events", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="1" end="2" title="x" importance="50"><p1>a</p1><p2>b</p2><p3>c</p3><p4/></compartment>
</compartments>
<facts>
<PROJECT_RULES>
* a rule
</PROJECT_RULES>
</facts>
</output>`);
        expect(parsed.events).toEqual([]);
        expect(parsed.facts).toHaveLength(1);
    });
});

describe("parseCompartmentOutput — user_observations", () => {
    it("parses observation bullets", () => {
        const parsed = parseCompartmentOutput(`
<output>
<user_observations>
* User prefers evidence-backed root-cause analysis.
* User dislikes low-value config knobs.
</user_observations>
</output>`);
        expect(parsed.userObservations).toEqual([
            "User prefers evidence-backed root-cause analysis.",
            "User dislikes low-value config knobs.",
        ]);
    });
});

describe("parseCompartmentOutput — primer_candidates", () => {
    it("parses optional primer candidate questions", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="1" end="2" title="cache" episode_type="debug" importance="50">
<p1>Cache work.</p1><p2>Cache.</p2><p3>Cache.</p3><p4>cache</p4>
</compartment>
</compartments>
<primer_candidates>
* How does prompt caching work?
- How does the materialization cache avoid busts?
</primer_candidates>
<meta><messages_processed>1-2</messages_processed><unprocessed_from>3</unprocessed_from></meta>
</output>`);

        expect(parsed.primerCandidates.map((candidate) => candidate.question)).toEqual([
            "How does prompt caching work?",
            "How does the materialization cache avoid busts?",
        ]);
        // Legacy bullet form carries no origin tag.
        expect(parsed.primerCandidates.every((c) => c.originCompartmentIndex === undefined)).toBe(
            true,
        );
    });

    it("parses the origin-tagged <primer at_compartment> form (1-based index, same as events)", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="5" end="9" title="cache" episode_type="debug" importance="50">
<p1>Cache work.</p1><p2>Cache.</p2><p3>Cache.</p3><p4>cache</p4>
</compartment>
</compartments>
<primer_candidates>
<primer at_compartment="1">How does the m[0]/m[1] cache split work?</primer>
</primer_candidates>
<meta><messages_processed>5-9</messages_processed><unprocessed_from>10</unprocessed_from></meta>
</output>`);

        // at_compartment is the 1-based index into the emitted compartments, NOT
        // the start ordinal — so "1" → the first (and only) compartment here.
        expect(parsed.primerCandidates).toEqual([
            { question: "How does the m[0]/m[1] cache split work?", originCompartmentIndex: 1 },
        ]);
    });

    it("does NOT double-capture an element-form question as a legacy bullet", () => {
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="1" end="2" title="x" episode_type="debug" importance="50">
<p1>x</p1><p2>x</p2><p3>x</p3><p4>x</p4>
</compartment>
</compartments>
<primer_candidates>
<primer at_compartment="1">How does X work?</primer>
</primer_candidates>
<meta><messages_processed>1-2</messages_processed><unprocessed_from>3</unprocessed_from></meta>
</output>`);
        expect(parsed.primerCandidates).toHaveLength(1);
        expect(parsed.primerCandidates[0].originCompartmentIndex).toBe(1);
    });
});

describe("parseCompartmentOutput — fact scoping (audit Fix 6)", () => {
    it("does NOT misread a category tag inside <events> as a promotable fact", () => {
        // A causal_incident's field text legitimately contains a 5-cat tag name.
        // Fact extraction must be scoped to <facts>, not the whole response.
        const parsed = parseCompartmentOutput(`
<output>
<facts>
<ARCHITECTURE>
* Real fact: storage is one SQLite DB.
</ARCHITECTURE>
</facts>
<events>
<causal_incident at_compartment="1">
<finding>The provider enforced a CONSTRAINTS-style limit we must respect.</finding>
</causal_incident>
</events>
</output>`);
        // Exactly one fact — from <facts>. The word "CONSTRAINTS" inside the
        // event field must not become a phantom CONSTRAINTS fact.
        expect(parsed.facts).toHaveLength(1);
        expect(parsed.facts[0].category).toBe("ARCHITECTURE");
        expect(parsed.facts.some((f) => f.category === "CONSTRAINTS")).toBe(false);
        expect(parsed.events).toHaveLength(1);
    });

    it("falls back to whole-text scan (minus events) when no <facts> wrapper", () => {
        // Transition/older shape: bare category blocks, no <facts> wrapper.
        const parsed = parseCompartmentOutput(`
<output>
<PROJECT_RULES>
* Use scripts/release.sh for releases.
</PROJECT_RULES>
<events>
<trajectory_correction at_compartment="1">
<from>Considered a NAMING convention change.</from>
</trajectory_correction>
</events>
</output>`);
        expect(parsed.facts).toHaveLength(1);
        expect(parsed.facts[0].category).toBe("PROJECT_RULES");
        // "NAMING" inside the event must not leak in via the fallback path.
        expect(parsed.facts.some((f) => f.category === "NAMING")).toBe(false);
    });
});

describe("parseCompartmentOutput — lenient tier closing (issue #246)", () => {
    it("parses a mismatched close (<p1>…</p2>) into the correct tiers", () => {
        // Exact observed failure shape: deepseek-v4-flash-free closes <p1> with
        // </p2>. The opened <p1> must be terminated by the NEXT closing tier tag
        // regardless of its digit, and the real <p2> must still parse cleanly.
        const parsed = parseCompartmentOutput(`
<output>
<compartments>
<compartment start="1" end="2" title="mangled" episode_type="bug" importance="55">
<p1>
the full p1 narrative
</p2>
<p2>the condensed p2</p2>
<p3>the outcome</p3>
<p4/>
</compartment>
</compartments>
</output>`);
        const c = parsed.compartments[0];
        // p1 present (non-empty) ⇒ v2 tiered row, stored as legacy=0.
        expect(c.p1).toBe("the full p1 narrative");
        expect(c.content).toBe("the full p1 narrative"); // mirrors P1
        expect(c.p2).toBe("the condensed p2");
        expect(c.p3).toBe("the outcome");
        expect(c.p4).toBe("");
    });

    it("bounds an unterminated tier at the next opening tag (close omitted)", () => {
        const parsed = parseCompartmentOutput(`
<compartment start="1" end="2" title="x" importance="50">
<p1>first tier body<p2>second tier body</p2><p3>third</p3><p4/>
</compartment>`);
        const c = parsed.compartments[0];
        expect(c.p1).toBe("first tier body");
        expect(c.p2).toBe("second tier body");
        expect(c.p3).toBe("third");
        expect(c.p4).toBe("");
    });

    it("over-capture guard never swallows a later tier's opener into an earlier body", () => {
        // Even when a stray closing tag sits past the next opener, the earlier
        // tier's body is cut at the next <p\d> opener, not extended to the close.
        const parsed = parseCompartmentOutput(`
<compartment start="1" end="2" title="x" importance="50">
<p1>alpha<p2>beta</p1><p3>gamma</p3><p4/>
</compartment>`);
        const c = parsed.compartments[0];
        expect(c.p1).toBe("alpha");
        expect(c.p2).toBe("beta");
    });

    it("still honors the self-closing <p4/> arm", () => {
        const parsed = parseCompartmentOutput(`
<compartment start="1" end="2" title="x" importance="50">
<p1>a</p1><p2>b</p2><p3>c</p3><p4 />
</compartment>`);
        expect(parsed.compartments[0].p4).toBe("");
    });

    it("leaves p1 undefined for genuinely tier-free flat output (still rejects downstream)", () => {
        const parsed = parseCompartmentOutput(`
<compartment start="1" end="2" title="flat">just flat content, no tiers here</compartment>`);
        const c = parsed.compartments[0];
        expect(c.p1).toBeUndefined();
        expect(c.content).toBe("just flat content, no tiers here");
    });
});

describe("parseCompartmentOutput — body text and attribute robustness", () => {
    const tiers = (p1: string) => `<p1>${p1}</p1>\n<p2>short</p2>\n<p3>shorter</p3>\n<p4/>`;

    it("keeps a compartment whose title contains a raw '>'", () => {
        const parsed = parseCompartmentOutput(`<output><compartments>
<compartment start="1" end="2" title="Migrate store -> SQLite" episode_type="feature" importance="50">
${tiers("moved storage")}
</compartment>
</compartments><meta><unprocessed_from>3</unprocessed_from></meta></output>`);
        expect(parsed.compartments).toHaveLength(1);
        expect(parsed.compartments[0].title).toBe("Migrate store -> SQLite");
        expect(parsed.compartments[0].episodeType).toBe("feature");
        expect(parsed.compartments[0].importance).toBe(50);
    });

    it("decodes each XML entity exactly once", () => {
        const parsed = parseCompartmentOutput(`<output><compartments>
<compartment start="1" end="2" title="A &amp;lt; B">
${tiers("Use &amp;lt; entity &amp;amp; &lt;tag&gt;")}
</compartment>
</compartments>
<primer_candidates><primer at_compartment="1">What is &amp;quot;?</primer></primer_candidates>
</output>`);
        expect(parsed.compartments[0].title).toBe("A &lt; B");
        expect(parsed.compartments[0].p1).toBe("Use &lt; entity &amp; <tag>");
        expect(parsed.primerCandidates[0].question).toBe("What is &quot;?");
    });
    it("keeps literal tier tags inside a tier body as text", () => {
        const parsed = parseCompartmentOutput(`<output><compartments>
<compartment start="1" end="2" title="Tier tags">
<p1>Discussed <p2> tags vs <pre> and the </p1> close</p1>
<p2>Tier tag talk</p2>
<p3>Tags</p3>
<p4>mentions <p1> again</p4>
</compartment>
</compartments></output>`);
        const c = parsed.compartments[0];
        expect(c.p1).toBe("Discussed <p2> tags vs <pre> and the </p1> close");
        expect(c.p2).toBe("Tier tag talk");
        expect(c.p3).toBe("Tags");
        expect(c.p4).toBe("mentions <p1> again");
    });

    it("keeps literal </compartment> and side-channel tags inside a body as text", () => {
        const parsed = parseCompartmentOutput(`<output><compartments>
<compartment start="1" end="2" title="XML format">
<p1>Each block ends with </compartment> and facts go in <facts> or <events>.</p1>
<p2>Format</p2>
<p3>Format</p3>
<p4/>
</compartment>
<compartment start="3" end="4" title="Next">
${tiers("next work")}
</compartment>
</compartments>
<facts>
<PROJECT_RULES>
* Real fact.
</PROJECT_RULES>
</facts>
<events><causal_incident at_compartment="2"><summary>Real event.</summary></causal_incident></events>
<meta><unprocessed_from>5</unprocessed_from></meta>
</output>`);
        expect(parsed.compartments.map((c) => c.title)).toEqual(["XML format", "Next"]);
        expect(parsed.compartments[0].p1).toBe(
            "Each block ends with </compartment> and facts go in <facts> or <events>.",
        );
        expect(parsed.facts).toEqual([{ category: "PROJECT_RULES", content: "Real fact." }]);
        expect(parsed.events).toEqual([
            { kind: "causal_incident", atCompartment: 2, fields: { summary: "Real event." } },
        ]);
        expect(parsed.unprocessedFrom).toBe(5);
    });

    it("remaps event and primer anchors when compartments are emitted out of order", () => {
        const parsed = parseCompartmentOutput(`<output><compartments>
<compartment start="3" end="4" title="Later">
${tiers("later work")}
</compartment>
<compartment start="1" end="2" title="Earlier">
${tiers("earlier work")}
</compartment>
</compartments>
<events><causal_incident at_compartment="1"><summary>About later.</summary></causal_incident>
<trajectory_correction at_compartment="2"><summary>About earlier.</summary></trajectory_correction>
<causal_incident at_compartment="7"><summary>Out of range.</summary></causal_incident></events>
<primer_candidates><primer at_compartment="1">How does the later work fit?</primer></primer_candidates>
</output>`);
        expect(parsed.compartments.map((c) => c.title)).toEqual(["Earlier", "Later"]);
        expect(parsed.events.map((e) => [e.fields.summary, e.atCompartment])).toEqual([
            ["About later.", 2],
            ["About earlier.", 1],
            ["Out of range.", 7],
        ]);
        expect(parsed.primerCandidates).toEqual([
            { question: "How does the later work fit?", originCompartmentIndex: 2 },
        ]);
    });
});

describe("parseCompartmentOutput — side channels are read outside compartment bodies", () => {
    it("ignores side-channel markup quoted inside a compartment body", () => {
        const parsed = parseCompartmentOutput(`<output><compartments>
<compartment start="1" end="2" title="Format docs">
<p1>The example was <events><causal_incident at_compartment="1"><summary>Fake.</summary></causal_incident></events> and <unprocessed_from>9</unprocessed_from> and <primer_candidates><primer at_compartment="1">Fake?</primer></primer_candidates>.</p1>
<p2>Format</p2>
<p3>Format</p3>
<p4/>
</compartment>
</compartments>
<events><causal_incident at_compartment="1"><summary>Real.</summary></causal_incident></events>
<primer_candidates><primer at_compartment="1">Real?</primer></primer_candidates>
<meta><unprocessed_from>3</unprocessed_from></meta>
</output>`);
        expect(parsed.compartments[0].p1).toContain("<unprocessed_from>9</unprocessed_from>");
        expect(parsed.events.map((e) => e.fields.summary)).toEqual(["Real."]);
        expect(parsed.primerCandidates.map((p) => p.question)).toEqual(["Real?"]);
        expect(parsed.unprocessedFrom).toBe(3);
    });
});
it("strips leading fact anchor groups without attaching malformed indices", () => {
    const inputs = [
        "[at_compartment=1]",
        "`[at_compartment=1]`",
        "**[at_compartment=1]**",
        "`[at_compartment=1]` Backticks.",
        "**[at_compartment=2]** Bold.",
        "[AT_COMPARTMENT=1] Upper case.",
        "[at_compartment=0] Zero.",
        "[at_compartment=-1] Negative.",
        "[at_compartment=unknown] Unknown.",
        "[at_compartment=1, messages=1] Comma.",
        "[at_compartment=1 source=1] Unknown field.",
        "[at_compartment=1 messages=1--2] Malformed range.",
        "[at_compartment=2] `[at_compartment=1]` **[at_compartment=3]** First index wins.",
        "[at_compartment=unknown] [at_compartment=1] First unknown wins.",
        "at_compartment=1: Bare key.",
        "[WIP] Unrelated brackets.",
        "[at_compartment] No assignment.",
    ];
    const facts = parseCompartmentOutput(
        `<facts><PROJECT_RULES>\n${inputs.map((line) => `* ${line}`).join("\n")}\n</PROJECT_RULES></facts>`,
    ).facts;
    expect(facts.map((fact) => [fact.content, fact.anchor?.compartmentIndex])).toEqual([
        ["Backticks.", 1],
        ["Bold.", 2],
        ["Upper case.", 1],
        ["Zero.", undefined],
        ["Negative.", undefined],
        ["Unknown.", undefined],
        ["Comma.", undefined],
        ["Unknown field.", undefined],
        ["Malformed range.", undefined],
        ["First index wins.", 2],
        ["First unknown wins.", undefined],
        ["at_compartment=1: Bare key.", undefined],
        ["[WIP] Unrelated brackets.", undefined],
        ["[at_compartment] No assignment.", undefined],
    ]);
});

it("fact anchors require safe integers and at most three well-formed source ranges", () => {
    const inputs = [
        "[at_compartment=1 messages=2-3,4,5-6] Valid ranges.",
        "[at_compartment=1 messages=1,2,3,4] Too many ranges.",
        "[at_compartment=9007199254740992] Unsafe index.",
        "[at_compartment=1 messages=9007199254740992] Unsafe range.",
        "[at_compartment=9007199254740991] Highest safe index.",
    ];
    const facts = parseCompartmentOutput(
        `<facts><PROJECT_RULES>\n${inputs.map((line) => `* ${line}`).join("\n")}\n</PROJECT_RULES></facts>`,
    ).facts;
    expect(facts.map((fact) => [fact.content, fact.anchor?.compartmentIndex])).toEqual([
        ["Valid ranges.", 1],
        ["Too many ranges.", undefined],
        ["Unsafe index.", undefined],
        ["Unsafe range.", undefined],
        ["Highest safe index.", 9007199254740991],
    ]);
});

it("preserves out-of-bounds facts only when there is no weak tail", () => {
    const parsed = parseCompartmentOutput(`<output><compartments>
<compartment start="1" end="2" title="Head">Head</compartment>
<compartment start="3" end="4" title="Tail">Tail</compartment>
</compartments><facts><PROJECT_RULES>
* [at_compartment=1 messages=1] Head fact.
* [at_compartment=2 messages=4] Tail fact.
* Plain fact.
* [at_compartment=3 messages=1] Out of bounds.
* [at_compartment=0] Zero.
* \`[at_compartment=1 messages=1]\` Backticked.
* **[at_compartment=1 messages=1]** Bold.
* [at_compartment=1] [at_compartment=2] Repeated.
* [at_compartment=1 messages=1--2] Malformed range.
* [at_compartment=1 messages=2-1] Reversed range.
* [at_compartment=1 messages=4] Tail citation.
* [at_compartment=unknown] Explicit unknown.
</PROJECT_RULES></facts></output>`);
    expect(parsed.compartments).toHaveLength(2);
    expect(parsed.facts.map((fact) => [fact.content, fact.anchor?.compartmentIndex])).toEqual([
        ["Head fact.", 1],
        ["Tail fact.", 2],
        ["Plain fact.", undefined],
        ["Out of bounds.", 3],
        ["Zero.", undefined],
        ["Backticked.", 1],
        ["Bold.", 1],
        ["Repeated.", 1],
        ["Malformed range.", undefined],
        ["Reversed range.", 1],
        ["Tail citation.", 1],
        ["Explicit unknown.", undefined],
    ]);
    expect(parsed.facts[9].anchor).toEqual({
        compartmentIndex: 1,
        startOrdinal: 2,
        endOrdinal: 1,
    });
    expect(selectHistorianFactsForPublication(parsed.facts, null)).toHaveLength(12);
    expect(selectHistorianFactsForPublication(parsed.facts, 1).map((fact) => fact.content)).toEqual(
        ["Head fact.", "Backticked.", "Bold.", "Repeated.", "Reversed range.", "Tail citation."],
    );
});
