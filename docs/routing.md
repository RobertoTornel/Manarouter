# Routing manual

## Part II — choose a route, then add lightness

> **Simplify, then add lightness.**

The conductor compiles provider, model, account, combo, and policy configuration into a routing snapshot. The relay reads that snapshot; it does not invent providers or query them to resolve names. A request pins one snapshot generation for its full route, including any modality fallback. A valid configuration rewrite is adopted by the relay's two-second reloader. See [snapshot resolution](../crates/mr-core/src/snapshot.rs) and [relay dispatch](../crates/manarouter-relay/src/server.rs#L2820).

## Request selection

1. The relay authenticates the client key, reads the bounded body, scans JSON or multipart data for `model`, and admits the key against its configured request/token limits.
2. It resolves either a direct `provider/model` name or a combo name. A requested reasoning suffix is used when supported; when the model offers reasoning levels but not the requested one, the model's highest supported level is substituted.
3. Before dialing, it checks that the provider step declares the request's route capability and that a selected account allows the model, has a usable credential, is not cooling down, and has remaining reported spend where a quota pool applies.
4. It attempts accounts and, for combos, steps in the configured strategy order. Each attempt translates to that provider's dialect and sends through the effective egress choice.

The per-request resolution, scope, capability, and admission checks are in [`dispatch_routed`](../crates/manarouter-relay/src/server.rs#L2980). Account eligibility and candidate ordering are in [`select.rs`](../crates/manarouter-relay/src/select.rs#L418).

## Combo order and account choice

The supported strategies are `priority`, `round-robin`, and `reset-aware-priority` (see [`ComboStrategy`](../crates/mr-core/src/dialect.rs#L1041)). Priority retains the operator's order among usable steps and moves unavailable steps behind them. Round robin rotates the usable steps from a per-combo counter, then leaves unavailable steps for last-resort attempts. Reset-aware priority puts usable steps first and sorts unavailable steps by their earliest known reset; unknown reset times sort last. A step is considered available only if it has an eligible account, including the declared-spend ledger check used by actual attempts.

For each step, a request can select accounts explicitly or leave the step unscoped to use all eligible accounts. Account choice filters unsupported models, credentials, cooldowns, and spend limits; it prefers least-busy accounts under concurrent load. Round-robin account ordering is available, and free accounts can be preferred when configured. The relay does not widen an explicit selection that names no usable accounts. See [step ordering](../crates/manarouter-relay/src/select.rs#L558), [account candidates](../crates/manarouter-relay/src/select.rs#L662), and [account picking](../crates/manarouter-relay/src/select.rs#L837).

Send a stable `X-Manarouter-Session` header for each conversation to give its account preference a separate history. The relay also recognizes `session-id` and `x-session-id`. A new conversation uses the provider's configured account order. Later requests prefer that conversation's last successful account for the provider and model while it remains eligible. If a sibling succeeds after failover, the conversation prefers that sibling on its next turn. Preferences are local to the authenticated client key and relay process and expire after 30 minutes without a successful request.

## Failure, retry, and quota behavior

An unavailable or failed combo step can yield to later steps. The relay tracks failures in process-local cooldown state at account, account/model, or provider/model scope. It parses provider reset information and `Retry-After` where available. A transient 429 is held until its stated holdoff clears (or the operator's `max_total_hold_ms` ceiling is reached) and then retried so the response is served rather than surfaced as an error; sibling accounts and later steps remain available. A throttled account is not hidden by a sibling's spent-plan refusal. When the response says the account's plan/quota is spent until a stated reset, the relay treats it as exhausted quota and advances rather than sleeping and asking the same account again. An unstated throttle receives a short park and is re-probed on a growing backoff within the hold ceiling. Limits and arithmetic are in [`RateLimitRetryConfig`](../crates/mr-core/src/config.rs#L58) and [`cooldown_until`](../crates/manarouter-relay/src/select.rs#L1121); retry and failover control is in [server dispatch](../crates/manarouter-relay/src/server.rs#L3220).

When every step has been skipped, the relay considers a last-resort attempt on the route with the nearest cooldown expiry. The five-minute cutoff uses that route’s own accounts and model, so a short throttle on an unrelated provider cannot trigger a retry of an account parked for exhausted credits.

If the selected accounts on every step exclude the model through their configured plans or access rules, the relay returns HTTP 403 `model_not_allowed`. Cooldown counts and retry delays in relay-generated routing errors apply to the requested steps.

Some limits are different ledgers and should not be conflated:

- Provider-declared spend or reset data affects whether an account may be selected for a route.
- A configured client-key cap is admitted before upstream work and settled from observed usage; rerouting remains one admitted request.
- GPU lane KV-token admission bounds concurrent tokens on a local rented endpoint. Batch items reserve and release against this lane independently.
- Batch `max_cost_usd` is a floor when some endpoints have no price-per-second data, can overshoot for an already-running item, and halts new dispatches after settled cost reaches the cap.

These are enforced in [`quota.rs`](../crates/manarouter-relay/src/quota.rs), [`kv_budget.rs`](../crates/manarouter-relay/src/kv_budget.rs), and [`batch.rs`](../crates/manarouter-relay/src/batch.rs#L1).

## Hedged combos

When a combo enables a hedge, the relay dispatches its participants concurrently, subject to the configured width/request cap and hedge window. The window is an eligibility gate, not a hard request timeout. The highest-priority participant that produced a usable reply inside the window wins; a lower-priority reply cannot win while a higher-priority participant remains unresolved. At the deadline the relay resolves using the already-arrived replies or continues waiting for outcomes according to the policy. See [`hedge_decide`](../crates/manarouter-relay/src/select.rs#L1055) and the [hedge runner](../crates/manarouter-relay/src/server.rs#L3900).

Hedge participants can also fail after response headers commit but while the body streams. Depending on `midstream_policy`, the relay can terminate or announce a restart boundary and continue from another passed participant. It never splices after a tool-call delta has been sent. Winner fail modes that require a rerun are bounded by their `max_rounds`; stable fallback uses one round. See [winner recovery](../crates/manarouter-relay/src/recovery.rs#L1) and the [hedge policy types](../crates/mr-core/src/dialect.rs#L1144).

## What `proofs/Routing.lean` establishes

[`Routing.lean`](../proofs/Routing.lean) models pure list and hedge decisions. It proves that stable partitioning preserves route membership and order; round-robin rotation and reset-aware sorting preserve the route set; equal-reset entries preserve operator order; cached pool quota verdicts equal direct verdicts; and the hedge scan is equivalent to its reference decision procedure, including a reply exactly at the deadline. The proof takes availability, reset timestamps, and hedge outcomes as inputs. It does **not** prove Rust networking, provider quota interpretation, mutable cooldown state, body streaming, account credentials, or the whole relay implementation. Check the Lean file with `lean -DwarningAsError=true proofs/Routing.lean` when doing proof verification; this manual does not claim that command was run.
