# When and how to add a test

Add a test for a promise someone depends on. A useful test catches a plausible change that would break that promise.

## Decide whether it earns a place

- **Bug fix.** Reproduce the reported failure at the boundary that exposed it. When practical, run the new test against the old implementation and check that it fails for the expected reason.
- **New behavior.** Cover the normal outcome plus the failure or boundary that changes what a caller can do. For a state transition, assert the resulting state and what survives a reload. For a denied request, assert that the upstream receives zero calls.
- **Refactor.** Run the checks that already cover the behavior. Add a characterization test if the refactor changes a previously untested decision, format, ordering, or recovery path.
- **No new promise.** Reuse an existing case for another spelling or boundary of the same rule. A rename, text adjustment, or implementation change can use the existing suite when it already protects the outcome.

Review the assertions before counting a case as coverage. For example, checking that a combo succeeds can miss a regression that dials both providers. Check which upstreams were called, in what order, and what the caller received.

## Pick the narrowest boundary

| Behavior | Where to test |
| --- | --- |
| Config, snapshots, vault and OAuth persistence, pricing, spend and GPU sizing | [Core Rust contracts](../../crates/mr-core/tests/contracts.rs) |
| Concurrent credential refresh and failure to persist a rotation | [OAuth refresh contracts](../../crates/mr-core/tests/oauth_refresh.rs) |
| Wire fields, translation and stream framing | [Dialect contracts](../../crates/mr-dialects/tests/protocol.rs) |
| Pure relay selection and argument scanning | [Relay contracts](../../crates/manarouter-relay/tests/selection.rs) |
| Output boundaries and tool-call safety after an upstream disconnect | [Stream recovery contracts](../../crates/manarouter-relay/tests/stream_recovery.rs) |
| Authentication, config mutations and API response shape | [Mounted conductor router](../../crates/manarouter-conductor/tests/control.rs) |
| Panel decisions that need no DOM or browser | [Panel Node contracts](../../panel/test/contracts.test.mjs) |
| Forms, focus, layout, navigation and browser-only behavior | [Chromium workflows](../../panel/test/browser.e2e.mjs) through the gateway fixture |
| CLI and service interoperability, real HTTP forwarding, shutdown and recovery | [Gateway smoke tests](../../tests/smoke_e2e.py) |
| Precompiled install, upgrades and service wiring | [Installer fixture](../../tests/test_installer.py) |
| Fine-tuning validation and persisted job state | [Fine-tuning fixture](../../deploy/modal-finetune/test_app.py) |
| Mock fault inputs and benchmark accounting | [Mock upstream](../../tools/mock-upstream/src/faults.rs) and [benchmark harness](../../tools/bench/src/harness.rs) |

Start with a public function or route. Do not write comments in test files; let test names and assertions carry the intent. Assert behavioral contracts through public boundaries rather than scraping source code or pinning private implementation details. An inline Rust test can cover a private invariant when exercising it through a public boundary would require a large or ambiguous fixture. Keep storage, protocol and rendering assertions separate when each has a different failure signal. Reserve a process or browser test for effects that require the extra layer. Performance budgets go in a benchmark with the build, machine, workload and CPU cap recorded. The [routing proofs](../routing.md#what-proofsroutinglean-establishes) model pure decisions. Keep executable tests where those decisions meet Rust inputs and outputs.

Use deterministic inputs. Pass a known timestamp, close a scripted stream, or wait for an observable condition with a bounded timeout. Use per-test temporary paths and ephemeral loopback listeners. Avoid process-wide environment changes in parallel Rust tests. Put synthetic credentials into the fixture through the normal secret path. Keep real credentials, production directories and paid upstream calls out of automated checks.

## Run the relevant checks

Run these commands from the repository root.

```sh
cargo test --workspace --locked --all-targets
node --test panel/test/*.test.mjs
python3 tests/test_installer.py
python3 deploy/modal-finetune/test_app.py
cargo test --locked --manifest-path tools/mock-upstream/Cargo.toml
cargo test --manifest-path tools/bench/Cargo.toml
cargo build --workspace --locked
python3 tests/smoke_e2e.py
```

The installer test uses fake download and service manager commands and runs on Linux. For Chromium, use Node 24 and install the browser in a disposable directory.

```sh
browser_tests="$(mktemp -d)"
npm install --prefix "$browser_tests" --no-save playwright@1.66.0
"$browser_tests/node_modules/.bin/playwright" install chromium
PLAYWRIGHT_MODULE="$browser_tests/node_modules/playwright" \
  MANAROUTER_TEST_BROWSER=1 python3 tests/smoke_e2e.py
```

The gateway fixture disables background quota refresh and public version lookups. Set `MANAROUTER_TEST_BIN_DIR` to test a different build. Prebuild before applying a CPU cap. See [staging and testing](staging-and-testing.md) for staging port assignments and the systemd limit.
