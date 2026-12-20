---
name: editing-sql-boundaries
description: Changes PostgreSQL statement targeting. Use for caret ownership, highlights, blank-line splitting, semicolons, comments, or SQL source offsets.
---

# Edit SQL boundaries

1. Read the spec’s boundary and caret tables. Write a fixture with the exact source range and expected dispatch count.
2. Verify recognition separately from caret ownership. Include CRLF, Unicode and quoted or commented separators where relevant.
3. Check both Run entry points and the highlighted range. Include a filtered write across a blank line and an unresolved region that must send nothing.
