# PostgreSQL client for macOS — implementation plan

[Product specification](postgres-client-spec.md) · Rust + GPUI · v1

The spec defines the product behavior. This plan defines the build order, component boundaries and verification. File names below are proposed; no application code exists yet.

## Milestones

### 0. Confirm platform and dependency choices

- Choose the macOS deployment floor, required CPU architectures and supported PostgreSQL server versions. Document the Rust toolchain, GPUI/GPUI Kit versions, PostgreSQL parser version and keyword source. Check the parser against the supported server syntax before using it as a decision point for blank-line splits.
- Build a small GPUI probe: multiline editing, selection direction, offset ↔ caret geometry, line numbers, syntax coloring, active-range decoration, soft wrap, popup positioning while scrolling, focus restoration, and a virtualized table with wrapped cells. Verify keyboard routing, input methods, and minimum window and pane sizing at 1024×768. If GPUI Kit lacks a required extension point, keep the adaptation local to the app and record what the probe showed.
- Prove that libpq builds and runs on the target Mac through a safe Rust API: connect over a Unix socket and TCP, run one statement through the wrapper's equivalent of `PQexecParams`, and inspect command tags, row count, transaction status and error position. Decide how the `.app` will find libpq and its runtime dependencies without a developer’s library path. If current stable libraries cannot satisfy the spec without app-owned `unsafe`, record the conflict before choosing dependencies.
- Record two open v1 product choices: password storage (the spec currently says plaintext with private permissions; Keychain is a proposed change) and streaming `COPY` (recommend excluding `COPY FROM STDIN` and `COPY TO STDOUT` from v1 and rejecting them before dispatch). Confirm intended TLS behavior for remote profiles and document it before shipping. Do not silently change the spec.
- Done when the probes work on the target Mac and platform, dependency and packaging decisions are recorded. Password storage and `COPY` decisions can run in parallel but must be settled before their respective features are finalized.

### 1. Scaffold the app and deliver a `SELECT 1` vertical slice

- Create a single Cargo binary with modules as outlined below. Check in `Cargo.lock`, enforce `#![forbid(unsafe_code)]`, and add a documented development setup and a macOS CI job for formatting, Clippy, locked builds, tests and dependency audits. Use a disposable PostgreSQL instance for integration checks.
- Build the single-window GPUI shell: toolbar, editor, draggable 40/60 split with pane minimums and a reset button, and results pane. Set usable minimum window bounds for a 1024×768 display. Wire Run and ⌘Enter to one controller command. Use scoped macOS shortcuts and keyboard focus traversal; keep database work and expensive processing off the UI thread.
- Add the minimal connection builder, worker and result model needed for a synthetic local profile. Keep the first slice explicitly limited to one statement verified by the parser; replace the temporary editor path in milestone 2. Never save a developer’s real profile in fixtures.
- Demo: launch the window, run `SELECT 1`, see the result and elapsed time, and continue editing while a slow statement runs.

### 2. Resolve and run the selection or statement under the caret

- Build a GPUI-independent lexer. Scan from the beginning of the buffer; track PostgreSQL quoting, nested comments, line endings and parenthesis depth. Use UTF-8 byte ranges internally and convert editor coordinates at the UI boundary. Verify lexer behavior against the session’s string syntax settings, including `standard_conforming_strings`; never assume a setting that can change mid-session.
- Split first on ordinary semicolons. Within each region, parse the whole statement first. If that fails, evaluate eligible blank-line splits with cached parser results. Prefer the fewest valid splits; detect ties and fail closed for unresolved regions. Bound worst-case work on large or malformed buffers; if a resolution exceeds the budget, ask for semicolons and dispatch nothing from that region.
- Model visual ownership and SQL source ranges together. Handle attached comments, separator whitespace, terminators and trailing same-line comments explicitly. Cache by document revision and relevant lexical settings. Do not run a stale range while a newer revision is being analyzed.
- Preserve the last editor selection and caret across toolbar focus changes. A nonempty selection takes precedence: validate the exact slice as one complete command using the relevant lexical settings, and never fall back if it is invalid. With no selection, use the same range for highlighting and dispatch. Capture the immutable request and translate server character positions back to editor locations only when the document revision still matches.
- Apply PostgreSQL syntax highlighting to unfinished as well as complete SQL, independently of dispatch validation. Keep colors readable alongside selection and active-statement overlays. Add the editor font size and wrap controls without changing source offsets, logical line numbers or selection.
- Demo: run all four statements in the spec’s example individually from the shortcut and button. Verify that blank lines inside the update cannot detach its `WHERE`, and malformed text after a well-delimited statement does not block the valid statement. Select just one command and run it using both entry points; verify an invalid or multi-command selection sends nothing.

### 3. Complete session lifecycle and profile management

- Give the session worker sole ownership of libpq connection and result handles through the safe wrapper selected in milestone 0. Pass owned, typed events across the worker boundary. Capture the request ID, profile/session generation, document revision and source offset so asynchronous responses cannot target stale state.
- Use nonblocking libpq query I/O and worker-owned cancellation. Share the Stop and runtime deadline path; drain the original command and confirm server status before reusing the connection. Close the session after an unresolved cancellation deadline and never replay user SQL.
- Use libpq’s command metadata and `PQtransactionStatus`. Distinguish connecting, running, idle, in transaction, failed transaction and disconnected states. Disable repeated Run and connection changes during user execution; guard active-profile mutation and close while a transaction is open. If dispatch may have reached the server and the connection is lost, report the outcome as unknown and require a new manual Run.
- Handle connection failure before dispatch separately from an unknown outcome after dispatch. Set and verify UTF-8 client encoding. Prove what happens to the session on unsupported protocol statuses, including an unexpected `COPY` status; a session left in a streaming state must never be treated as idle.
- Add the modal and form validations. Build Run and Test connections from the same structured libpq parameters; avoid interpolating a connection string. Omit blank optional credentials. Test uses its own temporary connection, a five-second connection timeout and the spec’s identity query. Tag test responses with the form revision and discard them after edits or modal close.
- Add versioned profile storage at `~/.pgui/connections.json`. Persist IDs, selection and edits with a private temporary file and atomic rename, preserving invalid source files and existing in-memory state on failure. Verify file and directory permissions and ensure errors and logs never expose passwords. If Keychain is chosen, update the spec and define save/delete failure ordering before integration.
- Persist the query timeout alongside profiles, validate loaded entries, and anchor opens and atomic replacement to the storage directory handle. Keep blocking I/O off GPUI’s general executor and guard close and quit while profile/settings writes and exports are pending.
- Demo: save profiles, restart, test unsaved changes without affecting the active session, and run `BEGIN` → write → `ROLLBACK` across separate editor runs. Verify a failed transaction blocks switching until ended and a lost connection does not replay a write.

### 4. Build the result and error views and downloads

- Convert libpq output to one immutable snapshot: ordered column names and type OIDs, nullable text cells, command tag, optional count, timing and structured diagnostics. Show a count of zero distinctly from a missing count. Use result columns to decide whether to offer Table and JSON, including when there are zero rows.
- Receive rows incrementally with bounded snapshot retention. On overflow, discard accumulated rows and drain to capture the real command outcome without offering partial views or downloads. Give JSON preview a separate output budget without applying it to streamed downloads.
- Add fixed, resizable headers with minimum column widths and virtualized rows. Preserve the difference between `NULL` and an empty string. Copy the full cell value and keep long values from forcing the grid to expand. Add results-only font controls and wrapping for table cells and JSON.
- Serialize JSON from the existing snapshot on demand. Preserve numeric lexemes and object key order; handle JSON/JSONB by type rather than text appearance. Pre-reserve all raw column names before assigning duplicate suffixes. Tag background JSON conversion with the result ID so an old conversion cannot replace a newer result.
- Offer **Download Results…** for any snapshot with columns. Capture that snapshot when export is invoked, use the native save dialog, and write UTF-8 CSV with headers or reuse the JSON serializer. Serialize off-thread and replace the destination only after a successful write. Export cannot dispatch SQL or replace a newer result.
- Replace old results with the latest success or error. Keep errors selectable and mark the original location only for the matching editor revision. Do not add a silent row limit or rerun SQL when changing views.
- Demo: compare and download the same `INSERT … RETURNING` result in both formats and verify it inserted once. Show successful zero-row writes, header-only CSV, empty JSON results, high-precision numbers, nested JSON and duplicate aliases.

### 5. Add contextual autocomplete

- Implement a pure completion function that takes the editor buffer, caret, current statement context and an immutable catalog snapshot. Reuse lexical facts but keep tolerant completion parsing separate from runnable range resolution. Read both sides of the caret and find the innermost recognizable scope even when the query is incomplete.
- Detect relation positions, projection and predicate expressions, write targets and qualified references. Use a PostgreSQL keyword inventory and clause-specific filtering; a reserved-word list alone cannot decide which suggestions are valid. In `UPDATE … SET`, distinguish the left-hand column from the right-hand expression.
- Track the sources in each query block, including schema-qualified relations, aliases and joins. Infer named CTE and derived-table outputs only where apparent. Match the first relation on the effective search path for unqualified names. Offer broad column matches only when no source reference exists; a present but unresolved source must not produce unrelated columns.
- Build an asynchronous catalog loader on the active session worker. Collect accessible relations and columns and the effective search path, including session-specific objects when visible; never query catalogs on each keystroke. Let user runs take priority over queued refreshes. Load at the first idle opportunity after the first Run on each connection. After that, refresh only through **Refresh Catalog** in the connection dropdown. Run metadata queries only while the session is idle and outside any explicit transaction; metadata errors must not overwrite user results. Clear the catalog on profile change or session loss.
- Add the caret-anchored GPUI popup, deterministic ranking and a bounded visible list. Offer completion while typing or through **Show Completions**. Use ↑/↓, Enter/Tab and Escape; keep ⌘Enter assigned to Run. Replace just the identifier fragment, including any suffix to the right of the caret, and preserve the qualifier. Quote case-sensitive or otherwise special identifiers. Suppress suggestions inside comments and strings.
- Keep catalog generation checks separate from editor request checks: an editor move invalidates a popup response, but a valid catalog load can still be cached for that session. Discard popup responses when the revision, caret or profile no longer match.
- Demo: show `DISTINCT` and columns after `SELECT`, relations only after `FROM`, scoped columns before an existing `FROM`, and alias-specific columns in a join. Switch profiles while loading metadata and confirm names never cross profiles.

### 6. Verify and package

- Run the spec’s full acceptance list on macOS against disposable PostgreSQL databases. Smoke-test the minimum supported PostgreSQL version and a recent supported version. At 1024×768, verify minimum sizes and split reset; check keyboard focus, syntax highlighting, independent font and wrap controls, popup positioning, and responsiveness during queries and exports.
- Build the `.app` and verify on a supported Mac or clean environment without developer-only library paths. Inspect the bundled runtime dependencies and document installation, connection defaults, supported versions and v1 limitations. Signing and notarization depend on the chosen distribution method.
- Set up a repeatable local reinstall workflow that uses the Cargo version for bundle metadata. For each feature or fix, follow the versioning rule and verify the installed app reports the new version.
- Done when the spec’s acceptance checks have recorded outcomes, packaging is repeatable and any unsupported commands or unresolved compatibility limits are documented.

## Proposed source layout

- `src/ui/` — GPUI window, editor adapter, profile modal, completion popup and result views.
- `src/app/` — controller and state transitions for profiles, document revisions, runs and result snapshots.
- `src/sql/` — pure lexical scanning, statement resolution, source positions and completion context.
- `src/db/` — libpq wrapper, connection parameters, session worker and catalog loading.
- `src/profiles/` and `src/results/` — profile persistence, typed result data and presentation-independent JSON conversion.
- `tests/` — synthetic fixture data, disposable database integration checks and the macOS acceptance checklist.

## Verification matrix

- **SQL unit coverage:** CRLF and Unicode offsets; doubled quotes; escape and dollar strings; nested comments; ambiguous blank lines; separators and edge caret positions; invalid-region isolation; exact selection and dispatch ranges; incomplete and multi-command selections.
- **Completion unit coverage:** lexer suppression; matching beyond the caret; schema and alias scoping; search-path shadowing; nested scopes; quoted replacements; known, unknown and absent sources; partial tokens on both sides of the caret.
- **State and persistence coverage:** stale run, JSON, catalog and modal test responses; failed profile write; malformed storage; existing file permissions; active transaction guards; repeated Run and disconnected sessions.
- **Database integration coverage:** socket and TCP; omitted username; `WITH` writes; DDL; zero counts; empty result columns; `RETURNING` represented once; transaction failure and rollback; committed schema changes; disconnect before vs. after dispatch.
- **Export coverage:** CSV headers and escaping; duplicate headers; Unicode, null and empty values; typed JSON parity; zero rows; full snapshot during viewport and result changes; save cancellation and write failure.
- **macOS hands-on coverage:** keyboard shortcuts and selection direction; preserved selection after button focus; popup placement and dismissal; syntax colors; independent pane font and wrap controls; resize and reset at 1024×768; grid scrolling and copying; responsiveness during queries, catalog loads, JSON conversion and export.
