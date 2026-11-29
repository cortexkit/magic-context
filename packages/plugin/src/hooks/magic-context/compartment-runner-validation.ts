import { withContentLanguageDirective } from "../../agents/language-directive";
import { renderUserFacingFailure } from "../../shared/user-facing-codes";
import { removeUnsupportedCommitHashes } from "./compartment-commit-hashes";
import { type ParsedFact, parseCompartmentOutput } from "./compartment-parser";
import { mapParsedCompartmentsToChunk } from "./compartment-runner-mapping";
import type {
    StoredCompartmentRange,
    ValidatedHistorianPassResult,
} from "./compartment-runner-types";
import {
    finishHistorianPublishStage,
    startHistorianPublishStage,
} from "./historian-publish-stage-logger";
import { completedToolArcCrossesBoundary } from "./read-session-true-raw-tokens";

const MIN_RECOMP_CHUNK_TOKEN_BUDGET = 20;
export const HISTORIAN_BOUNDARY_HEALING_SLACK = 2;

export interface HistorianValidationChunk {
    startIndex: number;
    endIndex: number;
    lines: Array<{ ordinal: number; messageId: string; commitHashes?: string[] }>;
    /** Formatted lines, retained when a saved turn-one request is recovered. */
    text?: string;
    /** Printed labels; text is the fallback. Without either, no ordinals are treated as hidden. */
    printedBlocks?: ReadonlyArray<{ startOrdinal: number; endOrdinal: number }>;
    /** Optional — when provided, gaps inside these ranges heal at any size. */
    toolOnlyRanges?: ReadonlyArray<{ start: number; end: number }>;
    /** Completed invocation/result arcs visible in the raw snapshot. */
    completedToolArcs?: ReadonlyArray<{ start: number; end: number }>;
}

/**
 * Heal gaps between adjacent compartments by expanding the previous compartment's
 * endMessage forward to meet the next compartment's startMessage.
 *
 * Historian frequently skips tool-only blocks — blocks whose visible chunk content
 * is TC: lines with no narrative text. That's a safe skip: no durable signal is lost.
 * When the chunk's `toolOnlyRanges` proves that the whole gap is tool-only, heal it
 * regardless of size.
 *
 * Never absorb an unclassified gap. Production replay with the lowest-calibration
 * historian showed contiguous narrative coverage, so there is no model-quality need
 * for a size-based escape hatch. Rejecting instead preserves the prior boundary; the
 * runner then re-reads the same raw messages on its repair attempt or next run.
 *
 * Mutates the compartments array in place.
 */
function healCompartmentGaps(
    compartments: Array<{ startMessage: number; endMessage: number }>,
    toolOnlyRanges: ReadonlyArray<{ start: number; end: number }> = [],
): void {
    for (let i = 1; i < compartments.length; i++) {
        const prev = compartments[i - 1];
        const curr = compartments[i];
        const gapStart = prev.endMessage + 1;
        const gapEnd = curr.startMessage - 1;
        const gapSize = gapEnd - gapStart + 1;

        if (gapSize <= 0) continue;

        // Tool-only noise is the only gap class that is safe to absorb.
        const fullyInsideToolOnly = toolOnlyRanges.some(
            (range) => range.start <= gapStart && range.end >= gapEnd,
        );

        if (fullyInsideToolOnly) {
            prev.endMessage = gapEnd;
        }
    }
}

function boundarySplitsCompletedToolArc(
    boundary: number,
    arcs: ReadonlyArray<{ start: number; end: number }> = [],
): boolean {
    return arcs.some((arc) => completedToolArcCrossesBoundary(arc.start, arc.end, boundary));
}

function healTerminalCompletedToolArc(
    compartments: Array<{ endMessage: number }>,
    unprocessedFrom: number | null,
    arcs: ReadonlyArray<{ start: number; end: number }> = [],
    chunkEnd: number,
): number | null {
    const last = compartments[compartments.length - 1];
    if (!last) return unprocessedFrom;

    const originalEnd = last.endMessage;
    for (let pass = 0; pass <= arcs.length; pass += 1) {
        const boundary = last.endMessage + 1;
        let nextEnd = last.endMessage;
        for (const arc of arcs) {
            if (
                arc.end <= chunkEnd &&
                completedToolArcCrossesBoundary(arc.start, arc.end, boundary)
            ) {
                nextEnd = Math.max(nextEnd, arc.end);
            }
        }
        if (nextEnd === last.endMessage) break;
        last.endMessage = nextEnd;
    }

    return last.endMessage !== originalEnd && unprocessedFrom !== null
        ? last.endMessage + 1
        : unprocessedFrom;
}

/**
 * Do not discard the last historian compartment when that would leave the persisted
 * end boundary inside a completed tool invocation/result pair.
 */
export function shouldDiscardLastHistorianCompartment(
    compartments: ReadonlyArray<{ endMessage: number }>,
    chunk: Pick<HistorianValidationChunk, "endIndex" | "completedToolArcs">,
): boolean {
    if (compartments.length < 2) return false;

    const last = compartments[compartments.length - 1];
    const previous = compartments[compartments.length - 2];
    const lookaheadMargin = chunk.endIndex - last.endMessage;
    return (
        lookaheadMargin <= HISTORIAN_BOUNDARY_HEALING_SLACK &&
        !boundarySplitsCompletedToolArc(previous.endMessage + 1, chunk.completedToolArcs)
    );
}

/** A weak tail may only publish facts that name a retained, non-provisional compartment. */
export function retainAnchoredHistorianFacts<T extends ParsedFact>(
    facts: T[],
    trustedCount: number,
): T[] {
    return facts.filter(
        ({ anchor }) =>
            anchor !== undefined &&
            anchor.compartmentIndex >= 1 &&
            anchor.compartmentIndex <= trustedCount,
    );
}

/** Keep the positions of selected facts in the original reply for candidate storage. */
export function selectHistorianFactsForPublication(
    facts: readonly ParsedFact[],
    trustedCount: number | null,
): Array<ParsedFact & { factIndex: number }> {
    const indexed = facts.map((fact, factIndex) => ({ ...fact, factIndex }));
    return trustedCount === null ? indexed : retainAnchoredHistorianFacts(indexed, trustedCount);
}

export function validateHistorianOutput(
    text: string,
    sessionId: string,
    chunk: HistorianValidationChunk,
    _priorCompartments: StoredCompartmentRange[],
    sequenceOffset: number,
): ValidatedHistorianPassResult {
    const parseStarted = startHistorianPublishStage(
        sessionId,
        "parse",
        `response_chars=${text.length}`,
    );
    const parsed = parseCompartmentOutput(text);
    finishHistorianPublishStage(
        sessionId,
        "parse",
        parseStarted,
        "completed",
        `compartments=${parsed.compartments.length} dropped_fact_blocks=${parsed.droppedFactBlocks} dropped_facts=${parsed.droppedFacts}`,
    );

    const validationStarted = startHistorianPublishStage(sessionId, "validate");
    const finish = (result: ValidatedHistorianPassResult): ValidatedHistorianPassResult => {
        finishHistorianPublishStage(
            sessionId,
            "validate",
            validationStarted,
            result.ok ? "completed" : "failed",
            result.ok
                ? `compartments=${result.compartments.length}`
                : `reason=${JSON.stringify(result.error)}`,
        );
        return result;
    };

    if (parsed.compartments.length === 0) {
        return finish({
            ok: false,
            error: "Historian returned no usable compartments.",
        });
    }

    // Heal only proven tool-only gaps. Narrative gaps reject before publication, so
    // the runner keeps its prior boundary and re-reads those raw messages.
    healCompartmentGaps(parsed.compartments, chunk.toolOnlyRanges);
    parsed.unprocessedFrom = healTerminalCompletedToolArc(
        parsed.compartments,
        parsed.unprocessedFrom,
        chunk.completedToolArcs,
        chunk.endIndex,
    );

    // Printed-block bookkeeping is non-enumerable. Recovered turn-one requests
    // retain the formatted text instead, whose line labels carry the same ranges.
    const printedBlocks =
        chunk.printedBlocks ??
        (chunk.text === undefined
            ? undefined
            : Array.from(chunk.text.matchAll(/^\[(\d+)(?:-(\d+))?\] /gm), (match) => ({
                  startOrdinal: Number(match[1]),
                  endOrdinal: Number(match[2] ?? match[1]),
              })));
    const hiddenOrdinals = new Set(
        printedBlocks === undefined
            ? []
            : chunk.lines
                  .filter(
                      (line) =>
                          !printedBlocks.some(
                              (block) =>
                                  block.startOrdinal <= line.ordinal &&
                                  line.ordinal <= block.endOrdinal,
                          ),
                  )
                  .map((line) => line.ordinal),
    );
    // Normalize before mapping message ids so publication and fact anchors share
    // the same contiguous coverage when a reply starts at the first visible line.
    let expectedStart = chunk.startIndex;
    for (const compartment of parsed.compartments) {
        if (
            compartment.startMessage <= compartment.endMessage &&
            compartment.endMessage <= chunk.endIndex &&
            hiddenPrefixMatches(expectedStart, compartment.startMessage, hiddenOrdinals)
        ) {
            compartment.startMessage = expectedStart;
        }
        expectedStart = compartment.endMessage + 1;
    }

    const mapped = mapParsedCompartmentsToChunk(parsed.compartments, chunk, sequenceOffset);
    if (!mapped.ok) {
        return finish({
            ok: false,
            error: `Historian returned invalid compartment output: ${mapped.error}`,
        });
    }

    const parsedValidationError = validateParsedCompartments(
        parsed.compartments,
        chunk.startIndex,
        chunk.endIndex,
        parsed.unprocessedFrom,
        hiddenOrdinals,
    );
    if (parsedValidationError) {
        return finish({
            ok: false,
            error: `Historian returned invalid compartment output: ${parsedValidationError}`,
        });
    }

    const last = parsed.compartments[parsed.compartments.length - 1];
    if (last && boundarySplitsCompletedToolArc(last.endMessage + 1, chunk.completedToolArcs)) {
        return finish({
            ok: false,
            error: "Historian terminal boundary splits a completed tool invocation/result arc",
        });
    }

    // A chunk can contain several compartments. A hash from later raw messages
    // is unsupported in an earlier compartment's title, content and P1–P4 fields.
    for (const compartment of mapped.compartments) {
        const supported = new Set(
            chunk.lines
                .filter(
                    (line) =>
                        line.ordinal >= compartment.startMessage &&
                        line.ordinal <= compartment.endMessage,
                )
                .flatMap((line) => line.commitHashes ?? []),
        );
        for (const field of ["title", "content", "p1", "p2", "p3", "p4"] as const) {
            const value = compartment[field];
            if (typeof value === "string") {
                compartment[field] = removeUnsupportedCommitHashes(value, supported);
            }
        }
    }

    return finish({
        ok: true,
        compartments: mapped.compartments,
        facts: parsed.facts,
        ...(parsed.droppedFactBlocks > 0
            ? { droppedFactBlocks: parsed.droppedFactBlocks, droppedFacts: parsed.droppedFacts }
            : {}),
        userObservations: parsed.userObservations.length > 0 ? parsed.userObservations : undefined,
        primerCandidates:
            parsed.primerCandidates.length > 0 ? parsed.primerCandidates.slice(0, 1) : undefined,
        // v2: surface events so the runner can persist them (stored, not rendered).
        events: parsed.events.length > 0 ? parsed.events : undefined,
    });
}

/**
 * Number of CONSECUTIVE historian failures before a failure notice escalates
 * from "transient, will retry" reassurance to an actionable "your historian
 * model needs attention" alert. The historian retries on every turn and silently
 * iterates its whole fallback chain, so a single failure is almost always a
 * transient blip (a model hiccup, a provider timeout) that the next turn fixes on
 * its own. Only a sustained run of failures indicates a real misconfiguration
 * worth alarming the user about. 3 mirrors the dreamer circuit-breaker threshold.
 */
export const HISTORIAN_PERSISTENT_FAILURE_THRESHOLD = 3;

/**
 * User-facing notice for a historian (history-comparting) failure. The framing is
 * chosen by `failureCount` so users aren't alarmed by harmless transient blips:
 *
 *   - Below the threshold → calm reassurance: Magic Context retries automatically
 *     on the next turn, nothing is lost, and the conversation continues normally.
 *     We explicitly promise we'll only speak up again if it keeps failing.
 *   - At/above the threshold → escalation: the failures are persistent, so it's
 *     likely the configured historian model is misconfigured or unreachable, with
 *     the last error and the actionable next step (check magic-context.jsonc).
 *
 * Shared by both harnesses so the wording (and the transient/persistent contract)
 * never drifts between OpenCode and Pi.
 */
export function buildHistorianFailureNotice(failureCount: number, _lastError: string): string {
    const heading =
        failureCount >= HISTORIAN_PERSISTENT_FAILURE_THRESHOLD
            ? "## Magic Context — History compression"
            : "## Magic Context";
    return [heading, "", renderUserFacingFailure("historian_unavailable")].join("\n");
}

/**
 * User-facing notice for stored compartments that fail validation before the
 * historian can run. Unlike a model failure this cannot clear on its own: the
 * saved rows stay invalid until they are rebuilt, so the notice names the
 * rebuild instead of promising an automatic retry.
 */
export function buildStoredCompartmentsInvalidNotice(): string {
    return [
        "## Magic Context — History compression",
        "",
        renderUserFacingFailure("historian_saved_history_misaligned"),
    ].join("\n");
}

/**
 * User-facing notice for a historian model whose window cannot hold even the
 * fixed instructions plus a minimal chunk. Retrying cannot help, so the notice
 * names the model setting instead of promising an automatic retry.
 */
export function buildHistorianWindowTooSmallNotice(): string {
    return [
        "## Magic Context — History compression",
        "",
        renderUserFacingFailure("historian_window_too_small"),
    ].join("\n");
}

export function buildHistorianRepairPrompt(
    originalPrompt: string,
    previousOutput: string,
    validationError: string,
    language?: string,
): string {
    const prompt = [
        originalPrompt,
        "",
        "Your previous XML response was invalid and cannot be persisted.",
        `Validation error: ${validationError}`,
        "Return a corrected full XML response for the same existing state and new messages.",
        "Do not skip any displayed raw ordinal or displayed raw range, even if the message looks trivial.",
        "Every displayed message range must belong to exactly one compartment unless it is intentionally left in one trailing suffix marked by <unprocessed_from>.",
        "If every message in the chunk is covered by a compartment, nothing is unprocessed: set `<unprocessed_from>` to the chunk's last message index + 1.",
        "",
        "Previous invalid XML:",
        previousOutput,
    ].join("\n");
    return withContentLanguageDirective(prompt, language, { preserveUserQuotes: true });
}

export function validateStoredCompartments(
    compartments: Array<{ startMessage: number; endMessage: number }>,
    nonNarrativeGapRanges: ReadonlyArray<{ start: number; end: number }> = [],
): string | null {
    if (compartments.length === 0) {
        return null;
    }

    let expectedStart = 1;
    for (const compartment of compartments) {
        if (compartment.startMessage !== expectedStart) {
            if (compartment.startMessage < expectedStart) {
                return `overlap before message ${expectedStart} (saw ${compartment.startMessage}-${compartment.endMessage})`;
            }
            const gapEnd = compartment.startMessage - 1;
            const safeGap = nonNarrativeGapRanges.some(
                (range) => range.start <= expectedStart && range.end >= gapEnd,
            );
            if (!safeGap) {
                return `gap before message ${compartment.startMessage} (expected ${expectedStart})`;
            }
        }
        if (compartment.endMessage < compartment.startMessage) {
            return `invalid range ${compartment.startMessage}-${compartment.endMessage}`;
        }
        expectedStart = compartment.endMessage + 1;
    }

    return null;
}

function hiddenPrefixMatches(
    expected: number,
    start: number,
    hiddenOrdinals: ReadonlySet<number>,
): boolean {
    if (start < expected) return false;
    for (let ordinal = expected; ordinal < start; ordinal += 1) {
        if (!hiddenOrdinals.has(ordinal)) return false;
    }
    return true;
}

function validateParsedCompartments(
    compartments: Array<{ startMessage: number; endMessage: number; p1?: string }>,
    chunkStart: number,
    chunkEnd: number,
    unprocessedFrom: number | null,
    hiddenOrdinals: ReadonlySet<number>,
): string | null {
    let expectedStart = chunkStart;

    for (const [index, compartment] of compartments.entries()) {
        // P1 is the required v2 boundary. Missing P2-P4 deliberately retain the
        // parser's denser-tier fallbacks; only the flat v1 shape must retry.
        if (!compartment.p1?.trim()) {
            return `compartment ${index + 1} is missing the tiered paraphrase structure (p1..p4); re-emit with all four tiers`;
        }
        if (compartment.endMessage < compartment.startMessage) {
            return `invalid range ${compartment.startMessage}-${compartment.endMessage}`;
        }
        if (compartment.startMessage < chunkStart || compartment.endMessage > chunkEnd) {
            return `range ${compartment.startMessage}-${compartment.endMessage} is outside chunk ${chunkStart}-${chunkEnd}`;
        }
        if (compartment.startMessage !== expectedStart) {
            if (compartment.startMessage < expectedStart) {
                return `overlap before message ${expectedStart} (saw ${compartment.startMessage}-${compartment.endMessage})`;
            }
            return `gap before message ${compartment.startMessage} (expected ${expectedStart})`;
        }
        expectedStart = compartment.endMessage + 1;
    }

    if (unprocessedFrom !== null) {
        // Same order as the Rust validator: when the compartments leave a trailing
        // suffix uncovered, <unprocessed_from> must name its first message, so
        // chunkEnd + 1 cannot claim completion over an uncovered tail.
        if (expectedStart <= chunkEnd) {
            if (
                unprocessedFrom > chunkEnd + 1 ||
                !hiddenPrefixMatches(expectedStart, unprocessedFrom, hiddenOrdinals)
            ) {
                return `<unprocessed_from> ${unprocessedFrom} does not match next uncovered message ${expectedStart}`;
            }
            return null;
        }
        // Every message is covered. The historian prompt tells the model to report
        // chunkEnd + 1 here, meaning nothing is left unprocessed.
        if (unprocessedFrom === chunkEnd + 1) {
            return null;
        }
        if (unprocessedFrom < chunkStart || unprocessedFrom > chunkEnd) {
            return `<unprocessed_from> ${unprocessedFrom} is outside chunk ${chunkStart}-${chunkEnd}`;
        }
        return `<unprocessed_from> ${unprocessedFrom} does not match completed chunk boundary ${chunkEnd + 1}`;
    }

    if (expectedStart <= chunkEnd) {
        return `output left uncovered messages ${expectedStart}-${chunkEnd} without <unprocessed_from>`;
    }

    return null;
}

export function validateChunkCoverage(chunk: {
    startIndex: number;
    endIndex: number;
    lines: Array<{ ordinal: number }>;
}): string | null {
    if (chunk.lines.length === 0) {
        return null;
    }

    let expectedOrdinal = chunk.startIndex;
    for (const line of chunk.lines) {
        if (line.ordinal !== expectedOrdinal) {
            return `chunk omits raw message ${expectedOrdinal} while still claiming coverage through ${chunk.endIndex}`;
        }
        expectedOrdinal += 1;
    }

    if (expectedOrdinal - 1 !== chunk.endIndex) {
        return `chunk coverage ends at ${expectedOrdinal - 1} but chunk end is ${chunk.endIndex}`;
    }

    return null;
}

export function getReducedRecompTokenBudget(currentBudget: number): number | null {
    const reducedBudget = Math.max(MIN_RECOMP_CHUNK_TOKEN_BUDGET, Math.floor(currentBudget / 2));
    return reducedBudget < currentBudget ? reducedBudget : null;
}
