---
name: verifying-query-lifecycle
description: Verifies the flow from a query dispatch to results. Use for libpq sessions, transactions, connection loss, profiles, or Table/JSON rendering.
---

# Verify the query lifecycle

1. Use a disposable PostgreSQL instance and synthetic profiles. Identify the expected dispatch count, session state and result.
2. Cover the relevant failure path: unsaved profile Test, failed transaction, stale response, or connection loss before or after dispatch.
3. For result changes, use `INSERT … RETURNING`, toggle views, export CSV and JSON, and confirm only one insert. Check zero rows separately from a missing count and SQL null separately from an empty string.
4. Report what actually ran and what still needs verification.
