# Suggested fixes from the codebase audit

These findings came out of a full audit of the first-party code (see the companion fixes PR). None of them was changed, because each one needs a design decision, changes the public surface, or reaches beyond a local edit. Each entry names where the code is, what goes wrong, and a suggested direction. Line numbers are approximate and refer to `main` at the time of the audit.

Severity: **high**, **medium**, **low**.

## Security and secrets

| Sev | Where | Finding | Suggested fix |
| --- | --- | --- | --- |
| medium | `crates/mr-cli/src/raw.rs` `resolve_url` with `build_headers` | `mr raw send` uses an absolute URL in the path verbatim but still attaches the provider's stored credential, so the credential can be sent to any host. The module doc says "same host"; the `resolve_url` doc describes a control plane on another host. | Refuse absolute URLs whose host differs from the provider base URL, or require an explicit `--allow-host` naming a different host. |
| medium | `crates/mr-cli/src/account.rs:125-133, 240` | `mr account add --secret VALUE` (alias `--key`) accepts the credential on argv, against the rule in AGENTS.md that secrets come from stdin. It only warns. | Deprecate, then remove the flag; keep `--secret-stdin`. |
| medium | `installer.sh:75-82` | The checksum comes from the same origin as the archive, so it only detects corruption, not tampering. `MANAROUTER_RELEASE_URL` may also be `http://`. | Sign releases (minisign or cosign) and verify the signature with a pinned key. Add `--proto '=https'` unless an explicit local-mirror flag is set. |
| medium | `deploy/modal-finetune/app.py` | `trust_remote_code=True` runs code from any Hugging Face repo a caller names in `model`, with `HF_TOKEN` in the environment. Modal proxy auth is the only gate. | Default to `False`, with an allow-list of repos that may use remote code. |
| low-medium | `crates/manarouter-relay/src/server.rs` `exhausted_by_body` / `names_a_spent_balance` | Cooldowns are chosen from upstream error text, including 400 bodies. If an upstream echoes the request, a client could write "insufficient credit" into its prompt and park a shared account for up to an hour. | Limit body-based parking to 402/429 responses, or to structured error fields. |
| low | `crates/manarouter-conductor/src/api.rs` `health` | Unauthenticated `/api/health` returns the degraded `config_error` text, which can include file paths. | Return only a boolean or category before sign-in, and the full text after. |
| low | `crates/manarouter-relay/src/server.rs` control endpoints | `control_probe`, `control_activity` and `control_rental_death` trust any loopback peer, so a local reverse proxy (tailscale serve, nginx) in front of the relay exposes them. `control_probe` also extracts its JSON body before the loopback check. | Require a shared local token, or document that the relay must not be fronted by a local proxy. Run the peer check before body extraction. |
| low | `crates/mr-core/src/oauth/flow.rs` `ImpersonatingHttp::send` | It reads the whole reply with `response.text()` before truncating to 1 MiB, so a hostile endpoint can stream an unbounded body. | Stream with a byte cap, as the plain `Http` client does. |
| low | `crates/mr-core/src/secret.rs` | An existing `vault.key` is never checked for permissions looser than 0600. | Warn, or refuse to start, when group or other bits are set. |
| low | `crates/mr-cli/src/key.rs:300-330, 375-400` | `key create --json` and `key rotate --json` without `--print` create or rotate the key but never show the plaintext. The "shown once" message is false, and the key is orphaned or the old one invalidated. | Always include the plaintext in JSON output, or refuse `--json` without `--print`. |
| low | `scripts/post-reboot-check.sh:135` | The test client key is passed in curl's argv. | Pass it with `-H @file` or `--config` from stdin. |
| low | `scripts/check-secrets.sh` | Files containing NUL bytes, including UTF-16 `.env` files, are skipped entirely. | Decode UTF-16 BOM files before scanning. |
| low | `.github/workflows/*.yml` | Third-party actions are pinned by tag, not by commit SHA. | Pin to SHAs (Dependabot can keep them current). |

## Multi-tenant isolation (decide whether it is intended)

| Sev | Where | Finding | Suggested fix |
| --- | --- | --- | --- |
| design | relay `files`, `uploads`, `batch`, `jobs`, `evals`, `vector_stores`, `responses` | Stored objects are global, not scoped to the client key that created them. Any authorized key that knows an id can read or delete another key's data. | If keys can belong to different people, record an owner key id on each object and check it on read and delete. If it is single-operator by design, document that. |
| medium | `crates/manarouter-relay/src/realtime.rs` | `/v1/realtime` does no per-key quota admission or spend accounting, so metered keys are not metered on this route. | Admit through the same quota ticket as HTTP routes, and settle from the usage events in the session. |
| medium | `crates/manarouter-relay/src/server.rs` `with_stream_usage` | A client that sends `stream_options.include_usage: false` gets no upstream usage, so token caps may not bind for that request. Respecting the client is deliberate. | Force `include_usage: true` upstream for metered keys, and strip the trailing usage chunk if the client opted out. |

## Correctness

| Sev | Where | Finding | Suggested fix |
| --- | --- | --- | --- |
| medium | `crates/manarouter-conductor/src/peers_api.rs` failover | A lead that was down while another peer promoted itself never learns of the higher epoch, because `sync_once` returns early for a lead. The cluster can end up with two leads. | Have a lead probe the members periodically and step down when one reports a higher epoch. |
| medium | `crates/manarouter-relay/src/server.rs` `flush_stream_chunk` | An OpenAI-style upstream that ends without `[DONE]` leaves an Anthropic client with no `message_stop`. Only Codex and Google streams get a closing flush. | Run the `openai.rs` DONE handler at end of body for every translated stream. |
| medium | `crates/manarouter-relay/src/server.rs` route `POST /v1/files` | Multipart uploads hit axum's default 2 MiB body limit, so the 32 MiB file cap is unreachable for multipart. | Add `DefaultBodyLimit::max(MAX_FILE_BYTES + overhead)` on that route. |
| medium | `crates/mr-core/src/quota/openrouter.rs:240-251`, `deepseek.rs:189-191` | A depleted credit pool (`total - usage <= 0`) is reported as `UsageQuota::unlimited()` ("no limit"), so it never counts as exhausted. | Report a depleted pool with a known total as exhausted. |
| medium (unverified) | `crates/mr-core/src/quota/kimi.rs:146-150` | `utilization` is read as *remaining*. `claude.rs` reads the same "Claude-shaped" field as *used*. If Kimi sends used, the 5h and 7d windows are inverted. | Check against a live capture and add a fixture test. |
| medium | `crates/manarouter-conductor/src/state.rs` `tx_put` | If `flush()` fails after `put`, the change is not recorded in the transaction, so `tx_rollback` won't undo it. | Record the change before flushing, or roll back the `put` when the flush fails. |
| medium | `deploy/modal-vllm-qwen38/app.py` `run_job` | On timeout only the `bash -lc` child is killed, so grandchildren can keep the GPU busy. | Start the child in a new session (`start_new_session=True`) and kill the process group. |
| medium | `installer.sh:116` vs `:163-195` | The tailnet bind edit honors `MANAROUTER_CONFIG_DIR`, but the systemd units hardcode `$HOME/.config/manarouter`, so the services may never read the edited file. | Put the same config dir into the units (`Environment=MANAROUTER_CONFIG_DIR=...`). |
| medium | `panel/view-providers.js:1408, 2095` (inline account PUTs) | Inline edits PUT `{...account, [key]: value}` from the render-time snapshot. The digest refresh is deferred while a drawer is open, so a change made in another tab is reverted. | Re-read the account before the PUT, or add a PATCH endpoint for single fields. |
| low | `panel/view-settings.js:662-728` | The raw-config textarea loads once, and Save overwrites the whole file, reverting structured-form saves made since load. | Refresh the textarea after other saves, or send the config digest and reject stale saves. |
| low | `panel/view-proxies.js:87-89` | `renderValidation(status)` writes into a node that `renderProxies` replaces right away, so validation results after a save are never visible. | Render validation into the element that the re-render creates. |
| low | `crates/mr-core/src/model.rs` `Provider::validate` | Duplicate account ids in one provider are not rejected; they collide in health state and vault ids. | Add an advisory warning first, then make it an error. |
| low | `crates/manarouter-relay/src/select.rs:1162-1179` `cooldown_until` | When a short stated wait (10 s or less) repeats, the 2 s unstated-429 clamp applies, so the park is shorter than the provider's stated wait. | Use `max(stated, grown)`. |
| low | `crates/manarouter-relay/src/usage_tap.rs` | Cost is rounded to whole cents, so requests under half a cent are recorded as 0 and `cost_cents` windows undercount. | Store cost in a finer unit, such as micro-dollars. |
| low | `crates/manarouter-relay/src/server.rs` `translate_stream_chunk` | It translates each `data:` line on its own, so a multi-line `data:` event is split into broken payloads. | Reuse `mr_dialects::sse` event assembly. |
| low | `crates/mr-dialects/src/openai.rs` stream usage | With `include_usage`, usage arrives after `finish_reason`, so Anthropic clients see `output_tokens: 0`. | Defer `message_delta` until the usage chunk or `[DONE]`. |
| low | `crates/mr-dialects/src/google.rs` `image_part` | A plain http(s) image URL is sent as `fileData.fileUri`, which Gemini rejects for arbitrary URLs. | Fetch the image and inline it (with a size cap), or reject the request with a clear error. |
| low | `crates/mr-dialects/src/freebuff.rs` `envelope` | The CLI prompt is prepended to the first system message wherever it sits; if that is not `messages[0]`, the marker gate fails. | Insert a dedicated first system message. |
| low | `crates/manarouter-relay/src/model_scan.rs:~160` | The comment says duplicate `model` keys resolve first-wins; `serde_json::Value` resolves last-wins, and escaped keys are not recognized. | Fix the comment, or reject bodies with duplicate `model` keys. |
| low | `crates/mr-core/src/quota/github.rs:343-361` | When `total` is known but `used` and `remaining` are absent, `percent_remaining` is computed and ignored, so the bucket shows 100% remaining. | Derive `used` from `percent_remaining`. |
| low | `crates/mr-core/src/quota/freecode.rs:254` | A 1-day window (`86400` s) is classified as `Weekly1w` and labeled "1w". | Add, or map to, a daily window kind. |
| low | `crates/mr-core/src/quota/qwen.rs:251` | Percentages are clamped to `0..=1`; a 0-100 value would read as fully used. | Treat values above 1 as percentages. |
| low | `crates/mr-core/src/quota/registry.rs` | `Kimi` is not registered, so coding-plan accounts fall through to the probe walk. | Register it once the catalog has a coding-plan entry. |
| low | `crates/mr-core/src/config.rs` validation | A relay/control listener collision is caught only on an exact host match; `0.0.0.0:p` vs `127.0.0.1:p` is missed. | Treat wildcard hosts as overlapping every host. |
| low | `crates/mr-core/src/config.rs` `Config::save` | No cross-process lock, so concurrent writers (conductor and CLI) are last-writer-wins. | Take an advisory lock around read-modify-write. |
| low | `crates/manarouter-conductor/src/colab_api.rs:~2835` | `&id[..8.min(id.len())]` slices by bytes and panics on non-ASCII ids. | Use `id.chars().take(8)`. |
| low | `crates/manarouter-conductor/src/api.rs` `change_password` | It holds `mutation_lock` while verifying, plus a 200 ms sleep on failure, which stalls other edits. | Verify before taking the lock. |
| low | `crates/manarouter-conductor/src/gpu_api.rs` `run_modal_cli`, Kaggle `delete` | Child processes have no timeout, so a hung CLI pins a blocking-pool thread. | Wrap them in `tokio::time::timeout` and kill on expiry. |
| low | `crates/manarouter-conductor/src/lane_kaggle.rs` | An expired Kaggle serve run does not call `cancel_notebook_session`; it relies on Kaggle's session timeout. | Cancel the session on expiry. |
| low | `crates/manarouter-conductor/src/serve.rs` `serve_tls`, relay `serve_tls` / `read_body` | No header-read or idle timeout on the TLS listeners and no per-chunk body timeout, so slow-drip clients can hold tasks. | Set `header_read_timeout` and wrap body reads in a timeout. |
| low | `crates/mr-cli/src/doctor_live.rs:253` | The SIGINT handler is installed after the probe key is saved, so Ctrl-C during creation leaves an enabled key behind. | Install the handler before creating the key. |
| low | `crates/manarouter-relay/src/jobs.rs` `onstart_script` | `command` is joined with spaces without quoting, so arguments with spaces break. | Shell-quote each argument. |
| low | `crates/manarouter-relay/src/modal_wake.rs` | `modal-deploy.last.log` is opened in append mode and never truncated. | Truncate on each deploy, or rotate. |
| low | `crates/manarouter-relay/src/evals.rs` | An eval run has no cap on item count, and items run one model call at a time. | Cap the item count, or bound concurrency and time. |
| low | `crates/mr-core/src/lane/serve_kernel.py` idle watchdog | If `/metrics` is unreadable, the watchdog never shuts the session down, though its log says it falls back to the wall clock. | Fall back to the wall clock as logged, or fix the message. |
| low | `crates/mr-core/src/oauth/mistral_oidc.rs` | `token_set_from_response` can store `Some("")` as the refresh token. | Store `None` for an empty refresh token. |
| low | `deploy/modal-vllm-qwen38/bench.py` `start_engine` | It uses `--max-num-seqs 6` while the deployed `app.py` uses 32, so the benchmark does not measure the deployed config. | Share the value with `app.py`. |
| nit | `crates/mr-core/src/gpu/catalog.rs:1061, 1126` | The doc says `auto` falls back to 2 bytes; `sizing.rs` correctly refuses an unresolvable `auto`. | Update the doc. |
