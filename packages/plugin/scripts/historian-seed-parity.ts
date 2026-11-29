import { REFERENCE_SEEDS } from "../src/hooks/magic-context/reference-seeds.generated";

// The runner deliberately still serves the unanchored corpus. Normalize only
// whole fact bullets inside seed examples, never the rest of a rendered prompt.
export function withoutExampleFactAnchors(examples: string, onAnchor?: () => void): string {
    return examples.replace(/<facts>\n[\s\S]*?\n<\/facts>/g, (facts) =>
        facts.replace(/^\* (.*)$/gm, (_, bullet: string) => {
            const anchor = /^\[at_compartment=[1-9][0-9]*\] /.exec(bullet);
            if (!anchor) throw new Error(`invalid historian seed fact anchor: ${bullet}`);
            onAnchor?.();
            return `* ${bullet.slice(anchor[0].length)}`;
        }),
    );
}

export function assertExampleFactAnchorCount(): void {
    let count = 0;
    for (const { block } of REFERENCE_SEEDS) withoutExampleFactAnchors(block, () => count++);
    if (count !== 123) throw new Error(`expected 123 historian seed fact anchors, got ${count}`);
}

export function withoutPromptExampleFactAnchors(prompt: string, seedExamples: string): string {
    return seedExamples ? prompt.replace(seedExamples, withoutExampleFactAnchors(seedExamples)) : prompt;
}
