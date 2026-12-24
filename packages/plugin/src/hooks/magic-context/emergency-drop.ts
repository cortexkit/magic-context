// Tiered target-headroom emergency tool-output drop (Phase 2).
//
// This is the EMERGENCY floor that replaces the old `dropAllTools` nuke at the
// derived force-materialize pass. It is need-aware (tier-ordered) and target-driven
// (reclaim down to ~30% of working space) instead of need-blind ("drop all" /
// "older than X"). Selection is PURE here; the harness applies the returned
// plan (drop primitive + `updateTagStatus(...,"dropped")` + watermark persist),
// so OpenCode and Pi run identical selection logic.
//
// CACHE CONTRACT (see ARCHITECTURE.md, tiered emergency drop and reclaim episodes):
//   - The caller MUST invoke this only on the ≥derived force-materialize pass (a
//     cache-busting pass, never a defer pass).
//   - Each tag is dropped AT MOST ONCE because dropped tags leave the active set.
//   - A continuous stay in the force band gets one non-empty emergency batch.
//     Leaving that band or another provider-visible mutation rearms selection,
//     so accumulated candidates share one rewrite instead of trickling.
//   - All accounting is in TOKENS. Tags store BYTES, so we convert with the one
//     canonical estimator (`TOKENS_PER_BYTE`, shared with the Phase 1 nudge).

import { protectedToolTagNumbers } from "../../features/magic-context/reclaim-protection";
import { TOKENS_PER_BYTE } from "./ctx-reduce-nudge";
import { estimateMessageTokens } from "./final-wire-token-estimate";
import { estimateTokens } from "./read-session-formatting";
import type { MessageLike, TagTarget } from "./tag-messages";

/** Reclaim target = fixedFloor + TARGET_FRACTION × (ceiling − fixedFloor). */
export const TARGET_FRACTION = 0.3;

/** Keep the newest `ceil(RESERVE × tierCount)` of T1/T2 as continuation context. */
export const TIER_RECENCY_RESERVE = 0.2;

/**
 * Don't bust the cache for a trivial reclaim. If the computed reclaim is at or
 * below this, the pass is a no-op (combined with the watermark, this prevents
 * force-band-to-94.9% oscillation).
 */
export const EMERGENCY_REARM_MIN_TOKENS = 2000;

/**
 * The selected candidates must together reclaim at least this many tokens, or
 * the pass is skipped. The gap check above only proves there is something to
 * close; it says nothing about what the candidates can actually win back. One
 * live session spent an hour at 100% context dropping one fresh tool result
 * per pass, 28 to 149 tokens each against a ~9,200-token gap, rewriting a
 * cached prefix of ~300K tokens every time.
 */
export const EMERGENCY_MIN_ACHIEVABLE_RECLAIM_TOKENS = EMERGENCY_REARM_MIN_TOKENS;

/**
 * The share of the usable window that work must free to justify a rewrite of
 * the cached prefix nobody asked for. Shared by the execute pass's own rebuild
 * and the drop at the window after an accepted reading.
 */
export const UNREQUESTED_REBUILD_MIN_WINDOW_SHARE = 0.02;

export type Tier = 1 | 2 | 3;

// Tier keys are matched against the normalized (lowercased, `mcp_`-stripped)
// tool name. Verified against the production tag corpus: stored `tool_name`
// values are bare (`read`, `edit`, `bash`, …) with no `mcp_` prefix; the strip
// is defensive insurance for environments that surface MCP-prefixed names.
const T1_TOOLS = new Set(["read", "todowrite", "task", "aft_outline", "aft_zoom"]);
const T2_TOOLS = new Set(["edit", "write", "apply_patch", "grep", "glob", "aft_search"]);

/** Normalize a stored tool name for tier matching. */
function normalizeToolName(toolName: string | null): string {
    if (!toolName) return "";
    let name = toolName.toLowerCase();
    if (name.startsWith("mcp_")) name = name.slice(4);
    return name;
}

/**
 * Classify a tool into its drop tier. T1 (keep longest) = navigation/structure
 * the agent re-uses; T2 (medium) = edit-class continuation context; T3 (drop
 * first) = everything else (the default — bash, ctx_reduce, inspect, web, …).
 */
export function resolveToolTier(toolName: string | null): Tier {
    const name = normalizeToolName(toolName);
    if (T1_TOOLS.has(name)) return 1;
    if (T2_TOOLS.has(name)) return 2;
    return 3;
}

/** Minimal tag shape the planner needs (subset of TagEntry, harness-agnostic). */
export interface EmergencyDropTag {
    tagNumber: number;
    type: "message" | "tool" | "file";
    status: "active" | "dropped" | "compacted";
    toolName: string | null;
    byteSize: number;
    /** Tool-arg bytes — `drop()` removes the invocation too, so these reclaim. */
    inputByteSize: number;
    reasoningByteSize: number;
    /** Provider-token observations from the current representation, never persisted raw tag counts. */
    servedTokens?: number;
    reclaimableTokens?: number;
    /**
     * Created after the provider reading the planner works from (the newest
     * step's output and text), so that reading never measured it: it adds to
     * the request this pass serves but is not subtracted from the reading.
     */
    sinceReading?: boolean;
    /**
     * Created after the request the provider refused (the person's next
     * message), so `refusedInputTokens` never counted it.
     */
    sinceRefusal?: boolean;
}

/**
 * Bytes a drop actually reclaims for a tool tag: output + invocation args +
 * preceding reasoning (the drop primitive removes all tool occurrences and
 * clears the thinking parts). Used for BOTH the fixedFloor tail sum and the
 * per-tag reclaim accumulator so they can never disagree (a mismatch is how
 * the planner under-evicts into overflow).
 */
function tagReclaimBytes(tag: EmergencyDropTag): number {
    return tag.byteSize + tag.inputByteSize + tag.reasoningByteSize;
}

export interface EmergencyDropPlan {
    /** Whether the caller should perform any drop this pass. */
    shouldDrop: boolean;
    /** Tool tag numbers to drop, in eviction order (T3→T2→T1, oldest-first). */
    tagNumbers: number[];
    recoveryOnlyTagNumbers?: readonly number[];
    /** Reclaim target in tokens (for logging). */
    reclaimTokens: number;
    /** Human-readable reason (no-op explanation or drop summary), for logs. */
    reason: string;
    /** Nothing is selected because dropping everything would still not make the request fit. */
    cannotFit?: true;
    /**
     * Nothing is selected although the request is above its target: what the
     * drops could remove does not reach it. Not set when the request is near
     * its target, when its size is unknown, or when this stay in the force band
     * already had its one batch of drops. Don't rely on it once the
     * provider has refused a request for its size: that refusal alone already
     * tells the caller to make room.
     */
    targetOutOfReach?: true;
}

export function estimateEmergencyDropReclaimTokens(tag: EmergencyDropTag): number {
    if (tag.reclaimableTokens !== undefined)
        return Number.isFinite(tag.reclaimableTokens) ? Math.max(0, tag.reclaimableTokens) : 0;
    return Math.round(tagReclaimBytes(tag) * TOKENS_PER_BYTE);
}

/**
 * Plan a tiered target-headroom emergency drop. Pure: returns the ordered set of
 * tool tag numbers to drop, a token target, and a reason; the caller applies them.
 *
 * fixedFloor is estimated as the provider input of the request this pass serves
 * (the last reading minus what this pass already removed) minus the measured
 * mass of the active tags that reading measured. Tags created after the reading
 * add to what this pass serves without lowering the floor.
 * Content with no observable token count remains in that fixed portion. This is
 * conservative reclaim planning, not proof that every remaining token is irreducible.
 *
 * The two tag sets serve DIFFERENT contracts and must not be conflated:
 * - `floorTags`: the ENTIRE active live-window tag set (all types, including
 *   non-droppable tool tags). Their served mass determines the estimated fixed floor. Passing a narrower set (e.g.
 *   tool-only) folds real conversation/reasoning tail into the "floor",
 *   raising the target and systematically under-evicting at the derived force band.
 * - `tags`: the evictable candidates — active tool tags whose drop target
 *   would actually reclaim bytes (caller pre-filters on `canDrop()` so no
 *   phantom tag is counted as reclaimed).
 */
type EmergencyDropInput = {
    /** Evictable candidates: active tool tags with a working drop target. */
    tags: readonly EmergencyDropTag[];
    protectedTools?: Readonly<Record<string, number>>;
    protectedToolTags?: ReadonlySet<number>;
    /**
     * FULL active live-window tag set (all types) — floor accounting only.
     * See the fixedFloor contract above.
     */
    floorTags: readonly EmergencyDropTag[];
    maxTag: number;
    /**
     * Union projection form: exact tag-number cutoff directly.
     * Coordinate space: tag-number space (number | null).
     * Empty-window behavior: branches on absent cutoff (null), applying no tag-number threshold.
     */
    protectedCutoff: number | null;
    /** Provider-proven or estimated pressure; at 95% only open arcs and exemplars survive. */
    usagePercentage?: number;
    currentTotalInputTokens: number;
    /**
     * Provider tokens that were in the request `currentTotalInputTokens`
     * measured but that this pass already removed before planning (queued
     * drops and the reasoning they took with them). The planner works on the
     * request this pass serves, so this mass is neither fixed floor nor
     * something left to reclaim. Zero when the caller does not measure it.
     */
    removedThisPassTokens?: number;
    /** ceiling = contextLimit × executeThreshold%. */
    ceilingTokens: number;
    /**
     * `last_emergency_input_sample` is retained as the pressure-episode latch:
     * zero means armed, non-zero means this force-band episode already had its
     * originating batch. The caller rearms on pressure exit or an independent
     * bust. There is deliberately no tag-number watermark because a scalar
     * cursor would exclude still-active lower-numbered tags after tiered drops.
     */
    priorInputSample: number;
    /** True while the persisted pressure-episode latch is non-zero. */
    hasPriorDrop: boolean;
    /**
     * True when another mutation already rewrites the cached prefix on this
     * pass. The selection then rides that rewrite for free, so the minimum
     * achievable reclaim does not apply.
     */
    passAlreadyPriced?: boolean;
    /**
     * What the planner needs to drop everything when the target is out of
     * reach (see `planWallDrop`). Without it, a fixed part above the ceiling
     * always skips.
     */
    wall?: EmergencyWall;
};

export interface EmergencyWall {
    /** The model's window minus the room kept for its reply. */
    usableWindowTokens: number;
    /**
     * How the provider itself showed the request is at the window. `reading`:
     * its own last reading on this model is at 95% or more, for a request it
     * accepted. `refusal`: it refused the previous request for its size, which
     * `refusedInputTokens` proves too. Null when it showed neither. A local
     * count or a percentage raised by a recovery flag proves nothing: either
     * can be wrong, and the results it would drop are gone from the request
     * for good.
     */
    provenBy: "reading" | "refusal" | null;
    /**
     * A person's own chat, not a subagent. There a summary can still make room
     * when a drop can't (see the refusal rule in `planEmergencyDrop`).
     */
    primary?: boolean;
}

export function planEmergencyDrop(
    input: EmergencyDropInput & { refusedInputTokens?: number },
): EmergencyDropPlan {
    const { refusedInputTokens } = input;
    if (
        refusedInputTokens === undefined ||
        !Number.isFinite(refusedInputTokens) ||
        refusedInputTokens <= 0
    )
        return planFromReading(input);

    // The failed request includes the newer results that the usage sample may
    // never have measured. A refusal also proves the recent-results protection
    // must yield; a previous drop in this episode must not block recovery.
    // Only what was added after the failed request (the next message) is newer
    // than its size: that content adds to the request this pass serves and must
    // not be taken off the fixed part.
    const recovery = planFromReading(
        {
            ...input,
            currentTotalInputTokens: refusedInputTokens,
            usagePercentage: Math.max(95, input.usagePercentage ?? 0),
            floorTags: input.floorTags.map((tag) => ({
                ...tag,
                sinceReading: tag.sinceRefusal === true,
            })),
            ...(input.wall ? { wall: { ...input.wall, provenBy: "refusal" } } : {}),
        },
        true,
    );
    // The refused size is our own count, so it can be wrong, and the two
    // mistakes don't cost the same. In a person's chat a summary can still make
    // room: keeping the results only makes the chat wait for it, while a drop
    // that doesn't make the request fit loses them for nothing. There, when even
    // dropping everything would not fit, nothing is dropped, whatever the older
    // reading says. After a subagent's pass nothing else makes room, and a wrong
    // "doesn't fit" would end an agent that could go on, so there the count only
    // ever adds drops to those the reading already justifies.
    if (recovery.cannotFit && input.wall?.primary)
        return { ...recovery, reason: `provider size refusal: ${recovery.reason}` };
    const usual = planFromReading(input);
    const alreadySelected = new Set(usual.tagNumbers);
    const extra = recovery.tagNumbers.filter((tag) => !alreadySelected.has(tag));
    if (extra.length === 0)
        return usual.shouldDrop
            ? usual
            : { ...usual, reason: `provider size refusal: ${recovery.reason}` };

    return {
        shouldDrop: true,
        tagNumbers: [...usual.tagNumbers, ...extra],
        recoveryOnlyTagNumbers: extra,
        reclaimTokens: Math.max(usual.reclaimTokens, recovery.reclaimTokens),
        reason: `provider size refusal: ${extra.length} additional tags; ${recovery.reason}`,
    };
}

export function* tagsInEmergencyDropOrder<T extends { tagNumber: number }>(
    tags: readonly T[],
    plan: EmergencyDropPlan,
): Iterable<T> {
    const selected = new Set(plan.tagNumbers);
    // The last tool result must stay to keep the request user-terminated,
    // along with its call and arguments. Applying extra drops first could
    // make a usual drop keep arguments the release would have removed.
    const extra = plan.recoveryOnlyTagNumbers && new Set(plan.recoveryOnlyTagNumbers);
    for (const tag of tags) {
        if (selected.has(tag.tagNumber) && !extra?.has(tag.tagNumber)) yield tag;
    }
    if (extra) {
        for (const tag of tags) if (extra.has(tag.tagNumber)) yield tag;
    }
}

/** `refused`: `currentTotalInputTokens` is the size of a request the provider refused, not a reading. */
function planFromReading(input: EmergencyDropInput, refused = false): EmergencyDropPlan {
    const {
        tags,
        floorTags,
        currentTotalInputTokens,
        ceilingTokens,
        priorInputSample,
        hasPriorDrop,
    } = input;

    const noop = (reason: string): EmergencyDropPlan => ({
        shouldDrop: false,
        tagNumbers: [],
        reclaimTokens: 0,
        reason,
    });
    const missed = (reason: string): EmergencyDropPlan => ({
        ...noop(reason),
        targetOutOfReach: true,
    });

    // Guard: unknown / not-yet-resolved context limit → skip (the 95% block is
    // the backstop). Never guess a limit.
    if (!Number.isFinite(ceilingTokens) || ceilingTokens <= 0) {
        return noop("unknown-ceiling");
    }
    if (!Number.isFinite(currentTotalInputTokens) || currentTotalInputTokens <= 0) {
        return noop("unknown-usage");
    }

    // A force-band LEVEL is not a new application EDGE. Once an emergency batch
    // has acted in this pressure episode, fresh provider samples must not release
    // one newly-unprotected tag per execute pass. The caller clears the persisted
    // latch only after pressure exits or when another mutation has already priced
    // the pass, allowing the whole accumulated set to ride that independent bust.
    const absoluteEmergency = (input.usagePercentage ?? 0) >= 95;
    if (hasPriorDrop && !absoluteEmergency) {
        return noop(
            `pressure-episode-latched (prior sample ${priorInputSample}; awaiting exit or independent bust)`,
        );
    }

    // fixedFloor from the FULL active live-window content (floorTags — see the
    // contract above). The evictable `tags` set stays tool-only+canDrop so every
    // selected tag below actually reclaims its bytes; the floor sum deliberately
    // includes everything else (message text, files, reasoning, non-droppable
    // tools) because those bytes are on the wire and NOT irreducible prefix.
    //
    // The provider's reading measured the previous request. Tags created after
    // it (the newest step's output and text) are not part of that reading, so
    // only the tags present at the reading are subtracted from it; the newer
    // ones only add to what this pass serves.
    let tailTokens = 0;
    let newerTailTokens = 0;
    for (const tag of floorTags) {
        if (tag.status !== "active") continue;
        const tokens = tag.servedTokens ?? estimateEmergencyDropReclaimTokens(tag);
        if (tag.sinceReading) newerTailTokens += tokens;
        else tailTokens += tokens;
    }
    // `floorTags` is the active set after this pass's own earlier drops. Take
    // those drops off the reading first, so the floor and the active mass
    // subtracted from it describe the same request: the one this pass serves.
    // Otherwise everything the pass just dropped is counted as fixed overhead,
    // and a pass that has already shrunk the request far below the ceiling
    // skips as if tool drops could never reach it.
    //
    // The removed mass comes out of the floor only: at most what the reading
    // holds beyond the active tags it measured. A reading too small to hold
    // even those tags does not describe this request (a test that sets usage
    // directly, or a usage sample taken in other units than the local count):
    // it keeps today's meaning, the size the planner works against, with a
    // fixed floor of zero.
    const removedMeasured = Math.max(input.removedThisPassTokens ?? 0, 0);
    // Floor, served size and gap of one accounting. `newerInReading` says
    // whether the tags newer than the reading are treated as part of it.
    const account = (newerInReading: boolean) => {
        const measuredTail = newerInReading ? tailTokens + newerTailTokens : tailTokens;
        const removed = Math.min(
            removedMeasured,
            Math.max(currentTotalInputTokens - measuredTail, 0),
        );
        const floor = Math.max(currentTotalInputTokens - removed - measuredTail, 0);
        const served =
            currentTotalInputTokens >= measuredTail
                ? currentTotalInputTokens - removed + (newerInReading ? 0 : newerTailTokens)
                : currentTotalInputTokens;
        const target = floor + TARGET_FRACTION * Math.max(ceilingTokens - floor, 0);
        return { removed, floor, served, reclaim: Math.round(served - target) };
    };
    let accounting = account(false);
    let olderAccounting = false;
    // Tool drops cannot repair oversized fixed overhead, so a floor above the
    // ceiling skips the pass (below). Content that arrived after the reading
    // is not overhead, though: it is what pushed the request past the reading,
    // and at 95% or more the newest results are candidates and the refusal
    // path waits if they stay. There a floor that exceeds the ceiling only
    // because the newer tags are left out of it falls back to the older
    // accounting, which treats them as part of the reading, so a request
    // those drops would make fit is never refused for keeping them. After a
    // refusal the newer tags are the next message, which no drop removes and
    // which the refused size certainly didn't hold.
    if (!refused && accounting.floor > ceilingTokens && absoluteEmergency && newerTailTokens > 0) {
        const older = account(true);
        if (older.floor <= ceilingTokens) {
            accounting = older;
            olderAccounting = true;
        }
    }
    const { removed: removedThisPass, floor: fixedFloor, served: servedInputTokens } = accounting;
    const reclaimTokens = accounting.reclaim;
    const servedNote =
        removedMeasured > 0 || newerTailTokens > 0
            ? `, served≈${Math.round(servedInputTokens)} after ≈${Math.round(removedThisPass)} removed this pass${removedThisPass < removedMeasured ? ` (≈${Math.round(removedMeasured)} measured)` : ""}${newerTailTokens > 0 ? `, ≈${Math.round(newerTailTokens)} newer than the reading${olderAccounting ? " (counted in the reading)" : ""}` : ""}`
            : "";
    // Tool drops cannot repair oversized fixed overhead. Preserve the working
    // results and leave admission to the overflow/refusal path, even on a pass
    // whose cache rewrite is already priced by another mutation. The one
    // exception is a request at the window itself that dropping everything
    // would make fit (planWallDrop).
    if (fixedFloor > ceilingTokens) {
        const outOfReach = `fixed floor ≈${Math.round(fixedFloor)} already exceeds ceiling ${Math.round(ceilingTokens)}: tool drops cannot reach the target${servedNote}`;
        if (!input.wall?.provenBy || !absoluteEmergency) return missed(outOfReach);
        return planWallDrop(input, {
            usableWindowTokens: input.wall.usableWindowTokens,
            refused: input.wall.provenBy === "refusal",
            servedTokens: servedInputTokens,
            outOfReach,
        });
    }

    // The fixed part leaves room, but the message sent after a refusal can be
    // too long for any drop to make the request fit.
    if (refused && input.wall?.primary && input.wall.usableWindowTokens > 0) {
        const everything = dropEverything(input, servedInputTokens);
        if (!everything.fits) return { ...noop(everything.wouldNotFit), cannotFit: true };
    }

    // Already at/under target, or reclaim too small to justify a cache bust.
    if (reclaimTokens <= EMERGENCY_REARM_MIN_TOKENS) {
        return noop(
            `reclaim<=min (${reclaimTokens} <= ${EMERGENCY_REARM_MIN_TOKENS}; floor≈${Math.round(fixedFloor)}${servedNote})`,
        );
    }

    // Union projection form: exact tag-number cutoff directly.
    // Coordinate space: tag-number space (number | null).
    // Empty-window behavior: branches on absent cutoff (null), applying no tag-number threshold.
    // At >=95%, the token window and newest-3 minimum yield (parity with #423).
    const cutoff = input.protectedCutoff;
    const windowYields = absoluteEmergency;

    // Below 95%, reserve the newest ceil(20%) of T1/T2 as continuation context.
    // At absolute emergency pressure, only open arcs and ctx_reduce exemplars remain protected.
    const tierActive: Record<1 | 2, number[]> = { 1: [], 2: [] };
    for (const tag of tags) {
        if (tag.status !== "active" || tag.type !== "tool") continue;
        const tier = resolveToolTier(tag.toolName);
        if (tier === 1 || tier === 2) tierActive[tier].push(tag.tagNumber);
    }
    const reserved = new Set<number>();
    for (const tier of [1, 2] as const) {
        const nums = tierActive[tier];
        if (nums.length === 0) continue;
        nums.sort((a, b) => b - a); // newest first
        const reserveCount = absoluteEmergency ? 0 : Math.ceil(TIER_RECENCY_RESERVE * nums.length);
        for (let i = 0; i < reserveCount && i < nums.length; i++) {
            reserved.add(nums[i]);
        }
    }

    // Protect the same newest ctx_reduce exemplars even though resolveToolTier
    // classifies them as T3. This is safe without changing the target math:
    // fixedFloor above derives from every active floor tag, so removing candidates
    // changes neither the floor nor the target (panel-verified emergency interaction).
    const protectedTags =
        input.protectedToolTags ?? protectedToolTagNumbers(floorTags, input.protectedTools);

    // Build evictable candidates per tier. Only active tags are eligible, so a
    // tag dropped on a prior pass (now status!=='active') is never re-selected —
    // that, plus the input-sample latch above, is the full idempotence story.
    const byTier: Record<Tier, EmergencyDropTag[]> = { 1: [], 2: [], 3: [] };
    for (const tag of tags) {
        if (tag.status !== "active" || tag.type !== "tool") continue;

        // Window protection check:
        // When window yields (>=95%), window does not protect tags.
        // Below 95%:
        // If cutoff is present (non-null), tool tags with tag_number >= cutoff are protected.
        // If cutoff is ABSENT (null), branch explicitly on absence and apply NO tag-number threshold!
        if (!windowYields) {
            if (cutoff !== null) {
                if (tag.tagNumber >= cutoff) continue;
            } else {
                // Branch: cutoff is absent (empty window) -> apply no tag-number threshold
            }
        }

        if (protectedTags.has(tag.tagNumber)) continue;
        const tier = resolveToolTier(tag.toolName);
        if ((tier === 1 || tier === 2) && reserved.has(tag.tagNumber)) continue;
        byTier[tier].push(tag);
    }

    // Walk T3 → T2 → T1, oldest-first within tier, until reclaim met.
    const selected: number[] = [];
    let reclaimed = 0;
    outer: for (const tier of [3, 2, 1] as const) {
        const group = byTier[tier];
        group.sort((a, b) => a.tagNumber - b.tagNumber); // oldest first
        for (const tag of group) {
            selected.push(tag.tagNumber);
            // Match the floor's tagReclaimBytes exactly: drop() removes output +
            // invocation args + preceding reasoning, so all three reclaim.
            reclaimed += estimateEmergencyDropReclaimTokens(tag);
            if (reclaimed >= reclaimTokens) break outer;
        }
    }

    if (selected.length === 0) {
        // No cache rewrite occurred; the caller leaves the episode armed so
        // later completed outputs can form a batch.
        return missed("no-candidates");
    }

    // Price the selection before committing it. Skipping leaves the episode
    // armed, so the candidates can still ride a later rewrite.
    if (!input.passAlreadyPriced && reclaimed < EMERGENCY_MIN_ACHIEVABLE_RECLAIM_TOKENS) {
        return missed(
            `achievable reclaim below minimum (${selected.length} tags, reclaim≈${Math.round(reclaimed)} < ${EMERGENCY_MIN_ACHIEVABLE_RECLAIM_TOKENS} against gap ${reclaimTokens})`,
        );
    }

    return {
        shouldDrop: true,
        tagNumbers: selected,
        reclaimTokens,
        reason: `tiered drop: ${selected.length} tags, reclaim≈${reclaimed}/${reclaimTokens} tokens (floor≈${fixedFloor}, ceiling=${Math.round(ceilingTokens)}${servedNote})`,
    };
}

/** What is left of the request this pass serves once every candidate is dropped. */
function dropEverything(input: EmergencyDropInput, servedTokens: number) {
    const usableWindowTokens = input.wall?.usableWindowTokens ?? 0;
    const protectedTags =
        input.protectedToolTags ?? protectedToolTagNumbers(input.floorTags, input.protectedTools);
    const tags = input.tags
        .filter(
            (tag) =>
                tag.status === "active" && tag.type === "tool" && !protectedTags.has(tag.tagNumber),
        )
        .sort(
            (a, b) =>
                resolveToolTier(b.toolName) - resolveToolTier(a.toolName) ||
                a.tagNumber - b.tagNumber,
        );
    let reclaimed = 0;
    for (const tag of tags) reclaimed += estimateEmergencyDropReclaimTokens(tag);
    const afterDrop = Math.round(servedTokens - reclaimed);
    const numbers = `reclaim≈${Math.round(reclaimed)}, request≈${afterDrop} after the drop, usable window ${Math.round(usableWindowTokens)}`;
    return {
        /** In the planner's usual order. All of them go, so nothing depends on it. */
        tags,
        reclaimed,
        fits: afterDrop < usableWindowTokens,
        numbers,
        wouldNotFit: `dropping all ${tags.length} tags would not make it fit (${numbers})`,
    };
}

/**
 * The plan for a request at the window whose fixed part is above the ceiling.
 * The usual target is out of reach, but between the ceiling and the window
 * there is still room, so the session can go on if its old tool output leaves.
 *
 * It drops every candidate, because no smaller target exists here: a partial
 * drop would be back at the window a step or two later and rewrite the
 * provider's cache each time. It drops nothing unless the request then fits,
 * so results are never lost for a request that is refused anyway. The
 * candidates and their order are those of any plan at 95%: open tool calls
 * never reach `tags`, and the protected tools stay.
 */
function planWallDrop(
    input: EmergencyDropInput,
    request: {
        usableWindowTokens: number;
        /** The provider refused the previous request, not only read it at 95%. */
        refused: boolean;
        servedTokens: number;
        outOfReach: string;
    },
): EmergencyDropPlan {
    const { usableWindowTokens, refused, servedTokens, outOfReach } = request;
    const skip = (why: string): EmergencyDropPlan => ({
        shouldDrop: false,
        tagNumbers: [],
        reclaimTokens: 0,
        reason: `${outOfReach}; ${why}`,
        targetOutOfReach: true,
    });
    if (!Number.isFinite(usableWindowTokens) || usableWindowTokens <= 0)
        return skip("usable window unknown");
    const {
        tags: candidates,
        reclaimed,
        fits,
        numbers,
        wouldNotFit,
    } = dropEverything(input, servedTokens);
    if (candidates.length === 0) return skip("no-candidates");
    if (!fits) return { ...skip(wouldNotFit), cannotFit: true };
    // After a refusal, a request still over the window needs the drop, however
    // small. After a reading, the provider has just accepted a request of this
    // size, so a drop must free enough to matter, even on a pass that rewrites
    // the prefix anyway: otherwise the session loses a tool result (an image,
    // say) for a few tokens and is back at the window on its next step.
    const minimum = refused
        ? !input.passAlreadyPriced && servedTokens < usableWindowTokens
            ? EMERGENCY_MIN_ACHIEVABLE_RECLAIM_TOKENS
            : 0
        : Math.max(
              EMERGENCY_MIN_ACHIEVABLE_RECLAIM_TOKENS,
              usableWindowTokens * UNREQUESTED_REBUILD_MIN_WINDOW_SHARE,
          );
    if (reclaimed < minimum)
        return skip(
            `achievable reclaim below minimum (${candidates.length} tags, reclaim≈${Math.round(reclaimed)} < ${Math.round(minimum)})`,
        );
    return {
        shouldDrop: true,
        tagNumbers: candidates.map((tag) => tag.tagNumber),
        reclaimTokens: Math.round(reclaimed),
        reason: `drop at the window: all ${candidates.length} tags; ${outOfReach}; ${numbers}`,
    };
}

/** Count current content and the planned replacement without mutating either cached representation. */
export function measureEmergencyTag<T extends EmergencyDropTag>(
    tag: T,
    target: TagTarget | undefined,
    calibration: { toolsRatio: number; proseRatio: number },
    skeleton: boolean,
    toolTokenDeltas?: ReadonlyMap<unknown, number>,
): T & EmergencyDropTag {
    const observation = target?.measureReclaim?.(skeleton);
    if (observation) {
        const before =
            toolsAfterBudget(observation.beforeTools, target, toolTokenDeltas) *
                calibration.toolsRatio +
            observation.beforeProse * calibration.proseRatio;
        const after =
            observation.afterTools * calibration.toolsRatio +
            observation.afterProse * calibration.proseRatio;
        return { ...tag, servedTokens: before, reclaimableTokens: Math.max(0, before - after) };
    }
    const content = target?.getContent?.();
    const served = content
        ? estimateTokens(content) *
          (tag.type === "tool" ? calibration.toolsRatio : calibration.proseRatio)
        : 0;
    // No replacement observation means no reclaim credit; original byte_size may describe unserved content.
    return { ...tag, servedTokens: served, reclaimableTokens: 0 };
}

/** Mark a tag created after the provider reading or after the refused request. */
export function markNewerThanReadings<T extends EmergencyDropTag>(
    tag: T,
    newer: { sinceReading?: ReadonlySet<number>; newestRefusedTag?: number },
): T {
    const sinceReading = newer.sinceReading?.has(tag.tagNumber) === true;
    const sinceRefusal =
        newer.newestRefusedTag !== undefined && tag.tagNumber > newer.newestRefusedTag;
    if (!sinceReading && !sinceRefusal) return tag;
    return {
        ...tag,
        ...(sinceReading ? { sinceReading } : {}),
        ...(sinceRefusal ? { sinceRefusal } : {}),
    };
}

type EmergencyCalibration = { toolsRatio: number; proseRatio: number };

export interface EmergencyWireProjection {
    inputTokens: number;
    toolTokenDeltas: ReadonlyMap<unknown, number>;
}

function toolsAfterBudget(
    tokens: number,
    target: TagTarget | undefined,
    deltas: ReadonlyMap<unknown, number> | undefined,
): number {
    if (!deltas || !target?.mutationParts) return tokens;
    for (const { part } of target.mutationParts) tokens += deltas.get(part) ?? 0;
    return Math.max(0, tokens);
}

/**
 * What the tagged content of a request served, taken before a pass removes
 * anything, so the emergency planner can later tell how much of the provider's
 * last reading the same pass has already removed.
 */
export interface EmergencyServedSnapshot {
    /** Served provider tokens of each active tag's content, by tag number. */
    readonly tags: ReadonlyMap<number, { type: EmergencyDropTag["type"]; tokens: number }>;
    /**
     * Served provider tokens of each reasoning part that a drop of one of those
     * tags takes off the request. Kept per part because several tool calls can
     * share one thinking block, which must be counted once.
     */
    readonly reasoning: ReadonlyMap<unknown, number>;
}

function servedTagTokens(
    tag: Pick<EmergencyDropTag, "type">,
    target: TagTarget | undefined,
    calibration: EmergencyCalibration,
    toolTokenDeltas?: ReadonlyMap<unknown, number>,
): number {
    const observation = target?.measureReclaim?.(false);
    if (observation)
        return (
            toolsAfterBudget(observation.beforeTools, target, toolTokenDeltas) *
                calibration.toolsRatio +
            observation.beforeProse * calibration.proseRatio
        );
    const content = target?.getContent?.();
    return content
        ? estimateTokens(content) *
              (tag.type === "tool" ? calibration.toolsRatio : calibration.proseRatio)
        : 0;
}

function servedReasoningTokens(part: unknown, calibration: EmergencyCalibration): number {
    // A neutralized part is an empty text part by now, so it counts zero.
    const counted = estimateMessageTokens({
        info: { id: "emergency-served-mass", role: "assistant" },
        parts: [part],
    } as MessageLike);
    return (
        counted.conversation * calibration.proseRatio + counted.toolCall * calibration.toolsRatio
    );
}

/**
 * Measure the given tags' served content before this pass's first removal.
 * `servedMessages` must hold only the parts the request will still carry once
 * the pass replays its earlier decisions: a reasoning part an earlier pass
 * already stripped (and that the end of this pass strips again) is not on the
 * request, so a drop that neutralizes it now removes nothing.
 */
export function snapshotEmergencyServedMass(
    tags: readonly Pick<EmergencyDropTag, "tagNumber" | "type" | "status">[],
    targets: ReadonlyMap<number, TagTarget>,
    calibration: EmergencyCalibration,
    servedMessages: readonly MessageLike[],
    toolTokenDeltas?: ReadonlyMap<unknown, number>,
): EmergencyServedSnapshot {
    const servedParts = new Set<unknown>();
    for (const message of servedMessages) for (const part of message.parts) servedParts.add(part);
    const tagTokens = new Map<number, { type: EmergencyDropTag["type"]; tokens: number }>();
    const reasoning = new Map<unknown, number>();
    for (const tag of tags) {
        if (tag.status !== "active") continue;
        const target = targets.get(tag.tagNumber);
        tagTokens.set(tag.tagNumber, {
            type: tag.type,
            tokens: servedTagTokens(tag, target, calibration, toolTokenDeltas),
        });
        for (const part of target?.dropReasoningParts ?? []) {
            if (!servedParts.has(part) || reasoning.has(part)) continue;
            reasoning.set(part, servedReasoningTokens(part, calibration));
        }
    }
    return { tags: tagTokens, reasoning };
}

/**
 * Tag numbers created after the provider reading the emergency planner works
 * from. The reading measured the request whose reply is the newest assistant
 * message with content, so that message and everything after it (its tool
 * results, a new user message) are newer than the reading. A tag counts as
 * newer when any part it edits lies there. Messages are matched by their
 * `info` object, which both hosts keep stable for a pass (Pi's transcript
 * builds a fresh part list on every read, so parts can't be matched by
 * identity there). Works on OpenCode's messages and on Pi's transcript.
 */
export function tagsSinceReading(
    messages: readonly { info: { role?: string }; parts: readonly unknown[] }[],
    targets: ReadonlyMap<number, TagTarget>,
): Set<number> {
    let boundary = messages.length - 1;
    while (
        boundary >= 0 &&
        !(
            messages[boundary]?.info.role === "assistant" &&
            (messages[boundary]?.parts.length ?? 0) > 0
        )
    )
        boundary -= 1;
    const since = new Set<number>();
    if (boundary < 0) return since;
    const newerInfos = new Set<unknown>(messages.slice(boundary).map((message) => message.info));
    for (const [tagNumber, target] of targets) {
        const parts = target.mutationParts;
        const newer =
            parts && parts.length > 0
                ? parts.some(({ message }) => newerInfos.has(message.info))
                : target.message !== undefined && newerInfos.has(target.message.info);
        if (newer) since.add(tagNumber);
    }
    return since;
}

/**
 * Provider tokens of snapshot content that is no longer served: tags dropped
 * (or cut down to a skeleton) since the snapshot, and the reasoning those drops
 * took off the request. `measuredNow` holds tags already measured on the
 * current request, which are reused instead of measured again.
 */
export function emergencyServedMassRemovedSince(
    snapshot: EmergencyServedSnapshot,
    targets: ReadonlyMap<number, TagTarget>,
    calibration: EmergencyCalibration,
    measuredNow: ReadonlyMap<number, { servedTokens?: number }> = new Map(),
): number {
    let removed = 0;
    for (const [tagNumber, before] of snapshot.tags) {
        const now =
            measuredNow.get(tagNumber)?.servedTokens ??
            servedTagTokens(before, targets.get(tagNumber), calibration);
        removed += Math.max(before.tokens - now, 0);
    }
    for (const [part, before] of snapshot.reasoning) {
        removed += Math.max(before - servedReasoningTokens(part, calibration), 0);
    }
    return removed;
}
