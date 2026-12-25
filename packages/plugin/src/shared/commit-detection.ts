// Historian labels, commit clusters and both note reminders look for a mention
// in ONE assistant text part. A mention is not proof of a successful git command.

// Keep the existing action vocabulary: "hash" and "sha" alone are not actions.
export const COMMIT_VERB_PATTERN =
    /\b(?:commit(?:ted|ting|s)?|cherry-?pick(?:ed|ing|s)?|merge[ds]?|merging|rebas(?:e|ed|es|ing))\b/i;

// Don't take a short hash out of a name or path. A sentence-final period may
// precede closing quotes, brackets or Markdown bold markers.
const SHORT_HASH = /(?<![\p{L}\p{M}\p{N}_./\\@#-])[0-9a-f]{7,12}(?![\p{L}\p{M}\p{N}_/\\@#-])/giu;
const SENTENCE_END = /^\.[\p{Pe}\p{Pf}"'`]*(?:\*\*)?(?:\s|$)/u;

export function* commitHashMentions(text: string): Generator<string> {
    if (!COMMIT_VERB_PATTERN.test(text)) return;
    for (const match of text.matchAll(SHORT_HASH)) {
        const hash = match[0];
        if (!/[a-f]/i.test(hash)) continue; // Counts and dates are more common than numeric hashes.
        const end = match.index + hash.length;
        if (text[end] === "." && !SENTENCE_END.test(text.slice(end))) continue;
        yield hash.toLowerCase();
    }
}

export function textMentionsRecentCommit(text: string): boolean {
    return !commitHashMentions(text).next().done;
}
