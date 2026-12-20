---
name: editing-sql-completion
description: Changes PostgreSQL keyword and identifier completion. Use for clauses, aliases, search paths, catalogs, or suggestion insertion.
---

# Edit SQL completion

1. Use fixtures with a caret marker and synthetic catalog. State what must appear, what must be excluded, and the text after acceptance.
2. Compare an absent source, a resolved source after the caret and an unresolved source. Include a qualified alias or quoted identifier when changing lookup or insertion.
3. Check stale requests after edits and profile switches. For popup changes, verify keyboard behavior and caret anchoring in the running macOS app.
