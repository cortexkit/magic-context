import type { ContextDatabase } from "../../features/magic-context/storage";
import { updateTagMessageId } from "../../features/magic-context/storage";
import {
    type TagAssignmentEdit,
    TagAssignmentMap,
    type Tagger,
} from "../../features/magic-context/tagger";

type TaggableContentType = "message" | "file";

interface ScopedAssignment {
    tagNumber: number;
    contentId: string;
    partIndex: number;
}

interface AssignmentGroup {
    entries: Map<string, ScopedAssignment>;
    sorted?: ScopedAssignment[];
}

interface ParsedContentId {
    messageId: string;
    type: TaggableContentType;
    partIndex: number;
}

export interface ExistingTagResolver {
    close(): void;
    resolve: (
        messageId: string,
        type: TaggableContentType,
        currentContentId: string,
        ordinal: number,
        options?: { accept?: (tagNumber: number) => boolean },
    ) => number | undefined;
    /** Whether `resolve` has a tag to offer for this part. Binds and claims nothing. */
    hasTag: (
        messageId: string,
        type: TaggableContentType,
        currentContentId: string,
        ordinal: number,
    ) => boolean;
}

function parseScopedContentId(contentId: string): ParsedContentId | null {
    const match = /^(.*):(p|file)(\d+)$/.exec(contentId);
    if (!match) return null;

    return {
        messageId: match[1],
        type: match[2] === "file" ? "file" : "message",
        partIndex: Number.parseInt(match[3], 10),
    };
}

class ScopedAssignments {
    private readonly groups = new Map<
        string,
        Partial<Record<TaggableContentType, AssignmentGroup>>
    >();

    constructor(assignments: ReadonlyMap<string, number>) {
        for (const [key, tag] of assignments) this.apply({ key, tag });
    }

    apply(edit: TagAssignmentEdit): void {
        const contentId = edit.key;
        if (contentId === undefined) {
            this.groups.clear();
            return;
        }
        const parsed = parseScopedContentId(contentId);
        if (!parsed) return;
        let owner = this.groups.get(parsed.messageId);
        if (!owner) {
            if (edit.tag === undefined) return;
            owner = {};
            this.groups.set(parsed.messageId, owner);
        }
        let group = owner[parsed.type];
        if (!group) {
            if (edit.tag === undefined) return;
            group = { entries: new Map() };
            owner[parsed.type] = group;
        }
        if (edit.tag === undefined) group.entries.delete(contentId);
        else
            group.entries.set(contentId, {
                tagNumber: edit.tag,
                contentId,
                partIndex: parsed.partIndex,
            });
        group.sorted = undefined;
    }

    at(
        messageId: string,
        type: TaggableContentType,
        ordinal: number,
    ): ScopedAssignment | undefined {
        const group = this.groups.get(messageId)?.[type];
        if (!group || ordinal >= group.entries.size) return undefined;
        // A stable sort keeps map insertion order for legacy IDs such as p01 and p1.
        group.sorted ??= [...group.entries.values()].sort(
            (left, right) => left.partIndex - right.partIndex,
        );
        return group.sorted[ordinal];
    }
}

export function createExistingTagResolver(
    sessionId: string,
    tagger: Tagger,
    db: ContextDatabase,
): ExistingTagResolver {
    const assignments = tagger.getAssignments(sessionId);
    let cachedAssignmentSize = -1;
    let cachedScopedAssignments: ScopedAssignments | undefined;
    const edits: TagAssignmentEdit[] = [];
    const record = (edit: TagAssignmentEdit) => edits.push(edit);
    const usedTagNumbers = new Set<number>();
    // Content ids of parts this pass has already resolved. Each one is the live
    // identity of a part whose tag is already decided (an exact hit, a fallback
    // rebind, or a fresh tag allocated by the caller after a miss), so its
    // binding must never be offered as the fallback for a later part.
    const claimedContentIds = new Set<string>();

    function getScopedAssignments(): ScopedAssignments {
        if (!cachedScopedAssignments) {
            cachedScopedAssignments = new ScopedAssignments(assignments);
            if (assignments instanceof TagAssignmentMap) assignments.listeners.add(record);
            cachedAssignmentSize = assignments.size;
        } else if (cachedAssignmentSize !== assignments.size) {
            // Same-size rebinds update exact lookup without shifting ordinal
            // candidates. Refresh those candidates when the assignment count changes.
            if (assignments instanceof TagAssignmentMap) {
                for (const edit of edits) cachedScopedAssignments.apply(edit);
                edits.length = 0;
            } else {
                cachedScopedAssignments = new ScopedAssignments(assignments);
            }
            cachedAssignmentSize = assignments.size;
        }

        return cachedScopedAssignments;
    }

    return {
        close() {
            if (assignments instanceof TagAssignmentMap) assignments.listeners.delete(record);
        },
        hasTag: (messageId, type, currentContentId, ordinal) =>
            assignments.has(currentContentId) ||
            getScopedAssignments().at(messageId, type, ordinal) !== undefined,
        resolve(messageId, type, currentContentId, ordinal, options) {
            const accept = options?.accept ?? (() => true);
            claimedContentIds.add(currentContentId);
            const exactTagId = assignments.get(currentContentId);
            if (exactTagId !== undefined && accept(exactTagId)) {
                usedTagNumbers.add(exactTagId);
                return exactTagId;
            }

            const fallback = getScopedAssignments().at(messageId, type, ordinal);
            // The scoped view can include newly allocated tags that were not yet
            // added to usedTagNumbers. A claimed part already owns its tag.
            if (
                !fallback ||
                usedTagNumbers.has(fallback.tagNumber) ||
                claimedContentIds.has(fallback.contentId) ||
                !accept(fallback.tagNumber)
            ) {
                return undefined;
            }

            updateTagMessageId(db, sessionId, fallback.tagNumber, currentContentId);
            tagger.unbindTag(sessionId, fallback.contentId);
            tagger.bindTag(sessionId, currentContentId, fallback.tagNumber);
            usedTagNumbers.add(fallback.tagNumber);
            return fallback.tagNumber;
        },
    };
}
