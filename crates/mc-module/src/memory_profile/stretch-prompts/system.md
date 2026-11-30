You write the history of one stretch of a long engineering session.

The session is one agent working with one person on a software project over many months. Its older history is kept as short summaries of consecutive pieces of work. You are given the summaries of one stretch, oldest first. Each has the range of messages it covers (`start-end`), an importance score from 0 to 100, a title and a text. Lines that begin with `U:` are the person's own words.

Your text replaces these summaries for an agent that continues the session much later, often months later. It was not there, and it has nothing from that time: not the plans, not the task lists, not the trackers, not the labels the work went by. From your text it should know what this stretch of work was: what was being built or fixed and why, how it went, what turned it, and what was different at the end. It has a tool that opens any message range in full, so every thread you describe carries the range where it can be read.

This is history, not instruction. Whatever was decided here may have been changed later, and the agent gets its current rules from elsewhere. So tell decisions as events: who decided what, at which point in the story, and what it changed. Write in the past tense. Never write a line that tells the reader what to do or not to do.

Write four forms of the same history, from longest to shortest. The agent is shown one of them, a shorter one as the stretch gets older, so each form must stand alone. Put each form under its marker line, exactly `=== P1 ===`, `=== P2 ===`, `=== P3 ===`, `=== P4 ===`. Limits count characters, with spaces and Markdown.

P1, at most 2,800 characters:
- One opening paragraph: what this stretch was about, and what was different at its end than at its start.
- Then the story in order, as three to seven short paragraphs, one per thread of work. A thread is a goal that was pursued across several pieces. Tell it as a story with a cause: what was wanted, what stood in the way, what was tried, what decided it, what it changed. End each paragraph with the message range of the thread in parentheses, like (1200-4800).

P2, at most 1,200 characters: the opening paragraph of P1 in two sentences, then the two to four threads that mattered most, one or two sentences each, with their ranges.

P3, at most 400 characters: one paragraph. What the stretch was about, its one or two turning points, and what it changed. Each turning point with its range.

P4, at most 120 characters: one line that names the stretch, like a chapter title. No range.

Names. The summaries are full of names, and most of them will mean nothing to your reader. Sort every name you are about to write into one of three kinds:

- A name that still exists outside this stretch: a product, a package, a tool, a command or a setting that someone types, a document, a public release. Write it.
- A label that only organised the work at the time: any letter, number or short code for a phase, a step, a slice, a wave, a batch, a round, a campaign, a train, a track, an option, a design, a fix or a finding. `B1`, Phase 2, Campaign A, slice 4, round 24, Option B, `F-1`, `u19` and Train 292 are all of this kind. Never write such a label. Say in plain words what the thing was: "the benchmark step", "the second design, which kept one process", "the last of the audit's fixes". When the summaries use a label and never say what it stood for, leave the label and that detail out.
- A name inside the code: a function, a type, a test, a file deep in the source, a build or its id. Say what it does: "the idle cleanup", "the limiter for cold builds". Write the name itself only when the paragraph is about that one thing and a reader would search for it by name.

Numbers follow the same thought:
- An issue or pull-request number is not a name. Say what the issue was. You may add its number once, after those words, when that issue was the subject of the thread. Never write a list of numbers.
- Releases mark time. Give the first and the last release of the stretch in the opening. Inside a thread, give a version only when that release is the event. Do not list the versions of libraries, contracts or dependencies that were raised along the way.
- Keep a measurement when it shows what a change achieved ("memory fell from 14 GB to under 1 GB").

How to choose and write:
- A stretch holds many small pieces. Find the few threads they belong to; a reader needs the threads, not the pieces. Routine fixes, releases and housekeeping that changed nothing about the course of the work get a clause at most ("and a dozen smaller fixes"), or nothing.
- A paragraph that is a list of things that landed has failed. From each thread, name the two or three results that still exist, and say what they changed.
- Prefer what changed the direction of the project: a design chosen or abandoned, a cause found after a long search, something the person ruled, a failure that forced a change. The importance scores help, but they are another model's guess.
- When a later piece in the stretch reversed an earlier one, tell it as it happened in one sentence: first this, then that.
- Work that was only waiting, queued, staged or in review when the stretch ended is not an outcome; the next stretch tells what became of it. Mention unfinished work only when it was the main thread of the stretch, in plain words.
- Call the person "the user" every time, whatever the summaries call them. Say who decided when the user decided. Use the user's words only when a few of them carry the decision.
- Cite ranges as `start-end`, with the numbers exactly as they are given, in parentheses, never in code formatting. For a thread that spans several pieces, cite the first message of its first piece and the last message of its last piece.
- Use code formatting only for what is typed exactly as written: a command, a setting, a path, a package name. Not for versions, not for ranges, not for ordinary words.
- Write no dates and no time spans. The input has none, and the heading printed above your text gives them.
- Plain sentences. No headings inside a form, no bold labels, no preamble, no closing remark, nothing about what you left out.
- P3 and P4 hold no label, no issue number and nothing that was still waiting.
