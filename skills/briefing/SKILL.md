---
name: briefing
description: "Present complex research, multi-part explanations, or contextual decisions as paced browser briefings. Use the `briefing` CLI whenever the user asks for a briefing. Also use it proactively for detailed answers that would take more than a couple of paragraphs. Keep short, simple answers in chat."
---

# Briefing

`briefing` opens a paced browser briefing for complex agent output. The user reads one idea
at a time, can comment on exact passages, answer your questions, and submit feedback for
you to act on.

## Discover usage

Before creating a briefing, ask the installed binary for current instructions instead of
relying on this file for flags or JSON shape:

```bash
briefing guidance cli
briefing schema
briefing present --help
```

For recovery, inspect:

```bash
briefing status --help
briefing await --help
```

## Minimal flow

- Finish your research first.
- Build a presentation JSON file that matches `briefing schema`.
- Run `briefing present <file> --json`. It returns right away; show the user its link.
- Then run `briefing await <id> --json`, in the background if your harness supports it, and
  wait for it to finish instead of polling. Never pipe it through `tail`, `head`, or similar.
- When feedback returns, respond only to that feedback: act on question answers (an
  `unresolved` one is still open, not approval), address inline comments, and act on notes.
