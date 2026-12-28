## Before you update

- Nothing to prepare. The stores keep their format, so you can go back to 1.0.0-alpha2 at any time.

## Better

- **A Fonso knows which memory categories it can use.** They depend on the memory profile of its project, and until now a Fonso had to guess and got an error. Its memories now start with a line that names them. In a project without any memory, the line comes with the first one. When a project changes its profile, its Fonsos learn the new names with their next memory update.
- **A Fonso that is idle can be moved to another computer at once.** In a Claude Code chat, a note with the time could wait for the next message. Until it expired after half an hour, the move was refused with "a send is waiting to be delivered".
- **A move to another harness that a restart interrupts goes on at once, and its last summary isn't paid twice.** The module takes the answer that the program was still working on. Before, it started a new one or waited for up to an hour.
- **The last summary before a move uses the project's own memory pack, also right after a restart.** Until its next message, a quiet chat was summarized with the pack for coding projects.
- **A spending limit also holds for searches while Spending Tracker is away,** for example while it restarts. A search by meaning that would cost money then finds by words only and says why. Without a limit, and without Spending Tracker, nothing waits.
- **Prepared for the next versions of Model Runner and Third-Party Harnesses:** as soon as they can report it, summaries and nightly tasks also wait while Spending Tracker is away or while earlier spending isn't added up yet. With today's versions a summary still goes ahead in these two cases.
- **Harmless settings are saved without "Verify it's you".** The interval of the note with the time, the language of summaries, how much room memories get, and a few more. Settings that start paid work, send text to another service or put text into prompts still ask.
- **Claude models with short names, such as `opus` or `haiku`, are counted like the current models that they stand for.** The Claude Agent provider of OpenCode 2 uses such names. Tool output was counted about a third too low for them.
- **The module starts more reliably on a slow or busy computer.** It gives the CortexKit service 20 seconds to answer, no longer 2.
