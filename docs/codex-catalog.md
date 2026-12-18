# Atlas Codex Catalog

Atlas combines Copilot capabilities with unchanged OpenAI Codex instruction data.
The instruction source is pinned to OpenAI Codex release `rust-v0.178.0`, commit
`1009efd55b938f3e7c7e04d2ca19e4e54b2d389d`, file
`codex-rs/models-manager/models.json`. Generation never reads `models_cache.json`
or fetches a newer prompt at application startup.

| Generated model ID | OpenAI instruction entry |
| --- | --- |
| `gpt-6-astra` | `gpt-6-astra` |
| `gpt-6-luna` | `gpt-6-luna` |
| `gpt-6-sol` | `gpt-6-sol` |
| `gpt-6.1-sol` | `gpt-6.1-sol` |
| `gpt-6.1-terra` | `gpt-6.1-terra` |
| `gpt-6.2-astra` | `gpt-6.2-astra` |
| `gpt-6.2-sol` | `gpt-6.2-sol` |
| `gpt-6.3-astra` | `gpt-6.3-astra` |
| Every other ID, including non-GPT models | `gpt-6-astra` |

Matching is case-insensitive for these exact GPT-6 IDs. GPT-6.2 Astra and Sol
share the same base prompt upstream but have distinct nested policies, so Atlas
copies each complete profile. The fallback deliberately
retains OpenAI's GPT-6 identity wording, as requested. It does not change the
actual model ID, provider, routing, enabled choices, or billing model.

## Sources

- `src-tauri/src/resources/codex-model-template.json` contains the small,
  model-neutral Codex compatibility profile.
- `src-tauri/src/resources/openai-codex-instructions.json` contains the eight
  complete, unchanged upstream `model_messages` objects, source provenance,
  and SHA-256 fingerprints. The former Atlas-authored prompt is removed.
- Model identity, context limits, parallel calls, image input, and supported
  reasoning efforts come from the Copilot capabilities stored by catalog refresh.
  The optional existing Ultra mapping remains unchanged.
- For `gpt-6.3-astra` with a native Copilot Responses route, Atlas adds `audio`
  to the generated input modalities. Copilot’s vision flag still controls images.
  Audio is a capability of this specific model and route, not a blanket GPT default.
  Atlas forwards native audio and client-side video tool messages without decoding
  them. A video helper is still required; see [#104](https://github.com/Alan-s-projects/copilot-bridge-atlas/issues/104).

The audio catalog requires Codex 0.145.0 or later. Earlier clients can reject an
entire catalog containing `audio`. Upgrade all clients sharing the file or disable
GPT-6.3 Astra in Settings → Models before loading the catalog in a legacy client.
After installing Atlas, reload Codex so it reads the regenerated catalog.
Whether audio attachments are available in the UI depends on the Codex client.

The generator copies the entire selected `model_messages` object, not only its
opening template. Persistent, approval, collaboration, agent, confirmation-policy,
and other instruction sections remain as upstream supplied them, including nulls.
It mirrors `instructions_template` into the legacy `base_instructions` field,
matching OpenAI's legacy serialization approach.

No instruction text is trimmed, reworded, appended, or rendered by Atlas.
Trailing newlines and literal `{{connector_id}}` examples are preserved.
Compatibility metadata cannot inject a second set of instruction overrides.

`scripts/vendor-openai-instructions.py` performs the mechanical extraction.
Run it with `--check` to compare the snapshot against the exact remote commit
without writing files. Tests also verify prompt and whole-object fingerprints.
Attribution and Apache-2.0 license/NOTICE content are retained in
`THIRD_PARTY_NOTICES.md` and `BUNDLED_LICENSES.txt`; the latter is distributed
in the MSI's `LICENSE.rtf`.

For each Codex release review, run
`python scripts/vendor-openai-instructions.py --compare-ref <release-tag-or-commit>`.
This read-only check compares all nested instruction values against the saved
snapshot, distinguishes absent keys from explicit nulls, and reports untracked
GPT-6 profiles. Exit code 1 means a maintainer review is needed; it does not
establish incompatibility or update the pin automatically. `--check` remains
the separate fidelity check against the already-reviewed pin.
The `rust-v0.178.0` refresh adds the dedicated `gpt-6.1-terra` profile so all
upstream GPT-6 profiles are tracked with zero drift.

When a refresh is warranted, update the pin and maintained profile list in the
vendor script and Rust validator together, regenerate the snapshot and licenses,
then update fingerprints, notices, and this document. Run the Rust catalog tests,
Python instruction checks, and synthetic fresh-thread and model-switch captures
against the target Codex client. Record the reviewed source commit in release
notes when the refresh ships. See issue #47 for the maintenance checklist.

Atlas explicitly selects shell-command and freeform-patch compatibility. Tool
output truncation and the effective context budget are client-side policies.
Reasoning summaries, verbosity control, original-detail images, and native search
are not advertised based on another model's flags. Missing image and parallel-call
declarations stay conservative. Missing reasoning declarations expose `none`.
The existing 128K context fallback applies only when neither model metadata nor
an explicit context value is available.

The instruction change affects Atlas's generated catalog only. It neither
modifies global Codex configuration nor adds another settings switch.

## Installed-Client Checks

The earlier three-profile snapshot was accepted by both installed clients on
September 27, 2026:

- Codex Desktop 26.924.2738.0, bundled CLI `0.158.0-alpha.2.1`.
- Standalone CLI `0.146.1`.

Checks use isolated `CODEX_HOME` and temporary workspaces. They do not read or
rewrite the user's Codex configuration. Windows test sessions explicitly use the
unelevated workspace-write sandbox, not unrestricted execution.

To prepare a fixture from an existing Atlas catalog, use:

```powershell
python scripts/check-codex-catalog.py --source-catalog <current-catalog.json> --prepare-settings <settings-fixture.json>
$env:ATLAS_CODEX_CATALOG_SETTINGS = "<settings-fixture.json>"
$env:ATLAS_CODEX_CATALOG_OUT = "<generated-catalog.json>"
cargo test --manifest-path src-tauri/Cargo.toml --lib export_catalog_compatibility_fixture -- --ignored
python scripts/check-codex-catalog.py --codex <codex.exe> --catalog <generated-catalog.json> --capture --report <capture-report.json>
python scripts/check-codex-catalog.py --codex <codex.exe> --catalog <generated-catalog.json> --capture --fresh-threads --models gpt-6-astra gpt-6-luna gpt-6-sol gpt-6.1-sol gpt-6.2-astra gpt-6.2-sol gpt-6.3-astra gemini-3.8-flash grok-4.7
```

The capture server is local and synthetic. It verifies catalog loading, streamed
turn completion, model switching, and the instructions actually sent in Responses
requests. `--models` selects the models to exercise; `--fresh-threads` checks each
initial base prompt independently. The default checks switching within one thread.
`--live <loopback-Atlas-base-url>` instead forwards those synthetic tasks
through the local bridge, consumes upstream tokens, and checks that the selected
models read, patch, and verify a temporary file. Only the test
fixture and synthetic instructions are sent, never private repository contents.
The script requires Python 3.12 or newer.

Both installed clients preserve the thread's initial `instructions` value when
switching models, and deliver the selected model's new literal prompt inside a
developer `model_switch` message. Validation checks the initial base against a
known catalog prompt and compares every request's latest applicable instruction
text, not just the first request. Literal example placeholders cannot bypass
verification. Fresh-thread captures match each selected profile directly.

Codex `0.163.0` sends the initial base prompt as the first developer input
message instead of the older top-level `instructions` field. The checker accepts
both observed formats and still compares the complete literal prompt, including
trailing newlines. User text or a later developer message cannot substitute for
the initial base prompt. Model-switch verification still requires the latest
switch message to contain the selected model's unchanged template.

The October 17, 2026 macOS review checked the four profiles then bundled and two
fallback models with Codex `0.163.0`: six fresh conversations and seven turns
in one conversation, including switching back to GPT-6.1 Sol. All turns
completed against a local synthetic server. The checks preserved literal base
and model-switch instructions, the active default collaboration template, and
workspace-write permission context.

For the `rust-v0.169.1` refresh on November 18, 2026, the macOS CLI loaded
the Atlas-generated catalog and completed seven fresh conversations and
eight turns in one conversation, including switching between GPT-6.2 Astra
and Sol and switching back to Astra. All synthetic Responses captures
matched the expected prompts.

For the `rust-v0.177.4` refresh on December 14, 2026, Codex CLI `0.146.0` on
Windows loaded the Atlas-generated catalog and completed eight fresh
conversations and nine turns in one conversation, including switching to
GPT-6.3 Astra, back to GPT-6.2 Astra, and to a fallback model. All synthetic
Responses captures matched the expected prompts.

| Upstream template | Characters | Words |
| --- | ---: | ---: |
| GPT-6 Astra | 21,175 | 3,268 |
| GPT-6 Luna | 17,793 | 2,744 |
| GPT-6 Sol | 18,748 | 2,903 |
| GPT-6.1 Sol | 21,524 | 3,320 |
| GPT-6.1 Terra | 21,175 | 3,268 |
| GPT-6.2 Astra | 25,933 | 3,973 |
| GPT-6.2 Sol | 25,933 | 3,973 |
| GPT-6.3 Astra | 18,141 | 2,842 |

These full upstream prompts are longer than the former Atlas-authored prompt.
No token or cost reduction is claimed. Tool definitions, other developer
instructions, history and caching still affect actual request usage.

## Regression Coverage

Rust tests enforce upstream hashes and complete-object equality, per-model/fallback
selection, capability defaults, reasoning choices, and context limits.
Python checks cover all-request comparisons, literal examples, legacy fields,
conflicting prompts, and stale model-switch messages.
A pricing matrix independently reconciles
all bundled models at below/exact/above tier boundaries, including cache reads,
cache writes, output-only requests, and zero/custom multipliers. Request line items
must reconcile with model totals, average costs, filtered summaries, provider totals,
and trends at the aggregate API's six-decimal precision.
