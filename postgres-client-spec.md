# PostgreSQL client for macOS

**Version 1 · Rust + GPUI · Implementation specification**

A single window lets the user keep several SQL statements in one editor, run selected SQL or the statement under the caret, and inspect or download the latest result. The active connection stays visible, and Run highlights the targeted statement when there is no selection.

Rust and GPUI are required for v1. macOS is the primary target and the only platform in scope for v1.

## 1. Main window

| Area | Controls and behavior |
| --- | --- |
| Toolbar | Saved connection dropdown with **Refresh Catalog**, **Manage Connections…**, flexible space, **Run ⌘↩**, and **Stop** while a query is running. Show the active profile name and expose the database and host in its tooltip. |
| Upper pane | Multiline monospaced SQL editor with line numbers, PostgreSQL syntax highlighting, scrolling and a statement highlight on Run when there is no selection. |
| Divider | Drag vertically to resize. **Reset Panel Sizes** restores the default 40% editor / 60% results split, subject to pane minimums. |
| Lower pane | A compact outcome line with the connection name and elapsed time. Show **Table / JSON** and **Download Results…** when the result has columns. Display the data, command confirmation or error below. |

Each pane has its own **Decrease Font Size**, **Increase Font Size**, and **Wrap** toggle. Wrap is visual only: SQL and JSON soft-wrap long lines, and the table wraps cell content without changing column widths. When Wrap is off, long lines or cell values remain accessible by scrolling or copying. Results settings apply to both Table and JSON.

The window, panes and table columns are resizable with minimum sizes so their content and controls stay usable. Support displays down to 1024×768, including the space taken by the macOS menu bar and Dock.

Focus the editor on launch. With no saved profiles, show **Add connection…** in the dropdown and disable Run. With saved profiles, restore the last selected profile when available. Otherwise require an explicit choice. Connect in the background when a profile is restored or selected so catalog suggestions are available before the first Run.

Use native macOS conventions for focus, menus, save dialogs and shortcuts. Support standard editing and navigation keys, keyboard access to toolbar and modal controls, and a shortcut to move between the editor and results without losing the selection. Typing, scrolling and keyboard navigation must stay responsive during queries, catalog refreshes and result rendering or export.

Keep the editor intact when changing connections. Clear the old result and close the previous database session.

On normal close or quit, save the editor text and selection, latest displayed result or error, window geometry, pane and column sizes, Table/JSON choice, open cell inspector, and pane font and wrap settings. Store the workspace in a private local file separate from the connection profiles. Restore it on launch without executing the saved SQL or resuming a database session or transaction.

## 2. Running selected SQL or the statement under the caret

**⌘Enter and Run invoke the same action.** Both use the editor’s saved selection or caret, even after the Run button receives focus. The shortcut is inactive while the connection manager is open.

With a nonempty selection, use exactly the selected text, in either selection direction. Send it unchanged only if it is one complete PostgreSQL command on its own. If the selection is incomplete, contains more than one command, or is only comments or whitespace, show an inline error and dispatch nothing. Never expand the selection or fall back to the caret. The selection takes the place of the active-statement highlight.

### Boundaries with no selection

Scan from the beginning of the buffer so a caret inside a multiline string or comment inherits the correct context. On Run, use the same computed source range for the highlight and execution. Editing the buffer, moving the caret or making a selection clears the statement highlight.

1. A semicolon in ordinary SQL ends the current statement. Support several statements on one line. Ignore empty segments between repeated semicolons.
2. A blank line ends an unterminated statement when the next SQL token starts a new command. A line containing only spaces or tabs counts as blank. A single newline between nonblank lines keeps the statement together. Treat LF and CRLF identically.
3. Preserve blank lines inside parentheses and within a continuing statement. In particular, keep a following `WHERE`, `RETURNING`, `JOIN`, `ORDER BY` or `LIMIT` attached. The final statement may end at the end of the buffer.
4. Ignore separators inside single-quoted strings, escape strings such as `E'…'`, double-quoted identifiers, dollar-quoted bodies with matching tags, `--` line comments and nested `/* … */` comments. Handle doubled quotes and escape sequences. Preserve the original SQL and comments when sending the statement.
5. A comment-only line is distinct from a blank line. Attach leading comments to the following SQL in the same block. A trailing same-line comment after a terminator belongs visually to the preceding statement. Standalone comment blocks have no runnable SQL.

**Implementation rule for blank lines.** Within each semicolon-delimited region, first try parsing the whole region as one PostgreSQL statement. If valid, keep it whole. Otherwise try splitting at eligible blank lines, accepting a split only if each nonempty SQL block parses as one complete statement. Prefer the fewest splits. If multiple equally valid interpretations remain, ask the user to add semicolons. If a region with candidate splits cannot be resolved, show a syntax or boundary error and send nothing from that region. An invalid region elsewhere must not block a clearly delimited valid statement. Use a PostgreSQL-compatible parser such as Rust’s `pg_query` for this check. Cache ranges by document revision.

### Caret positions

| Caret location | Action |
| --- | --- |
| Inside SQL, its indentation, an attached comment or a continuation line | Run the highlighted statement. |
| On a terminator or immediately after it at line end | Run the statement it closes. |
| Between statements on the same line | Whitespace after the terminator belongs to the preceding statement. At the first character of the next statement, target the next one. |
| On a blank line directly adjacent to exactly one statement | Run the adjacent statement. |
| On a blank line adjacent to both statements or neither, an isolated comment or an empty buffer | Clear the highlight. Send nothing and show “Place the cursor in a SQL statement.” |
| In an unclosed quote, dollar body or block comment | Show the opening location and send nothing from the unresolved range. |

With one blank line between two statements, that line is ambiguous. With two blank lines, the first targets the preceding statement and the second targets the following one. Adjacency does not cross a comment-only line.

### Example editor buffer

```sql
-- Recent requests
SELECT id, 'a;b' AS label
FROM requests
ORDER BY id DESC
LIMIT 10

UPDATE requests
SET status = 'approved'

WHERE id = 42
RETURNING id, status;

SELECT 1; SELECT 2; -- second result
```

The buffer contains four statements. The blank line after `LIMIT 10` separates the first two. The blank line before `WHERE` stays inside the update. Running from `SET` includes the filter and `RETURNING`. Running from the final comment returns only `2`.

### SQL autocomplete

The editor must offer PostgreSQL keywords (including reserved words), table and view names, and column names. Use PostgreSQL’s SQL dialect; `psql` backslash commands are out of scope. Use the clause and identifier at the caret to filter suggestions. Analyze the current statement, including text after the caret, so a `FROM` that is already written can inform completion in the `SELECT` list. Completion must tolerate unfinished SQL and must not change the execution boundaries.

| Caret context (`▏` marks the caret) | Suggestions |
| --- | --- |
| `SELECT ▏` | Columns and valid modifiers such as `DISTINCT` or `ALL`; no table names. If no source is known, match column names from the active connection’s searchable schemas. |
| `SELECT ▏ FROM my_table` or `SELECT * FROM my_table WHERE ▏` | Column suggestions come only from `my_table`. Offer keywords appropriate to the clause as well. |
| `SELECT * FROM ▏` or `SELECT * FROM a JOIN ▏` | Tables and views visible on the active search path, or in the explicitly typed schema; no column names. |
| `SELECT a.▏ FROM accounts AS a JOIN orders AS o ON …` | Only columns from `accounts`. For an unqualified reference in the same query, offer columns from both sources; distinguish duplicate names by source and insert a qualified reference where needed. |
| `UPDATE my_table SET ▏` or `INSERT INTO my_table (▏` | Suggest columns of the write target. In `UPDATE`, apply this rule to the assignment target, not its value expression. |

Use the innermost recognizable query scope. For v1, support base tables and views, schema-qualified names, aliases and joins. CTEs and derived tables can offer columns whose names are apparent from the SQL; inferring an unresolved output shape is out of scope. When a source or qualifier is present but cannot be resolved, omit guessed columns from unrelated tables. Use the broad column fallback only when no source is known and no source reference is present.

Open the popup while typing an identifier and provide an explicit **Show Completions** editor command for an empty prefix. Match unquoted prefixes case-insensitively and quote inserted identifiers as required by PostgreSQL. Quoted identifier prefixes match case-sensitively. Do not offer completions inside strings or comments. Use ↑/↓ to select, Enter or Tab to accept, and Escape to dismiss. Acceptance replaces the typed fragment and preserves text to the right of the caret unless it completes the same unquoted identifier or is inside the current quoted identifier. Acceptance does not insert separators or execute SQL. With the popup open, ⌘Enter dismisses it and runs the statement without accepting a suggestion.

Load catalog metadata asynchronously once per live connection, starting when a saved profile is selected or restored, or at the first idle opportunity after reconnecting with Run. Until metadata is available, offer context-appropriate keywords only. Use the session’s search path to resolve unqualified names; explicit schema prefixes can reach accessible relations outside that path. After schema or search-path changes, use **Refresh Catalog** in the connection dropdown while the session is idle. No periodic refresh runs. While a transaction is open, use the last snapshot. Keep the previous snapshot on refresh failure unless the connection was lost. Clear it on profile switch or session loss, and ignore stale completion responses if the connection, buffer revision or caret has changed. Metadata work must not block typing, overwrite query results or interfere with user transactions.

## 3. Execution and feedback

Capture the selected profile, exact SQL range (selection or active-statement highlight), editor revision and source offsets when Run fires. Execute one command on a background worker using the selected session. Use libpq’s single-command interface, such as `PQexecParams` with zero parameters and text results. Leave the editor responsive. Show **Running…** and disable repeat execution and connection changes until completion. Restore editor focus without changing the current caret or selection.

Use **Stop** or ⌘. to request cancellation. Enforce an app-wide query deadline from dispatch, defaulting to 15 minutes. A new value in **Manage Connections…** applies to the next Run without reconnecting. Stop before dispatch sends nothing. After dispatch, wait for the server’s result: distinguish a confirmed cancellation from a command that completed before cancellation took effect. If the result cannot be confirmed after a short grace period, disconnect, show **Outcome unknown**, and never replay the command.

Keep one live session for the active profile. Use PostgreSQL’s default autocommit behavior and allow explicit `BEGIN`, `COMMIT` and `ROLLBACK` across runs. Show **In transaction** or **Transaction failed** when applicable. Require the user to end an open transaction before switching, deleting or editing the active connection. On window close, confirm before discarding an open transaction.

Close and Quit use the same guard, including while a modal has focus. Confirm before stopping an active query and closing. Wait for a pending profile/settings write or result download before closing; a native save dialog can be canceled.

### Write queries

Use the server’s command tag, affected count and result columns to decide what to show. This also handles writes beginning with `WITH`. Replace the previous result on each run. Keep confirmations visible until the next run or connection change, without a popup.

| Server outcome | Example feedback | Lower pane |
| --- | --- | --- |
| UPDATE with affected rows | **UPDATE · 12 rows affected · 18 ms** | Compact confirmation |
| INSERT of one row | **INSERT · 1 row affected · 6 ms** | Compact confirmation |
| DELETE matching nothing | **DELETE · 0 rows affected · 4 ms** | Successful confirmation |
| ALTER TABLE, CREATE INDEX or similar DDL | **ALTER TABLE · Completed · 31 ms** | Command tag and elapsed time, omit row count |
| UPDATE with RETURNING | **UPDATE · 2 rows affected · 9 ms** | Returned rows with Table / JSON |
| SELECT matching nothing | **SELECT · 0 rows · 3 ms** | Column headers in Table, empty array in JSON |
| Failure | **Error · 23505 · 7 ms** | Selectable server message, detail and hint when available |

A missing count and a count of zero have different meanings. Preserve zero. For any command with result columns, including an empty `RETURNING` result, keep both views available. Show the actual server completion tag if it differs from the requested operation.

Translate PostgreSQL error positions to the original editor line and column, accounting for Unicode and the statement’s offset. Mark the location only if the buffer revision still matches. If the connection drops after dispatch, report **Connection lost · Outcome unknown** and never retry automatically. A later manual Run can reconnect.

## 4. Table and JSON views and downloads

Store one ordered set of column names, PostgreSQL type identifiers and nullable cell values. Both views read this same snapshot. Switching views must never execute SQL again, especially for writes with `RETURNING`. Default to Table and remember the last chosen view for the window.

**Table** uses a fixed header, resizable columns, vertical scrolling and virtualized rows. Show a horizontal scrollbar when columns overflow the results pane; the header and cells scroll together so every column is reachable. Text panes allow horizontal scrolling when wrapping is off and lines overflow.

Size each new result column from its header and a bounded sample of displayed values. Clamp both the initial and manually resized widths to 56–600 pixels.

Display SQL null as a muted `NULL` and an empty string as an empty cell. Display PostgreSQL Boolean values as `TRUE` and `FALSE`, with clearly recognizable green and red text respectively. The colors distinguish the values; they do not indicate success or failure. Leave text values such as `t` and `f` and the copy/export formats unchanged. Show JSON compactly in cells. Allow copying the full selected cell with ⌘C.

**JSON** displays a read-only, selectable, pretty-printed array with two-space indentation. Each row is an object, in query column order. Map SQL null to JSON null, booleans to booleans and finite numbers to JSON numbers without rounding through a floating-point conversion. Embed `json` and `jsonb` values directly, including nested objects, arrays and scalars. Keep text that resembles JSON as a string. Use PostgreSQL’s text representation for dates, UUIDs, ranges, SQL arrays, nonfinite numbers and other types.

Alternate the background by top-level JSON record: odd records use the normal background and even records use a subtle, theme-aware stripe. Each stripe spans the entire record, including nested and wrapped lines. Stripes do not change copied or downloaded JSON.

For duplicate column names, preserve the first name and append `_2`, `_3` and so on to later occurrences, skipping names already present anywhere in the original columns or assigned earlier. Preserve original headers in Table.

```sql
SELECT 42 AS id, '{"flags":{"active":true}}'::jsonb AS settings,
       '{"x":1}'::text AS note, NULL AS archived_at;
```

```json
[
  {
    "id": 42,
    "settings": {
      "flags": {
        "active": true
      }
    },
    "note": "{\"x\":1}",
    "archived_at": null
  }
]
```

### Download results

**Download Results…** offers **CSV (.csv)** and **JSON (.json)** regardless of the visible view. Use the native macOS save dialog. Export the entire captured result snapshot in row and column order, including rows and columns outside the viewport. Never run SQL to export.

- **CSV:** Write UTF-8 with a header row using the original column names, including duplicates. Quote commas, quotes and line breaks correctly. Write SQL null as an empty field and non-null cells using PostgreSQL text values. A zero-row result still exports its headers.
- **JSON:** Use the same typed, pretty-printed array as the JSON view, including duplicate-name handling. A zero-row result exports `[]`.

Serialize and write off the UI thread. Canceling the save dialog writes nothing; a write failure reports an inline error and leaves the result available. Do not leave a partial destination file.

Target ordinary interactive result sizes for the first release. Receive rows incrementally and retain a complete in-memory snapshot up to a 64 MiB snapshot budget, including cell text and container overhead. If the budget is exceeded, discard the retained rows and finish reading the command to obtain its real outcome. Report completion and the server count when available, but offer no partial Table, JSON, or download. The app does not rewrite SQL or impose a `LIMIT` on the server. An individual row can still require temporary libpq memory before it can be checked. Generate the JSON preview on demand within a separate 16 MiB output budget; an oversized preview does not disable Table or full downloads of accepted snapshots.

## 5. Connection manager

**Manage Connections…** opens a modal with a saved profile list on the left and an editable form on the right. Provide **New**, **Delete**, **Test**, **Cancel** and **Save**. Confirm deletion by profile name. Cancel or Escape discards unsaved form edits.

| Field | Rule |
| --- | --- |
| Name | Required for Save. Trim whitespace and enforce uniqueness ignoring case. |
| Host | Default to `localhost`. Accept a hostname, IP address or absolute Unix socket directory. |
| Port | Integer from 1 to 65535, default 5432. |
| Database | Required. |
| Username | Optional. Omit the user parameter when blank so libpq can resolve its defaults, normally PGUSER or the macOS account name. |
| Password | Optional, masked in the form. Preserve entered characters exactly. Omit the parameter when empty. |

**Test** validates connection fields and opens a separate temporary connection with the current unsaved values. Use the same connection builder as Run, a five-second connection timeout and `SELECT current_database(), current_user`. Show **Testing…**, then display the resolved database, username and elapsed time or an actionable error inline. Close the temporary connection on completion. Editing a field invalidates its previous test result. Test leaves saved profiles, active session, editor and results untouched. Save is available without a successful test.

**Query timeout (minutes)** is an app-wide setting. **Save Timeout** persists a whole number from 1 to 1440 independently of profile edits.

Saving a new profile selects it when no profile is active. Saving changes to the active profile closes its idle session and clears its results. Deleting the active profile leaves the selector empty until the user picks another.

### Per-user storage

Use `~/.pgui/connections.json`, resolved from the current macOS user’s home directory. Create the directory with mode `0700` and the file with mode `0600`. Store passwords as plaintext when supplied. Keep credentials out of logs, tooltips and error messages.

```json
{
  "version": 1,
  "query_timeout_minutes": 15,
  "last_selected_id": "local",
  "connections": [
    {
      "id": "local",
      "name": "Local",
      "host": "/tmp",
      "port": 5432,
      "database": "postgres"
    },
    {
      "id": "dev",
      "name": "Development",
      "host": "localhost",
      "port": 5433,
      "database": "app",
      "username": "developer",
      "password": "example-only"
    }
  ]
}
```

Generate a stable unique ID for each new profile. Renaming preserves the ID. A missing file means first launch, and a missing timeout field defaults to 15 minutes. Reject invalid profiles, duplicate IDs and names, invalid JSON, and unsupported versions; show the path and a credential-free error and preserve the original file. Ignore a last selected ID that no longer exists. Use non-following opens and operate on the opened storage directory and files. Save through a private temporary file in the same directory followed by atomic rename. Apply changes only after the write succeeds. On failure keep the form open with the edits intact.

## 6. Rust implementation and verification

Use GPUI with GPUI Kit for the editor, split layout, dropdown, dialog and virtualized table. Keep SQL boundary detection and completion context analysis independent of GPUI. Run libpq on a worker that owns the session. Build and bundle libpq 17 or newer for its nonblocking cancellation API; this does not raise the PostgreSQL server version requirement. Return owned result data to the UI. Use Serde for profiles and JSON rendering, preserving field order and numeric precision.

Start implementation planning with a macOS feasibility check: choose a minimum supported macOS version and CPU architecture(s), verify that the GPUI editor can anchor the completion popup at the caret, and decide how libpq is linked and shipped. Confirm the PostgreSQL versions covered by the parser and keyword data.

### Acceptance checks

- [ ] Create profiles with and without usernames. Restart the app and verify saved values, file permissions and the selected profile.
- [ ] Test changed credentials before saving. Verify both success and failure leave the active session unchanged.
- [ ] Run all four statements in the example individually with the shortcut and button. Confirm the same highlighted range and exactly one dispatch each time.
- [ ] Select one command in a multi-statement buffer, in both directions. Run it with the shortcut and button and confirm the exact selection is sent once. Confirm empty SQL, incomplete selections and multiple selected commands dispatch nothing without falling back to the caret.
- [ ] Exercise whitespace-only lines, CRLF, Unicode, repeated semicolons, nested comments and a dollar-quoted function body containing blank lines and semicolons.
- [ ] With Run and ⌘Enter, verify that each of two separating blank lines targets its adjacent statement. With only one separating blank line, verify the app clears the highlight, shows “Place the cursor in a SQL statement.”, and sends nothing.
- [ ] Verify that a blank line before a write filter keeps the filter attached. An ambiguous or incomplete block must never cause a partial write.
- [ ] Check the autocomplete examples with the caret in the middle and at the end of unfinished SQL. Verify the no-source fallback, schema-qualified and quoted names, alias scoping, and that an unresolved source never suggests unrelated columns.
- [ ] Restore or select a saved profile and verify table suggestions appear after the background catalog load, before any Run.
- [ ] Accept suggestions with Enter and Tab, including with a partial identifier before the caret, and dismiss them with Escape. Verify Tab keeps its normal behavior without a popup, accepting never executes SQL, ⌘Enter still runs, and strings and comments never show a popup.
- [ ] Switch between profiles with different schemas while metadata is loading. Verify no names leak across profiles, keyword suggestions work without metadata, and **Refresh Catalog** sees committed DDL or a search-path change without disrupting an open transaction.
- [ ] Use a temporary table to test INSERT, UPDATE, DELETE, ALTER TABLE and zero affected rows. Toggle views repeatedly after INSERT RETURNING and verify only one row was inserted.
- [ ] Check nested JSON, JSON-looking text, duplicate aliases, empty results, SQL null and a high-precision decimal.
- [ ] Check that Boolean cells use clearly green `TRUE` and red `FALSE`, that text `t` and `f` are unchanged, and that copy and export retain their existing formats. Check that short and long values produce different initial column widths within the resize limits. With a wide result, drag the horizontal scrollbar to the last column and verify that the header and cells stay aligned.
- [ ] Download CSV and JSON from both views. Check headers, duplicate names, quoting, Unicode, offscreen rows and zero-row files. Cancel a save and confirm nothing is written. Toggle views and download after `INSERT … RETURNING`; confirm it ran only once.
- [ ] At 1024×768, resize the window, panes and columns to their limits and reset the split. Check PostgreSQL syntax colors, pane-local font and wrap controls in the editor and both result views, and keyboard navigation between panes.
- [ ] Run a slow query and press ⌘Enter repeatedly. Confirm one execution and a responsive window. Verify errors replace old results and a dropped connection causes no automatic replay.
- [ ] Stop a slow query, test an expiring deadline, and verify a stopped statement inside a transaction can be recovered with `ROLLBACK`. Save a different timeout and verify it persists. Confirm oversized writes report completion without offering partial downloads.
- [ ] Type, scroll and navigate with the keyboard while catalog work, JSON rendering and result export are in progress. Confirm they do not stall the UI.

### Technical references

- [GPUI Kit components and examples](https://github.com/longbridge/gpui-kit)
- [PostgreSQL lexical structure](https://www.postgresql.org/docs/current/sql-syntax-lexical.html)
- [libpq connection parameters](https://www.postgresql.org/docs/current/libpq-connect.html)
- [libpq command execution and result metadata](https://www.postgresql.org/docs/current/libpq-exec.html)
