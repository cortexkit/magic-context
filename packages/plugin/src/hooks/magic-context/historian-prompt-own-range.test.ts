import { describe, expect, test } from "bun:test";
import { COMPARTMENT_AGENT_SYSTEM_PROMPT } from "./compartment-prompt";

/**
 * Issue 774: one summarizer run reads a whole chunk and writes several
 * compartments, and an outcome that lands later in the chunk must not be
 * written into an earlier compartment. The system prompt carries the rule
 * that keeps each compartment inside its own message range.
 */
describe("historian prompt own-range rule (issue 774)", () => {
    const OWN_RANGE_HEADING = "### A compartment holds only its own messages";
    const BOUNDARY_RULE =
        "Every displayed raw message ordinal MUST appear in exactly one compartment";
    const IMPORTANCE_HEADING = "## Importance";

    test("the own-range section appears exactly once, after the boundary rules", () => {
        const occurrences = COMPARTMENT_AGENT_SYSTEM_PROMPT.split(OWN_RANGE_HEADING).length - 1;
        expect(occurrences).toBe(1);

        const boundaryAt = COMPARTMENT_AGENT_SYSTEM_PROMPT.indexOf(BOUNDARY_RULE);
        const ownRangeAt = COMPARTMENT_AGENT_SYSTEM_PROMPT.indexOf(OWN_RANGE_HEADING);
        const importanceAt = COMPARTMENT_AGENT_SYSTEM_PROMPT.indexOf(IMPORTANCE_HEADING);
        expect(boundaryAt).toBeGreaterThanOrEqual(0);
        expect(ownRangeAt).toBeGreaterThan(boundaryAt);
        expect(importanceAt).toBeGreaterThan(ownRangeAt);
    });
});
