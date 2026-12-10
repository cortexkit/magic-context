# The memory keeper's prompt, compared with the prompt the bench measured

The keeper's prompt (`profiles/memory-swe/prompts/dreamer/keeper/` and the frames `frames/dreamer/keeper.input.md` and `keeper.output-contract.md`) is the prompt the keeper bench scored, persona 26 (`persona-26/` in this folder, a byte copy of the bench's lab persona), with only the changes listed here. A test compares the two through these changes, so any other difference is a test failure. Prompt text is written by the module's owner; a builder who needs a sentence changed stops and asks.

## Where the bench's text went

- `PERSONA.md` (after its front matter) is `system.md`.
- `first-message.md` is split: everything up to and including the memories is the input frame, with `⟦context⟧` and `⟦memories⟧` where the bench had `{{ context_text }}` and `{{ memories_text }}`; its last sentence is the output-contract frame. `user.md` places the input frame and then the contract frame, so the first message has the bench's bytes.
- The pack uses no template syntax, so the bench's `{% if tools.X %}` blocks are written out: production always offers `memory_search`, `history_search`, `history_read`, the reader and `git_read`, so their paragraphs are plain text.
- The tool guidance that other modules supply at run time (the reader's guide from AFT, and sidekick's from prefrontal when sidekick is offered) is the fill `⟦keeper.tools⟧`, at the place where the bench put prefrontal's guide. The bench put AFT's guide inside the reader paragraph; it now comes first inside `⟦keeper.tools⟧`, followed by prefrontal's.

## The changes

1. **`life` is removed** from both places: the "Two more facts about each memory" section (now "One more fact about each memory", `proof` only) and the list of fields under "Answering".
2. **End conditions.** The `end` verdict asks for `until` (the event, in a few words) and `until_date` when the date is known, instead of putting the event in `note`; "Answering" names both fields. A new paragraph before "Verdicts" tells the keeper what to do with a memory that shows `Until:`.
3. **Restored memories.** A new paragraph before "Verdicts" tells the keeper what a memory that shows `Restored:` means.
4. **Lines.** The bench's paragraph naming `master/` and `module/` is reworded for any number of lines, with the fill `⟦keeper.lines⟧` (the line folders, for example "`master/` and `module/`"). The "Answering" sentence on `ref` and the confidence question and `note` example that named the bench's lines say "a line" and "another line" instead.
5. **Tracked files.** The bench's paragraph about folders git ignores is replaced by a paragraph saying the folders hold the files git tracks, submodules included, and that a document or script that is not found may be outside git (`unsure`, not `retire`). The "Not found is only as wide as the search" rule is reworded to match.
6. **Sidekick's checkouts** are named by line. This is in the tool guidance at run time, not in the pack text.
7. **History scope.** Production history is unlabelled (no `session` field, no legend); history refs stay opaque (`sN:range`, or `range` when the scope holds one session). The bench's prompt text never named either, so no sentence changed for this.

## Text that the module renders around the prompt

The memory blocks are rendered by the lab's renderer. Production adds two lines to a block, right after `Last confirmed:`, worded exactly:

- `Until: <condition>` and, when a date is stored, `Until date: <YYYY-MM-DD>`;
- `Restored: <YYYY-MM-DD>, by the project's main agent`.

A block without either renders as in the bench, except one line: production omits the bench's `Linked files:` line, because the keeper does not read the old mapping data (mapping no longer runs, so links would go stale). Bench mode keeps it.
