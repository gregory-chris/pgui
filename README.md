# pgui

A native PostgreSQL client for macOS, built with Rust, GPUI 0.3.0 and GPUI Kit (`gpui-component` 1.0). Run the exact selection or the statement under the caret with ⌘Enter. Inspect the returned result as a table or JSON, or export the same result as CSV or JSON without rerunning the query.

[Product specification](postgres-client-spec.md) · [Implementation plan](implementation-plan.md)

## Build and install

The selected deployment target is **macOS 15 (Sequoia) on Apple silicon (`arm64`)**. Compatibility on macOS 15 is unverified until the signed bundle launches and passes the acceptance checks there. Intel and universal app builds are out of scope.

Use the stable Rust toolchain, Apple’s Command Line Tools, and Homebrew. CI follows the current stable Rust release:

```sh
xcode-select --install
brew install libpq

libpq="$(brew --prefix libpq)"
export PQ_LIB_DIR="$libpq/lib"
export PG_CONFIG_AARCH64_APPLE_DARWIN="$libpq/bin/pg_config"
cargo build --locked
```

The Rust `libpq` crate provides the safe application API and links dynamically to Homebrew libpq. GPUI’s default Apple backend build invokes the Metal compiler and linker, which may be absent from a Command Line Tools installation. The app enables `gpui_platform/runtime_shaders`, which compiles shaders through Metal at runtime and avoids `xcrun metal` and `metallib` at build time. An offline-shader build requires full Xcode with the Metal toolchain selected.

Build the bundle and install or replace `~/Applications/pgui.app`:

```sh
python3 scripts/package-macos.py --install
```

Omit `--install` to write only `dist/pgui.app`. The packager reads the version from Cargo, checks the arm64 deployment minimum of the executable and its transitive non-system dylibs, bundles them, rewrites their Mach-O paths, and ad hoc signs the dylibs and app. It verifies the signature and both version fields in the installed bundle. This is a local-use package; it is not Developer ID signed or notarized.

Homebrew bottles can target a newer macOS than the app. If the check rejects libpq or a transitive library, build on macOS 15 with a compatible Homebrew installation (source-build the formulas there if needed), or set `PGUI_LIBPQ_PREFIX` to a prefix containing arm64 libpq built against compatible libraries. Changing `MACOSX_DEPLOYMENT_TARGET` alone does not lower a prebuilt dylib’s minimum. For example, on macOS 26 with matching Homebrew libraries, use `--deployment-target 26.0 --install` for a **macOS 26+ local build**. That does not verify macOS 15.

## Connections and SQL

- **TLS:** v1 leaves TLS at libpq’s default `sslmode=prefer`. For TCP it normally tries TLS first, but can fall back to plaintext and does not verify the server’s identity by default. A deployment that requires authenticated TLS must configure libpq accordingly, for example with `PGSSLMODE=verify-full` and a trusted root certificate in the app’s environment. Unix socket connections do not use TLS.
- **Saved passwords:** v1 stores supplied passwords in plaintext in `~/.pgui/connections.json`, with a `0700` directory and a `0600` file. macOS Keychain is not used.
- **Workspace restore:** Closing normally saves the editor, last displayed result and layout in plaintext in `~/.pgui/workspace.json` (`0600`). Reopening restores them without rerunning SQL or resuming a transaction.
- **Server versions:** PostgreSQL 14–18 are intended to work. PostgreSQL 14 is past upstream support; the maintained-server target is 15–18. SQL analysis uses the PostgreSQL 18 parser via `pg_query`, and autocomplete uses clause-specific keyword lists. A successful parse does not guarantee that an older server supports the syntax; the server still validates commands.
- **Scope:** streaming `COPY FROM STDIN` and `COPY TO STDOUT` and `psql` backslash commands are excluded. Results are buffered in memory; use SQL limits for large queries.
- **Table cells:** Wrap shows a multiline preview without resizing columns. Select a cell and press ⌘C to copy its full value.

## Verification

The [CI workflow](.github/workflows/ci.yml) is configured for a current Apple silicon macOS runner. It checks formatting, the locked build, tests, Clippy, dependency advisories and policy, and a signed bundle for the CI host’s OS. Separate jobs run session tests against temporary PostgreSQL 15 and 18 clusters covering socket and TCP connections, command and result metadata, transaction state, catalog visibility and disconnect handling.

To run the disposable session tests locally, install a server formula such as `postgresql@18`. No persistent server or real connection profile is needed:

```sh
bash scripts/test-postgres.sh postgresql@18
```

For keg-only bottles that need it, the script temporarily links their bootstrap data and modules into the Homebrew prefix.

The v0.1.1 local checks passed 35 unit tests and four disposable-server integration tests each on PostgreSQL 15 and 18, including an exact-selection write that was not replayed by JSON rendering or export. Formatting, strict Clippy and dependency policy checks passed. The signed arm64 bundle launched on macOS 26 with a clean profile directory and without Homebrew library path overrides. A window capture verified toolbar labels, editor line numbers and the empty results state.

The macOS 15 floor has not been verified. The interactive checks in the product specification, including shortcuts, completion placement, resizing at 1024×768 and the native save dialog, still need a manual pass.
