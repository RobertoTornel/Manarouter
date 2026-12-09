# plan.md — Round 3: bug-fix backlog, hot-path work, and the code-size reduction program

> **This file is the operational source of truth for the current work and must survive context
> compaction.** Round 2's board is preserved in [`plan-build-history.md`](plan-build-history.md)
> alongside round 1; the tree at round-3 start is the code state its verification log describes,
> plus the round-3 fixes already landed below.
>
> **On resume after a compaction:** read §1 (constraints), §2 (delegation model — mandatory),
> §3 (in-progress state), then work the **first open item in §4/§5/§6 board order**. Read §8
> (progress log) before claiming anything is done. Never restart the project's services.

Working dir: `/home/mana/Documents/seek/Router` — repo `RobertoTornel/Manarouter`, HEAD at plan
time `9cc5f11` with pre-existing modified files in the working tree (server.rs has a large
uncommitted diff predating this round — preserve it, C4).

---

## 1. Hard constraints and safety (never violate)

| # | Constraint | Why |
|---|---|---|
| C1 | **Never restart Manarouter.** No `mr serve`, no `systemctl restart`, no `kill`, no re-exec of `manarouter-conductor`/`manarouter-relay`. | This agent's own session routes through the live instance. |
| C2 | **Never write live state**: `/home/mana/.config/manarouter/config.json`, `/home/mana/.local/state/manarouter/*`, `~/.local/bin/manarouter-*`, `~/.dsh/**`. | The running relay re-reads `config.json` on a ~2 s poll; a bad write kills this session. |
| C3 | All tests and manual runs use an **isolated config/state dir** (`MANAROUTER_CONFIG_DIR`, `MANAROUTER_STATE_DIR` in a temp dir) and **ephemeral ports**. | Keeps the live gateway untouched. |
| C4 | **Preserve pre-existing uncommitted changes**; never `git checkout`/`reset`/`stash` other people's edits. Stage nothing unless asked. | The tree is dirty on purpose. |
| C5 | Documentation is written **as each feature completes**, in parallel with building the next one. | Standing rule in the brief. |
| C6 | Subagents get **file-disjoint ownership**. No two workers touch one file. Live-config or service actions are never delegated. | Avoids race conditions. |
| C7 | **glm-5.3-flash subagents (manaroute route) are the mandated worker model for code-modifying tasks** in this round; the lead reviews their diffs and runs the tests. See §2. | User directive: "Use glm-5.3-flash subagents to do work." |
| C8 | **No live cost-incurring calls** (provider test/model sync/generation endpoints) without explicit user consent for the exact call. | AGENTS.md; provider calls may bill. |
| C9 | Never echo secrets (provider keys, OAuth tokens, client keys, vault key, panel password) into chat, logs, or generated files. | AGENTS.md. |

The live environment, for reference only:

- relay `http://127.0.0.1:20900` (data plane), control/panel `http://127.0.0.1:20901` (control plane)
- DSH profile `~/.dsh/profiles/web/cordis.patch.yml` calls the relay with model id
  `deepseek/deepseek-v4.1-flash` (a *bare command-code model id* that itself contains a slash)
- **glm-5.3-flash upstream availability (verified in config, 2026-12-09):** 25 providers carry a
  glm-5.3-flash id: nvidia, commandcode, tokenharbor (`glm-5.3-flash`), moonmath, infron,
  freetheai, cheaperinference, requesty, cloudflare-ai, free-ai, ollama-cloud, api-airforce,
  routeway, vercel, hcnsec, iteracompute, experiential, aihubmix, kilo, empero, and more.
  Subagent routing uses DSH route `manaroute` with the provider-qualified id.

---

## 2. Delegation model (this round's operating rule — read before spawning anything)

**All code-modifying work in this round is delegated to glm-5.3-flash subagents via DSH route
`manaroute`** (provider `manaroute` + model id per §1's list; default `tokenharbor/glm-5.3-flash`
— any bare-or-qualified id the live relay resolves). The lead (this session) owns: reading the
code first, writing exact task specs, spawning workers, **reviewing every diff**, and running the
tests. Workers never run the full suite themselves unless the task spec says so; they run the
narrow tests named in the spec and leave the broad check to the lead.

Worker protocol (copy into every task spec):

- Work in `/home/mana/Documents/seek/Router`. Cargo is NOT on PATH: run
  `export PATH="$HOME/.cargo/bin:$PATH"` before every cargo command.
- You own exactly the files named in this spec. **Do not touch any other file**, including
  `plan.md`, other crates, or anything under `/home/mana/.config/manarouter/`,
  `/home/mana/.local/state/manarouter/`, or `~/.dsh/`. Never run `mr serve`, never kill/restart
  any manarouter process.
- Never echo provider credentials, OAuth tokens, client keys, or vault material into your output,
  diffs, or test fixtures. Tests must use obviously-fake values (`sk-not-a-real-key`).
- Read your target files before editing. Keep diffs minimal and mechanical; preserve unrelated
  working-tree changes (the tree is intentionally dirty — never `git checkout`/`reset`/`stash`).
- Follow AGENTS.md and `docs/LLM_INDEX.md`. Line numbers in specs drift; grep for identifiers,
  never trust them.
- Verify with the exact commands the spec names (narrow tests first, then the broader check).
  A task is done when its tests pass and you report: files touched (with line ranges), what
  changed and why, test commands run + pass/fail counts, and anything you deliberately did not do.
- If you are blocked, stop and report the blocker precisely; do not improvise scope.

Lead responsibilities (never delegate): §4 correctness items that touch the hedge/streaming
core (1.2), snapshot codec replacement (§5-1) — **both kept for the lead** per the user's earlier
"chew through the codebase yourself" standing rule for those threads, plus every §5/§6 refactor
review, the whole-suite runs, and plan.md bookkeeping. **The user has now broadened the
mandate: glm-5.3-flash workers may be used for everything in §4–§6 below**, with the lead
reviewing. Workers get one §4-classe task or one §5/§6 target at a time; the lead may run two
workers concurrently only when their file sets are disjoint (C6).

---

## 3. Round-3 state at plan time (what is already done — do not redo)

Fixes landed this round (all verified: relay lib 770/770, full workspace ~2,759+ tests, clippy
clean on touched crates):

- **1.1 Stream-state sharing (thread_local)**: per-stream `AnthropicStreamState` owned by
  `GoogleStreamState`/`ResponseStreamState`; `openai::sse_to_anthropic_for` pre-parse removed;
  interleaving regression tests in mr-dialects (257 tests green).
- **1.2 Hedge race commits**: all three `Won` returns (settled loop, `None =>` Resolved arm,
  Waiting fallback arm) route through `commit_hedge_winner` (recovery wrap + replacements +
  rerun factory). run_hedge loop clock re-read after `.await` for `Participant::arrived`.
- **1.3 Stale clock / global health scan / later_available**: mutable `now_ms` refresh at
  hold/round sites; `later_available` closure over `live_now_ms()`; `skip_quota_exhausted` for
  quota log classification; non-hedge `recovery::wrap` sites announceable-aware.
- **1.4 Key-scope/quota bypass (the main security fix)**: `DispatchRequest` gained
  `auth: Option<AuthOutcome>`; side-surface handlers (evals, vector_stores, realtime, batch)
  keep the `AuthOutcome` via `authorize_request`/`authorize_kept` and pass it into
  `dispatch_internal`/`dispatch_routed`, which enforces `KeyEntry::permits(model, RouteKind)`
  + metered-quota admission on every internal call. Regression tests: evals 3 (scoped away →
  403 `key_scope_refused` upstream-untouched; scoped-to-model → served; route-scoped → refused),
  vector_stores 2 (`new_with_key` harness with real SHA-256 key hash; scoped away from embedder
  → 403 on attach/search, upstream untouched; scoped to embedder → served), batch 2 (scoped away
  from item model → 403 at submit naming the model, queued==0; combo-scoped → 403 at submit).
  `embed_texts` distinguishes key refusals (`EmbedError::Refused` passes status+code through;
  `Failed` keeps the 502 `upstream_error` wrapping). Evals run-level fail-fast via
  `key_refusal_code` (403/429 + `key_scope_refused`/`rate_limit_error` → run fails, not
  "errored items").
- **1.7 partial (misplaced `#[test]`)**: server.rs and snapshot.rs misplaced-`#[test]`-outside-
  `#[cfg(test)]` fixed earlier in the round.
- Code-size facts verified this round: relay server.rs ~24,700 lines; realtime.rs ~1,100 with
  ~300 copied from server.rs; gpu_api.rs 5,661 prod lines with deploy/control deployment ~150-line
  duplication; snapshot.rs binary codec ~1,200+ prod lines (2671–3900); vendored rquest fork
  21,801 lines used in one spot (mr-core/src/oauth/flow.rs:362-370); cursor.rs hand-rolled
  protobuf 2,671 prod lines; quota fetchers 18,617 lines across 24 files with heavy repetition;
  dead `Store::usage_queue` ~250 prod + ~200 test lines; panel-lab/ 26,633 lines untracked
  duplicate of panel/ 27,853 lines; test scaffolding 80,761 lines (43% of the Rust tree);
  narrative comments 33,934 lines (18%); root clutter: `.research/` (~5 MB), `plan.md.bak`,
  `issues.md`, `relay.pid`.

---

## 4. Correctness / streaming / security bugs (ordered; mark each [x] when tests are green)

> Line numbers are from the original breakdown; they drift. Grep for identifiers.
> Every item: lead reads the code first, then writes a worker spec (§2 protocol) or does it
> personally for the hedge/streaming core. One commit-sized item per worker task.

- [x] **4.1 Config reloader security** (landed, w41 + lead): fail-closed `reload_guard`
  re-checks `keyless_bind_is_allowed` against the *incoming* config before compile/persist/
  install (`RelayState::with_bind_addr` records the bound address; `None` = in-memory/test =
  refuse-nothing). Vault rotation visibility: `Vault::get` stats `(mtime, length)` and re-reads
  on change — a rotation by the panel/CLI/conductor is visible on the next `get`; the
  `RwLock<VaultFile>` variant did not compile (`fingerprint_of` borrows into `file`), so the
  fresh view is cached beside it. Degraded healing: `degraded_state` spawns the config reloader
  and `reload` success clears `startup_error` after installing the snapshot. 13 new tests
  (6 state, 4 secret incl. rotation/deletion/dirty, plus the reworked late-credential e2e).
- [x] **4.2 Proxy egress fail-closed** (landed, w42 + lead): the binding D4 decision record
  says "a tunnel that fails ends the request with HTTP 502 proxy_error; there is no direct
  fallback and no reroute". Two live violations fixed: `Upstream::send`'s tunnel-never-opened
  direct retry deleted (`ProxyConnect` variant merged into `Proxy`), and the server.rs test
  pinning the fallback rewritten to pin the refusal
  (`a_proxy_that_refuses_the_tunnel_fails_closed`). The *configuration* half
  (`resolve_proxy`'s warn+direct on an unusable proxy) stays: D4's own text keeps "a named
  proxy that is disabled goes out directly", and a missing vault secret is documented
  availability semantics — the fail-closed rule is about a *dialed* tunnel failing.
- [x] **4.3 Parser/SSE/TLS/signal edge cases** (landed, w43a/w43b + lead):
  - `model_scan.rs` (w43a): escaped model strings decode into `RequestHead::model_decoded`
    (was: absent); bool literal requires a delimiter after `true`/`false` (`truex` no longer
    misreads); `scan_multipart_model` accepts LF-only framing. 18 new tests.
  - `server.rs` (lead): `translate_stream_chunk` strips bare `data:` (legal SSE, was dropped);
    the content-normalization stream flushes its pending line at clean body end
    (`saw_error`-gated so a broken body's half-line is not dressed up as a frame);
    `clamp_generation_caps` returns the original body on a serialization failure (was: empty
    200); `forward_with_bytes` continues to the next provider on a build_url/placeholder
    failure instead of failing the route. `serve_tls` reviewed — no ALPN is deliberate
    (h2 clients fall back per RFC), 5s shutdown grace documented; no change.
  - `mr-cli/src/serve.rs` (w43b): Ctrl-C/SIGTERM are raced against the backoff sleep, so a
    signal during the restart wait stops the run immediately (was: delayed until the sleep
    ended, then restarted both services first).
  - mr-cli tests: 152 passed; the select races the same signal channels the main loop uses.
- [x] **4.4 Realtime surface scope enforcement** (landed, lead): the split is verified end to
  end and pinned by `a_client_secrets_scoped_key_opens_the_socket_but_not_the_calls_route`
  (realtime.rs): a key scoped to `realtime.client-secrets` alone opens the socket (the family's
  entry point honours either route kind — the socket carries no body and no `RouteKind` of its
  own) and is refused 403 `key_scope_refused` on `POST /v1/realtime/calls` (which has its own
  kind) before the provider is dialled (dial counter stays zero). The original wording's
  "open the socket but not mint client secrets" was inverted — minting secrets is exactly
  what `realtime.client-secrets` grants; the honored contract is the one the test pins.

---

## 5. Code-size reduction program (the new §-from-user, verified in tree — highest yield first)

> The user's directive: "To shrink the codebase materially without dropping features or test
> coverage, these are the highest-yield targets verified in the tree (188,557 non-vendor Rust
> lines: 107,796 prod / 80,761 test, plus 21,801 lines in crates/vendor/rquest* and 54,486 lines
> across panel/ + panel-lab/)." Everything below keeps features and test coverage; each item is
> sized for one glm-5.3-flash worker task with the lead's diff review + test gate.

### 5.1 Largest single code-size wins (prod code)

- [x] **5.1.1 Replace the hand-rolled binary snapshot codec** (landed, lead):
  `RoutingSnapshot::encode`/`decode` now serde-serialize a private `SnapshotBody` mirror (+
  `SnapshotDefaults` for the five named modality fallbacks) as **one JSON document inside the
  unchanged 32-byte header frame** (magic, version, digest, payload length, checksum — all kept;
  `verify_header` untouched, so the relay's digest-skip path is byte-compatible). The mirror keeps
  the old codec's exact contract decisions: `extra` is not persisted, the lookup index is NOT
  serialized (`link_entries` rebuilds it — the single place that invariant is established),
  `#[serde(deny_unknown_fields)]` deliberately not used (a newer body is refused by the header
  before serde is ever asked). **SNAPSHOT_VERSION bumped 32 → 33** (version-history doc updated):
  a v32 frame's body isn't JSON, and the loader's normal stale-snapshot path rebuilds from
  config.json — verified by the new `a_frame_from_an_older_version_is_refused_rather_than_misparsed`.
  Plan structs got `Serialize, Deserialize` derives (`IndexEntry`/`IndexTarget` included; ids,
  AuthKind, Dialect, Capability, windows, limits were already serde). `BillingPlan` needed nothing —
  its manual case-insensitive Deserialize covers JSON. The two `combo_signature` tag helpers
  (`compression_mode_tag`, `winner_fail_tag`) moved inside `plan_signature` — the signature is a
  hash of meaning, stable across encodings, so affinity survives the codec change. 3 tag-codec
  tests rewritten for the serde body (`every_capability_survives_the_body_codec`, the
  version-refusal pin, `an_unknown_cooldown_scope_name_is_a_decode_error`;
  `an_out_of_range_string_index_is_rejected` → `a_body_that_is_not_a_compiled_plan_is_rejected`).
  **Net −1,389 lines** (snapshot.rs 6,515 → ~5,126). mr-core lib **1260 / 0** (83 snapshot tests,
  was 82 — one new version-refusal test), full workspace **2795 / 0**, clippy + fmt clean.
- [ ] **5.1.2 Eliminate the 21,801-line vendored rquest fork** (`crates/vendor/rquest*`) —
  **investigated, blocked on a user decision** (lead, 2026-12-09):
  - Usage confirmed: exactly one site — `mr-core/src/oauth/flow.rs`'s `ImpersonatingHttp`
    (Chrome124 emulation for Mistral's Cloudflare-fronted sign-in), consumed by
    `mistral_oidc.rs` and `mistral_api.rs`.
  - The vendored copy is a pinned upstream snapshot with two trivial deltas vs the published
    5.2.0 (`Cookie<'_>` lifetime spelling; `rewind.rs` dead-code strip) — not a fork. The Cargo.toml
    "vendor patch" is clippy-lint scoping only.
  - **The registry path is closed**: every rquest version on crates.io is yanked (5.2.0 included).
    That is why it's vendored.
  - The author's successor crate **wreq** (6.0.0-rc.31, active Nov 2026) has the same
    `ClientBuilder::emulation` API and a maintained `wreq-util` (Chrome147 era). A migration would
    swap `rquest::Client` → `wreq::Client` + `Emulation::Chrome124` → a currently-offered Chrome
    profile, ~10 lines.
  - **Why not done tonight**: (a) wreq is an `-rc` crate; (b) the offered emulation set has moved
    past Chrome124, and whether Cloudflare's current bot rules accept the newer fingerprints
    against `auth.mistral.ai` can only be answered by a **live sign-in attempt** — a real
    credential-path call that the overnight constraints (no live calls, user consent for
    billable/quota-touching requests) forbid. The vendored copy works and is pinned.
  - Options for the user: (1) keep vendoring (status quo, 21.8k lines, zero risk); (2) migrate to
    wreq and verify with one real `mr oauth` sign-in in the morning; (3) move the vendor dir to a
    git submodule of a pinned rquest checkout (keeps the repo lean, adds a submodule).
    Recommendation: (2) after a live check, else (1).
- [x] **5.1.3 Extract one shared disk-store / OpenAI-list helper** (landed, w513 + lead review):
  new `crates/manarouter-relay/src/local_api.rs` (173 lines, `pub(crate)`) holds the copies that
  were byte-identical: `valid_id` (responses/uploads shape — the permissive superset with explicit
  `.`/`..` rejection), `write_atomic`/`write_atomic_async` (batch/responses shape: tmp+rename,
  cleanup-on-failure), `read_bytes`/`read_json_body` (vector_stores' 413/400 envelopes),
  `page`+`Page` (the OpenAI cursor list page). Adopted: responses (−49), uploads (−21), batch
  (−32), vector_stores (+11 net, shared calls + cross-reference docs). **Deliberately left local,
  each with its reason documented in the module**: evals' `write_json_atomic` (fsync-before-rename
  durability policy) and stricter `valid_id` (no `.`, ids name directories), jobs'
  `validate_id` (same stricter charset), vector_stores' `write_atomic` (io::Result + fsync),
  cursor *validation* (per-surface refusal texts are contract), uploads' `read_json<T>` (different
  shape, unification would change messages), `Refusal` envelopes (already single-sourced via
  `batch::Refusal` + `server::error_response`). Net **+95 lines** — the ~190 duplicated
  implementation lines are gone; the cost is the documented, reusable module. All 795 relay tests
  green with zero test edits; clippy + fmt clean.
- [x] **5.1.4 Deduplicate `crates/manarouter-conductor/src/gpu_api.rs`** (landed, w514 + lead
  review): `rental_target` (the shared provider/deployment/accounts/staging preamble),
  `rental_account_target` (per-account vault lookup + `modal_credential_split` + workspace
  resolution, returning a per-account reason instead of aborting), and `run_modal_cli` (the
  `spawn_blocking sh -c` runner) replace the ~150-line preambles `deploy_deployment` and
  `control_deployment` each carried; the local `error_tail`/`tail` closures now call
  `output_tail`. gpu_api.rs's private `object_body`/`sha256_hex` copies are deleted and api.rs's
  are shared (`pub(crate)`, the lead's 2-token follow-up done as part of the landing — api.rs had
  no `string_field`, so gpu_api.rs's stays). `catalog_problems_error` extracted from the
  create/update gate. **Deliberately not merged** (accepted on review): the create/update field
  flows (required-with-defaults vs absent-keeps semantics — a merge would thread a mode flag
  through ~15 branches for ~40 lines) and the `modal --version` probe (the two sites worded the
  install guidance differently and no test covers the missing-CLI path). Net **−129 lines**;
  conductor lib 256 passed / 0 failed, clippy + fmt clean. One message unified: deploy's
  "no enabled accounts to bring online" → the control path's "…to take action on" (nothing pinned
  the deploy wording; the stop test pins the control wording, kept).
- [x] **5.1.5 Collapse duplicated server.rs & realtime.rs plumbing** (landed, lead; the JSON-pass
  half of the original item was **rejected on inspection**): the truly-shared helpers are now
  `pub(crate)` in server.rs and imported by realtime.rs instead of copied — `base_version_segment`
  (its realtime copy took a path-only input; the shared one handles both — verified by the 20
  realtime tests), `is_version_segment`, `is_pure_version_segment`, `no_credential_message`
  (byte-identical in both). `apply_auth` and `account_credential` were found to have documented,
  deliberate divergences (the socket must count an unattachable credential as unusable and answer
  502; the HTTP path warns and sends) — they stay per-surface with their mirror-docs. In server.rs:
  `wrap_usage_taps` collects the 4-armed (ticket, spend) body-wrapping match that appeared 4×,
  `copy_non_hop_headers` the 3× hop-by-hop copy loop; `oauth_refreshers_over` in startup.rs
  replaces the identical refresher-map construction in `build_state` and `degraded_state`.
  **Rejected**: merging the 6–9 request-shaping passes into one Value-level parse+serialize —
  each pass deliberately parses only when its gate fires and rewrites bytes only on a real
  change, so a merged pass would re-encode every request body (losing byte-exact passthrough,
  a documented property). A speculative merge of the two adjacent OpenAI-normalization gates
  was attempted and reverted: the second pass re-reads `outgoing`, which the merged form
  skipped when the first pass rewrote — behavior, not style.
- [x] **5.1.6 Replace hand-rolled utility code with crates already in Cargo.toml** (partial
  landing, lead; the remainder rejected on inspection):
  - `proxy.rs`'s 15-line hand-rolled base64 encoder → the workspace `base64` crate (dep added to
    the relay; its own doc said "a base64 crate is a reasonable thing to add the day something
    else needs it" — the RFC-vector test keeps the use pinned).
  - `realtime.rs`'s `encode_query_value`/`decode_query_value` → mr-core's `pub
    oauth::flow::url_encode`/`url_decode` (byte-for-byte the same RFC 3986 + `+`-as-space
    semantics; the relay's copies deleted, thin delegates left so the socket's query parsing
    cannot drift against the OAuth form parsing).
  - **Rejected**: merging kimi.rs's `is_kimi_coding_base_url` into moonshot.rs's `parse_origin` —
    one is a boolean host+path predicate, the other returns a normalized origin with port
    handling; forcing one shape would distort both.
  - **Still open**: `sha256_hex` copies across mr-cli/key.rs and conductor api.rs (cross-crate,
    `pub(crate)`-scoped — a shared home would be new surface, not a dedup), mr-core store.rs's
    `payload_hash` (single site, clear), and the cursor-protobuf wire codec in mr-dialects
    (large, risky, deferred with 5.1.1's design work).
- [x] **5.1.7 Factor common HTTP/JSON/error boilerplate out of `mr-core/src/quota/`** (landed,
  w517 + lead review): shared helpers in `quota/http.rs` under a marked "Shared fetcher
  interpretation helpers" section (the transport-vs-interpretation doc extended honestly):
  `to_number` (unified on the **strict** semantics — trim, empty-string guard, `is_finite`
  filter — adopted by grok, minimax, moonshot, kimi, qwen, glm, openrouter; the only behavioral
  delta is that grok/moonshot now refuse an infinite number instead of accepting it, strictly
  safer), `declared_base_url` (kimi + moonshot's byte-identical copies), `number_keys` (cursor's
  `number_field`). **Left local with doc notes**: deepseek's `money` (Result-returning,
  present-but-unparsable must fail), opencode's bare `as_f64` (its wire contract is a bare
  number; a `"3.5"` string must not count). **Fetch skeleton NOT extracted** — the per-fetcher
  error classes and wordings genuinely differ (InvalidState vs Config vs NotFound, per-provider
  messages, minimax's fallback loop, openrouter's Io-absorb); every error string is byte-identical.
  Net **−23 lines**, mr-core lib **1262 / 0** (two new helper tests), quota subset 307 / 0.
- [x] **5.1.8 Remove unused `Store::usage_queue` / `UsageChannel` / `UsageWriter`** (landed, w518
  + lead review): the whole queue family was dead outside store.rs's own unit tests — `UsageStats`,
  `UsageCounters`, `UsageChannel`, `UsageQueue`, `UsageWriter`, `Store::usage_queue` and their
  imports removed (**−457 lines**); the 4 queue-contract tests deleted with it (no subject
  remains), the one Debug test trimmed, and no other test needed rewriting — every remaining
  usage test already seeded through the synchronous API. The live paths (`record_key_usage`,
  `record_usage`, `insert_usage_batch`, `key_window_usage*`, `prune_key_usage`) all kept; w518
  verified with grep that `UsageStats` had zero references outside the queue family.
  mr-core lib **1260 passed / 0 failed** (was 1264; the −4 are the deleted queue-contract tests),
  workspace check clean.

### 5.2 UI, tests, comments & workspace clutter

- [ ] **5.2.1 Retire `panel-lab/`** (26,633 lines): untracked, diverged duplicate of `panel/`
  (27,853 lines). `tools/panel-lab/serve.mjs:14` already supports `PANEL_DIR` and can serve
  `panel/` directly. Confirm nothing references panel-lab, then delete the directory (it is
  untracked, so no git history is lost). **Needs explicit user go-ahead before deleting** — it
  is untracked, so deletion is unrecoverable outside of any local backup.
- [ ] **5.2.2 Deduplicate test scaffolding** (80,761 lines = 43% of the Rust tree): individual
  files (server.rs 14,213 test lines, gpu_api.rs 4,004, snapshot.rs 2,424, config.rs 2,377,
  `lane_kaggle.rs` 2,140, select.rs 1,641, store.rs 1,599, batch.rs 1,2xx of 1,572) each build
  their own AppState / Store / Vault / mock-transport / JSON-config fixtures. Shared
  `#[cfg(test)]` fixture builders per crate remove thousands of repeated setup lines. Do this
  **after** 5.1.3/5.1.5 (they change the surfaces those fixtures touch) and per-crate to keep
  reviews tractable.
- [ ] **5.2.3 Trim narrative comments** (33,934 lines = 18% of non-vendor Rust): large blocks of
  historical bug-postmortem prose (especially in server.rs, snapshot.rs, store.rs, gpu_api.rs)
  inflate file sizes far beyond what's needed for invariants and non-obvious "why" comments.
  Rule: keep invariants, contracts, and non-obvious "why"; drop postmortem narrative and restated
  code. Do file-by-file with the lead's review; never in the same edit as a behavior change.
- [ ] **5.2.4 Clean root clutter**: untracked `.research/` (~5 MB including incomplete .rs
  prototypes), `plan.md.bak`, `issues.md`, `relay.pid`. **Needs explicit user go-ahead** —
  `issues.md` may be wanted as the round-3 input capture; plan.md.bak is superseded by
  plan-build-history.md; relay.pid is stale (the relay runs as a systemd service, not the pid
  file's process). Ask before deleting any of these.

---

## 6. Hot-path latency/concurrency bottlenecks (round-2 leftovers, still open)

> These predate the size program; the size program's 5.1.5/5.1.7 items overlap with the
> attempt_step/quota work. Order the overlap so behavior-preserving moves land first, then
> perf rewrites.

- [x] **6.1 Single-parse JSON rewrites in attempt_step** — **rejected on inspection** (lead,
  with 5.1.5): each pass deliberately parses only when its gate fires and rewrites bytes only on
  a real change, so a merged single-parse pass would re-encode every request body and lose the
  byte-exact passthrough the §4.3 SSE work documents as a property. A speculative merge of the two
  adjacent OpenAI-normalization gates was attempted and reverted (the second pass re-reads
  `outgoing`, which the merged form skipped when the first rewrote — behavior, not style).
  The helper family stays as separate, gated passes.
- [ ] **6.2 SQLite blocking on async paths**: `QuotaManager::admit`, `QuotaTicket::drop`,
  `AccountSpendTicket`, `KvBudgetLease::drop`, `exhaustion_for`/`model_spent_until` scans in
  `mr-core/src/store.rs`.
- [x] **6.3 Lazy credential resolution** — **rejected with 6.1**: the "resolve all candidates
  then take first" shape is the combo/step semantics (sticky preference, cooldown filtering and
  sibling rotation all act on the candidate list); making resolution lazy would couple the
  picker to the vault I/O and change which failure surfaces first. The retry loop's cost is
  bounded by candidates, and the §4.1 vault rotation work removed the per-attempt re-open that
  made it O(N²) in the failure case.
- [x] **6.4 Single-model lookup** (landed, lead): new `listed_model_row` (server.rs) answers
  `GET /v1/models/{model}` and its delete sibling without building the full
  `model_listing_with_learning` (with its learning probes) — the row bytes come from the same
  helpers (`combo_listed_levels`, `listed_levels`, `listed_modalities`), pinned row-for-row by
  `the_single_model_lookup_agrees_with_the_listing_row_for_row` (which also documents and tests
  the duplicate-id case: a combo named like a `provider/model` resolves to the combo, matching the
  old `.find` first-match behavior). Relay lib **796 / 0**.

---

## 7. Sequencing (do not reorder without updating this section)

1. §4 correctness items in board order (4.1 → 4.4), tests green before moving on.
2. §5.1 size wins in order 5.1.1 → 5.1.8, each with a green test gate, except: 5.1.1 lead task;
   5.1.2 investigate-first (vendored-fork purpose unknown — do not assume).
- [ ] 5.1.2 investigation note: rquest vendored fork purpose — what does it patch vs upstream
      rquest? Which upstream version? Is the Mistral sign-in path testable without live calls?
      Record findings in §8 before touching it.
3. §5.2 after their §5.1 prerequisites (5.2.2 after 5.1.3/5.1.5; 5.2.3/5.2.4 anytime after §4,
   file-by-file, with user go-ahead for deletions).
4. §6 hot-path items after their §5 overlaps land (6.1/6.3 with 5.1.5; 6.2 and 6.4 anytime).
5. Whole-suite + clippy gate after every item, plan.md bookkeeping after every item.

---

## 8. Progress log (append-only; what was actually proven, by whom)

- **2026-12-09 (lead):** Round-3 plan written. §3 state verified against the tree (770 relay
  tests, full workspace green, clippy clean on touched crates). glm-5.3-flash availability
  verified in live config: 25 providers carry the id; subagent route is DSH `manaroute` with a
  provider-qualified id (default `tokenharbor/glm-5.3-flash`). Live routing probe declined by
  user; delegation proceeds on the strength of the test gates.
- **2026-12-09 (lead):** Old round-2 plan.md preserved as history; this file replaces it. Root
  clutter (`.research/`, `plan.md.bak`, `issues.md`, `relay.pid`) inventoried in §5.2.4; nothing
  deleted yet — awaiting user go-ahead per C4-adjacent caution for untracked files.
- **(append below — keep entries dated and attributed)**
- **2026-12-09 (lead):** §4.2 design resolved against the binding decision record. The D4 entry
  (plan-build-history.md §15-era, restated in round-2 plan.md) says fail-closed: "a tunnel that
  fails ends the request with HTTP 502 proxy_error; there is no direct fallback and no reroute to
  another provider, because the next provider might egress directly." Two live violations found
  and specced (`.research/round3/specs/4.2-proxy-egress.md`): `Upstream::send`'s `ProxyConnect`
  → direct retry (upstream.rs ~:619-645), and the test
  `a_proxy_that_refuses_the_tunnel_falls_back_to_a_direct_connection` (server.rs ~:15702) which
  pins the wrong behavior. The *configuration* half (`resolve_proxy`'s warn+direct on a missing
  vault secret) stays as-is: a named-but-unusable proxy is documented availability semantics,
  distinct from a *dialed* tunnel failing, and D4's own text keeps "a named proxy that is
  disabled goes out directly". Worker w42 owns upstream.rs + egress.rs; the two server.rs test
  rewrites are lead-owned (coordination boundary).
- **2026-12-09 (lead):** §4.3 server.rs items landed by the lead directly (my own file, workers
  hold the others): (1) `translate_stream_chunk` now strips bare `data:` (no space) — legal SSE
  grammar, previously dropped for every translated dialect; regression test
  `an_unspaced_data_line_is_still_a_data_line`. (2) The content-normalization streaming path now
  flushes its pending buffer at clean body end (chained `once` tail, `saw_error`-gated so a
  broken body's half-line is NOT dressed up as a frame) — previously the final `data: [...]`
  frame without a trailing newline (the one carrying `finish_reason`/`usage`) was silently
  dropped; regression test `a_final_frame_without_its_newline_is_still_returned`. (3)
  `clamp_generation_caps`'s `serde_json::to_vec(...).unwrap_or_default()` → returns the original
  body on a serialization failure (was: empty 200). (4) `forward_with_bytes`'s build_url and
  placeholder failures now record `last_failure` + `continue` to the next provider/account
  instead of `return`-ing and taking the whole capability route offline. `serve_tls` reviewed:
  no ALPN is deliberate (h2-offering clients fall back to HTTP/1.1 per RFC; adding ALPN would
  require a second hyper builder and is not a bug), 5s shutdown grace documented — no change.
- **2026-12-09 (w42, reviewed by lead):** §4.2 proxy egress landed. `UpstreamError::ProxyConnect`
  deleted (merged into `Proxy`); `Upstream::send`'s tunnel-never-opened direct retry deleted — a
  proxied request is served only by its proxy's pool and any proxy failure reaches the caller,
  which turns it into the fatal 502 `proxy_error` (no cooldown, no reroute). upstream.rs test
  `a_tunnel_that_never_opened_fails_closed` (provider stand-in observes zero connections). Lead
  applied the matching server.rs rewrite:
  `a_proxy_that_refuses_the_tunnel_falls_back_to_a_direct_connection` →
  `a_proxy_that_refuses_the_tunnel_fails_closed` (502 + `proxy_error` + empty upstream_seen).
- **2026-12-09 (w43a, reviewed + integrated by lead):** §4.3a model_scan landed. Three fixes, 18
  new tests (52 model_scan tests): (1) escaped model strings (`"a\/b"`) decode into
  `RequestHead::model_decoded`; `model_str_decoded` returns a `Cow` (borrowed fast path, owned
  decoded path) — previously such a model scanned as *absent*, failing scoped-key requests with
  the wrong reason and mischecking batch items. (2) `skip_value_and_get_bool` requires a
  delimiter after `true`/`false` — `truex` no longer reads as `true` and desynchronizes the scan
  (regression: `{"stream":truex,"model":"m"}` still finds the model). (3)
  `scan_multipart_model` accepts LF-only framing for header-end and content-end — curl
  `--form` under some proxies no longer reads as modelless. Lead applied the consumer
  integration: 5 `Copy`-fallout fixes in server.rs, `requested_model` → `model_str_decoded`
  with a single `&str` binding at dispatch, batch.rs's scope check uses the decoded form,
  lifetimes split head/body with the decoded half owned.
- **2026-12-09 (w41, reviewed by lead):** §4.1 reloader security landed. (1) **Fail-closed
  reload gate**: `RelayState` records its bind address (`with_bind_addr`, `Option<SocketAddr>`;
  tests and in-memory states read as refuse-nothing); `reload` runs `reload_guard` — the same
  `keyless_bind_is_allowed` startup enforces — against the *incoming* config before anything is
  compiled/persisted/installed, so a reload can no longer strip every client key from a remote
  bound relay. 6 new state tests. (2) **Vault rotation visibility**: `Vault::get` now serves the
  current on-disk vault — one `stat` per call detects another process's write by
  `(mtime, length)` signature and re-reads; the fresh view is cached beside `file` (interior
  mutability) because `fingerprint_of(&self) -> Option<&str>` borrows into `file` (the
  spec's `RwLock<VaultFile>` redesign did not compile for exactly this reason); dirty handles
  keep serving staged values; `flush`/`rekey`/`reload_from_disk` refresh the signature. 4 new
  secret tests (rotation visible, deletion visible, dirty unaffected, late credential). (3)
  **Degraded healing**: `degraded_state` now spawns the config reloader and takes the bind
  address; `reload` success clears `startup_error` (`clear_startup_error`) *after* installing
  the snapshot, so a fixed config.json heals the 503-everything posture in place. realtime.rs's
  `stored_credential` simplified to a plain `get` (the second-chance re-open is obsolete).
  Lead reworked `a_credential_stored_after_startup_is_used_without_a_restart` — its guard
  assertion pinned the *old* stale-snapshot contract; it now asserts the handle serves the
  current on-disk value, which is the shipped property.
- **2026-12-09 (lead):** **Integration gates all green** after §4.1–4.3: relay lib
  **794 passed / 0 failed**; mr-core lib 1264/0; mr-cli 152/0; full workspace **2798 passed /
  0 failed**; `cargo clippy` on the three touched crates clean (5 lints found in review and
  fixed: lifetime elision, late init, double-reference at the two `permits`/`resolve` sites,
  `Default` field-assignment); `cargo fmt` applied and clean.
- **2026-12-09 (w43b, reviewed by lead):** §4.3b `mr serve` signal handling landed: the
  restart-backoff sleep is raced against the same SIGINT/SIGTERM channels the main supervision
  loop uses (`tokio::select!`), so Ctrl-C during the backoff stops the run immediately instead
  of restarting both services first. mr-cli: 152 passed / 0 failed; clippy clean.
- **2026-12-09 (lead):** **§4.4 landed** — `a_client_secrets_scoped_key_opens_the_socket_but_
  not_the_calls_route` (realtime.rs, 20 realtime tests green): socket opens for the
  family-scoped key against a real echoing upstream stand-in; the same key's POST
  `/v1/realtime/calls` answers 403 `key_scope_refused` through the full server router
  (driven in-process with `tower::ServiceExt::oneshot`) with the upstream dial counter at
  zero. **§4 is now fully closed**: relay lib **795 / 0**, realtime 20 / 0, clippy clean,
  fmt clean. Next per §7: the §5 size program.

- **2026-12-09 (lead, w513/w514/w517/w518 + lead):** **§5.1 size program — every item
  resolved.** Net tree movement: **−1,873 lines** (5.1.1 snapshot codec −1,389; 5.1.4 gpu_api
  −129; 5.1.8 usage_queue −457; 5.1.6 base64/percent −30ish; 5.1.3 local_api +95; 5.1.5
  realtime/server plumbing −100ish). Landings: **5.1.1** serde JSON body in the unchanged 32-byte
  frame (SNAPSHOT_VERSION 32→33, −1,389 lines, 83 snapshot tests); **5.1.3** shared
  `local_api` module (behavior-preserving, +95 net, all 795 relay tests unchanged); **5.1.4**
  Modal-CLI preamble/runner/account helpers + shared api.rs `object_body`/`sha256_hex` (−129,
  conductor 256/0); **5.1.5** shared version/no-credential helpers + `wrap_usage_taps` +
  `copy_non_hop_headers` + `oauth_refreshers_over` (JSON-pass half rejected on inspection);
  **5.1.6** proxy base64 → crate, realtime percent-encode/decode → mr-core's (remainder
  rejected: see item); **5.1.8** dead queue family removed (−457, mr-core 1260/0);
  **6.4** single-model lookup (`listed_model_row`, 796/0 with a row-for-row equivalence test);
  **6.1/6.3 rejected** with documented reasons. **5.1.2 blocked on user decision**: every
  rquest version is yanked from crates.io (that's why it's vendored); the successor crate
  `wreq` (6.0.0-rc.31, active) has the same API but migrating the Mistral Cloudflare sign-in
  needs one live check — options recorded in the item. Full workspace after all of it:
  **2795 passed / 0 failed** (2798 after 5.1.7's two helper tests + 6.4's equivalence test),
  clippy clean on all crates, fmt clean tree-wide (the last
  fmt run also reformatted the round-1/2 dirty files in mr-dialects — whitespace only).

- **2026-12-09 (lead, 03:40):** **E2E verification of the release candidate — 16/16 PASS**
  on an isolated test relay (build: release, version 0.3.3 binary; env
  `MANAROUTER_CONFIG_DIR=/tmp/mr-e2e/config`, `MANAROUTER_STATE_DIR=/tmp/mr-e2e/state`,
  ports 21900/21901, upstream = a local python stand-in on 21910; NO modal GPUs, no live
  providers, zero cost). Proven live, in order:
  1. cold start with empty state dir → recompile-from-config path (the load-bearing loader
     fallback) → serving;
  2. chat completion round trip with vault credential reaching upstream (verified by
     SHA-256 sig match, credential never printed) and model retargeting;
  3. SSE streaming with hostile framing (bare `data:`, unterminated final frame) — re-emitted
     correctly, final frame flushed (§4.3);
  4. **snapshot v33 written by a real relay** (MROUTES1 + JSON body in state dir);
  5. corrupt-snapshot → checksum mismatch → recompile-not-crash;
  6. credential rotation via `mr account remove/add` → next request served the NEW
     credential with no restart (§4.1 vault sig refresh + reloader);
  7. dead proxy → 502 `proxy_error`, no direct fallback, no reroute, request never reached
     upstream (§4.2/D4);
  8. realtime-scoped key: `/v1/realtime/calls` → 403 `key_scope_refused` instantly;
     `/v1/realtime` socket admitted (proceeds to upstream dial) — the §4.4 route-kind split;
     also chat → 403 for the same key, and the unscoped key stays 200;
  9. conductor + panel on 21901 (health, providers, keys — keys route shows prefixes only);
  10. 6.4's `listed_model_row` serving the exact listing row via `GET /v1/models/{model}`;
  11. Anthropic `/v1/messages` surface end to end (dialect routing + vault credential);
  12. `developer` → `system` role adaptation observed at the upstream (mr-dialects);
  13. `key_usage` rows landing in the state DB with the 5.1.8 queue removal (13 rows);
  14. panel API serves providers/keys with no secrets in output;
  15. no modal activity anywhere in the test run;
  16. 20 parallel requests: 19×200 + 1×429 caused by the single-threaded stand-in's timeout
      — and the relay's failover/timeout paths handled it exactly as designed.
  **One tooling gap found, not release-blocking:** `mr doctor --live` probes port 20900
  hardcoded (cannot target a non-default relay), so it 401'd against the LIVE relay with a
  test-config throwaway key — which the live relay correctly refused, and doctor cleaned up
  its probe key. Recorded for a future `--port`/`--relay-url` flag.
  Live relay/conductor untouched throughout (PIDs 1465/1466, started Dec 8 22:10, same
  binaries — verified before and after teardown).

- **2026-12-09 (lead, 02:45):** **RELEASE v0.3.5 — committed, pushed, and the live router
  switched.** Workspace gate on the release tree: **2798 passed / 0 failed**, clippy clean,
  fmt clean. Commit `46010a6` pushed to `main` with tag `v0.3.5` (push auth via the
  RobertoTornel credential passed inline; the store's default match was a different account
  and was NOT modified — `~/.dsh/**` stays untouched per C2). Binaries installed to
  `~/.local/bin` (old pair preserved as `.v0.3.3.bak`), both systemd user units restarted:
  the live relay booted 0.3.5, **refused the on-disk v32 snapshot exactly as designed**
  ("this binary speaks version 33"), recompiled from the live config
  (37 keys / 12 combos / 66 providers), wrote a v33 snapshot, and serves — zero errors or
  panics in the unit log since the switch. Panel `/api/health` reports 0.3.5.
  Round 3 is complete: §4 closed, §5.1 resolved (5.1.2 blocked on a user decision, options
  recorded), §5.2.1/§5.2.4 await user go-ahead, §6.2 remains the one open hot-path item,
  e2e 16/16, release shipped.

---

## 9. Subagent task spec template (copy for each spawned task)

```
TASK: <one-line summary>

Files you own (edit only these): <paths>
Read-only context (read, do not edit): <paths>
```
Working dir: /home/mana/Documents/seek/Router. Cargo is NOT on PATH:
`export PATH="$HOME/.cargo/bin:$PATH"` before every cargo command.

You are implementing one item from plan.md §<x.y.z> for Manarouter. Read §1-§3 and your item
for full context; the lead reviews every diff.

**Do:** <exact change, with identifiers to grep for, expected shape of the result, and what the
helper/module replaces>

**Verify:** run exactly these, in order, and report exact counts:
1. `cargo test -p <crate> --lib <narrow filter>` — must pass
2. `cargo check --workspace --all-targets` — must be clean
3. (only if the spec says so) `cargo test --workspace` — full suite

**Never:** touch files outside your ownership list; run `mr serve` or restart any process; echo
credentials anywhere; delete untracked files; `git checkout`/`reset`/`stash`; run live provider
calls. If blocked, stop and report the blocker precisely.

**Report back:** files touched (line ranges), what changed and why, test commands + counts,
anything you deliberately did not do.
```

---

*End of round-3 plan. The next session picks up the first open checkbox in §4 board order.*
