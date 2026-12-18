# Development

Copilot Bridge Atlas is a Windows x64 and macOS Intel desktop app connecting Codex to GitHub Copilot. It runs a local OpenAI-compatible server and provides account management, usage statistics, and read-only Codex configuration previews.

User installation and connection steps are in the [README](../README.md).

## Source language

Use English for comments, documentation, diagnostics, and test assertion messages.
Keep Unicode coverage in fixtures, but represent CJK text with Unicode escapes so
source files remain readable without knowing Chinese. Do not change fixture bytes
or weaken Unicode handling merely to make the source English-only.

## Product behavior

Atlas never writes Codex configuration, authentication, MCP, skills, instructions, or conversation files. Connect offers a side-by-side comparison for the bridge and for returning to OpenAI sign-in, with scrolling inside the code pane and copying of the proposed TOML. File selection sits above aligned Connection and Context dropdowns, defaulting to Copilot Bridge and Unchanged. A manual TOML location changes the preview only.

Model names, reasoning levels, and context limits follow Copilot's live metadata. Model enable switches survive app restarts and refresh. Live image and parallel-tool declarations continue to refresh, and Codex's context budget respects the reported input limit. Atlas forwards unsupported-image errors without retrying with images removed.

Connection proposals use the generated per-model catalog for context limits and leave auto-compaction settings unchanged. Changes affect the proposal only.

An upstream HTTP 408 is reported separately from Atlas's own timeout. For repeated request-body timeouts in a long conversation, reduce the context or continue in a new chat with a short handoff. Native Codex requests retain their history and compaction settings. The Claude Messages gateway has a default-on image-history budget: it replaces eligible older tool images with explicit markers only when over budget, preserving user attachments and the latest tool-result batch. See [Messages image history](claude-gateway.md#image-history-budget).

In Usage → Request Logs, failed status codes open a centered detail dialog. Failed requests retain up to 32 KiB each of the outbound Copilot request body and upstream response body, plus up to 8 KiB of headers on each side. A `response.failed` event inside an HTTP 200 stream is saved as the response body and shown with upstream status 200 and history status 502. Long request bodies retain the first and last 16 KiB with an omission marker. Common credential-bearing headers are redacted; bodies and other headers can contain conversation text or credentials. Bounded snapshots are stored in Atlas's local database and written as escaped lines under the same Atlas ID in the file log. The usual 30-day request-detail pruning removes their database rows. Treat the file log and local database as sensitive.

### Pages

- **Overview:** Provider, Today's usage, and Requests cards; proxy status, endpoint, quota ring, estimated cost, cache reuse, active requests, and the latest five requests. Connection warnings appear above Provider.
- **Usage:** a compact summary of cost, tokens, and requests, with token and request details, history, grouped cost/rate/token charts, model statistics, and searchable model pricing. Date range, chart grouping, and table column selections auto-save; all three charts share the header's model and date filters. Usage-range warnings identify models without a matching bundled or custom price and include fresh input, output, cache hits, and cache-hit rate. Historical recorded costs are preserved. Imported conversation totals are excluded. Token costs are estimates, not a Copilot subscription bill.
- **Connect:** configuration detection, comparison, copying, and a context-window option.
- **Routing:** existing Responses API and Messages API listener controls, plus collapsed endpoint directories. Each endpoint expands to a short description and sample input/output. The directory shares the backend route registry; see [native APIs](api-endpoints.md).
- **Settings:** appearance/startup, outbound networking, GitHub authentication, unified model catalog, and About.

Stable builds check for a newer numeric `atlas-X.Y.Z` release on startup, even
when GitHub marks a beta as Latest. Settings in
the main navigation and About in the Settings sidebar show compact **1** badges
when an update is available. Both badges and About's existing release banner use
the same result. Opening About or viewing the release does not dismiss the
notice. Current versions show neither badges nor a banner. Checks are cached for
five minutes and can refresh when the window regains focus; a failed initial
check leaves the rest of the application usable without an update notice.

Home usage updates are coalesced from request events instead of idle SQL polling. Status and quota polling pause while the window is inactive. Close the window to keep the bridge in the tray; use **Quit** to exit.

The application log is always enabled at Info level and rotates locally. Each
upstream HTTP request records an `atlas_id`, status, elapsed time, endpoint path,
requested/upstream models, transport, streaming and reasoning metadata, request
shape counts, response size, and allowlisted upstream correlation IDs. Failures
also record a bounded diagnostic summary and four escaped request/response
snapshot lines at Warn level. The same `atlas_id` identifies the failed request
in Usage history. Request and response bodies in the file log can include prompts,
tool output, or echoed credentials; handle logs and the local database as sensitive data.

Overview and Usage share the same summary component. Request logs, stored costs, and editable per-model prices retain precision. Average latency includes individual requests and weighted daily rollups for the selected range.

Overview's recent-request table shows Input (fresh/cached/hit), followed by Duration
and Cost. Usage's detailed request table retains its existing columns and order,
including Pricing Tier. Shared cache-hit percentages are red below 50%, orange
from 50% to below 80%, and green from 80% upward; unavailable rates stay neutral.
Colors use the unrounded rate, and cache writes still count as cache misses.

Pricing has no models.dev downloads or automatic sync. Local price overrides are stored in `model-pricing.json` in Atlas's data directory; the bundled defaults are in `src-tauri/src/resources/model-pricing.json`. They contain rates from GitHub's official Copilot pricing table, plus an explicitly labeled Foundry-reference estimate for Microsoft Decision 1. New bundled prices fill missing costs in retained request logs after local preferences are applied. Cost Pricing links to the source, filters model IDs and names as you type, and can reset all overrides to bundled defaults. Resetting removes price overrides and deletion tombstones while preserving recorded history. Custom models without a bundled default become unpriced. Unknown models and distinct vendor variants never borrow another model's price. See [pricing provenance and limitations](model-pricing.md).

Model names, input/total context limits, and reasoning levels are read-only Copilot metadata. Refresh preserves enable switches for models still available. A successful refresh removes missing or ineligible models from the saved list and Codex's generated catalog, including their model preferences; returning models are imported as new. A failed refresh leaves the saved catalog intact. An empty catalog explains when GitHub Copilot must be signed in. Catalog rows can be disabled to hide them from Codex without deleting their settings, pricing, or usage history. Enabled models sort before disabled models, then alphabetically by display name.

Atlas keeps one provider, GitHub Copilot, regardless of the model vendor. Responses or Chat Completions transport is chosen automatically from each model's advertised capabilities; there is no upstream-format setting. Future model IDs using these protocols do not need a code allowlist update. Embedding, completion, hidden, policy-disabled, and unsupported-protocol entries are not exposed as chat models. Explicit refresh fetches a fresh catalog, and routing caches expire after five minutes. Context, output limits, image support, parallel tools, and reasoning metadata remain model-specific.

Model rows show the selected protocol as plain text before the reasoning levels.
Responses takes precedence when both protocols are advertised. The vendor,
image-support, and parallel-tool summary is omitted from the list; those
capabilities continue to drive requests and Codex's generated catalog.

Starting in 8.1.1, Enabled models also lists valid SystemOne decision models,
including entries hidden from Copilot's chat picker. Their rows show Decisions,
`/v1/systemone`, and a saved enable switch instead of chat context/reasoning
fields. Refresh and restart preserve that switch. Decision entries are excluded
from generated Codex models, Claude role choices, and the Codex model count;
existing chat rows and their controls are unchanged.

Responses-to-Chat conversion keeps later instructions at their original message
positions instead of merging them into the initial system message. Both the Chat
adapter and the function-only Responses adapter reject opaque compaction items
and unresolved history references before conversion. Ordinary text summaries and
tool-result data remain supported; native Responses forwarding is unchanged.

## Independent application identity

- Process: `copilot-bridge-atlas.exe` on Windows; `copilot-bridge-atlas` inside the Mac app
- Application ID: `com.alansprojects.copilotbridgeatlas`
- Default data directory: `%USERPROFILE%\.copilot-bridge-atlas` on Windows; `~/.copilot-bridge-atlas` on macOS
- Database: `copilot-bridge-atlas.db`
- Generated catalog: `copilot-model-catalog.json` inside the data directory

The app uses its own installer identity, settings, logs, startup entry, and WebView profile. Atlas creates its database in its data directory with its own application ID and schema version 1, and automatically rolls up and prunes request details older than 30 days.

Start-menu and desktop shortcuts use the installed executable's embedded icon.
They retain the application ID used by the running process, so taskbar pins do
not depend on a previous MSI product's icon cache. Existing pins created by
earlier installers can be repaired by unpinning Atlas and pinning it again from
the updated Start-menu shortcut.

## Develop and release

Requires Node.js from `.node-version`, pnpm 10.12.3, Python 3, and the pinned Rust toolchain. Windows builds also require Visual Studio C++ Build Tools and WebView2. Mac builds require macOS and Xcode Command Line Tools.

```powershell
pnpm install --frozen-lockfile
pnpm typecheck
pnpm test:unit --maxWorkers=4 --minWorkers=1
pnpm build
```

Run Rust tests with isolated application data:

```powershell
$atlasTestHome = Join-Path $env:TEMP ("atlas-tests-" + [guid]::NewGuid().ToString("N"))
$env:COPILOT_BRIDGE_ATLAS_TEST_HOME = $atlasTestHome
cargo test --manifest-path src-tauri/Cargo.toml --locked --offline -- --test-threads=1
```

Run the catalog validation script tests with `python -m unittest discover -s scripts/tests -v`.
The release workflow runs these alongside the frontend and Rust checks.

`pnpm build` dispatches to the Windows MSI or macOS Intel build for the current
host. `pnpm build:macos` explicitly builds the Intel package on a Mac, including
an Apple Silicon build host with the Intel Rust target installed. Windows cannot
build or run the native Mac bundle without Apple's SDK.

The Mac build uses `src-tauri/tauri.macos.conf.json`, the
`x86_64-apple-darwin` target, and `MACOSX_DEPLOYMENT_TARGET=13.0`. It writes
`Copilot-Bridge-Atlas-<version>-macOS-Intel.dmg` and its SHA256 file to `release/`.
The DMG contains the app and an Applications link. License notices ship in
`Copilot Bridge Atlas.app/Contents/Resources/BUNDLED_LICENSES.txt`, without a
disk-image license prompt. Signing is ad-hoc; no Developer ID certificate or
notarization credentials are configured.

On a Mac, validate the packaged WebView, generated catalog, and loopback proxy:

```bash
export COPILOT_BRIDGE_ATLAS_TEST_HOME="$(mktemp -d)"
cargo test --manifest-path src-tauri/Cargo.toml --locked -- --test-threads=1
pnpm build:macos
python3 scripts/check-macos-startup.py \
  --app "src-tauri/target/x86_64-apple-darwin/release/bundle/macos/Copilot Bridge Atlas.app" \
  --report .codex/validation/macos-startup.json
```

The startup check creates its own disposable data and synthetic model catalog,
preserves sentinel Codex files, and needs no Copilot sign-in. Run it with no
other Atlas instance open. Diagnostics are saved alongside its report.
`scripts/check-macos-bundle.py` verifies Intel Mach-O metadata, bundle identity,
version, icon, deployment target, code signature, and the mounted DMG.

The renderer and Rust backend ship together: request logs always include
`freshInputTokens`, normalized in Rust using the stored token semantics. Keep
that calculation in the backend. Copilot authentication uses the shared atomic
file writer, and HTTP client initialization or lock errors propagate to callers.
Malformed saved provider JSON is reported instead of being replaced with empty
settings. Protocol adapters and message-ID repairs remain necessary for existing
Codex conversations and Copilot's supported transports.

The Windows build checks packaged shortcut targets, icon sources, and application IDs before writing the MSI and SHA256 file to `release/`. Run `scripts/check-msi-shortcuts.ps1 -Path <installer.msi>` to check an existing installer. A reviewed PR targets `master` and release PRs include matching versions in `package.json`, `src-tauri/Cargo.toml`, and `src-tauri/tauri.conf.json`, plus `docs/releases/<version>.md`.

For a beta, run **Actions → Publish Beta → Run workflow** on `master`.
The workflow assigns one UTC label (for example, `Beta-2026-1217-1327`) to
About and both installer filenames. It publishes a regular GitHub release tagged
`beta-2026-1217-1327`. The most recently published build gets GitHub’s Latest
badge, whether beta or stable. Numeric package versions stay unchanged.
Beta builds skip update checks entirely. Download subsequent builds manually.

The Atlas Release workflow builds and checks each PR on Windows and the
`macos-15-intel` runner. PR artifacts include both installers and the Mac startup
report. The Intel build compiles once and retries only app/DMG packaging, up to
three attempts. A validation PR can keep the current version without publishing
a release.
After squash merge of a release PR, push an `atlas-<version>` tag pointing to
the merged commit. The workflow verifies that the tag is on `master` and matches
the package version. Publishing waits for both platform builds, verifies both
SHA256 files, and uploads the MSI, Intel DMG, and their checksums with the
checked-in release notes. The description begins with the pipeline run, UTC time,
branch, and commit. No manual upload is needed. Remove temporary PR branches
after merge.

[MIT license and copyright notice](../LICENSE).
