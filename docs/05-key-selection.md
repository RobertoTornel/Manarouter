# Key selection

A provider with several accounts is a pool, and choosing from it is the only piece of live scheduling
that happens per request. Everything else about a request was decided before it arrived. The strategy
is published in the compiled snapshot as a `KeyStrategy` on the `ProviderPlan`, and the account order
it reads is the order the compiler already resolved.

> **Status.** The strategy vocabulary, the `AccountPlan` fields, the `AccountState` set and the
> `ProviderHealth` rollup are implemented in `mr-core` and tested. All four `KeyStrategy` values are
> also executed by the relay (`manarouter-relay/src/select.rs`, a pure decision module called from
> its HTTP layer); the account selection described below is live behaviour. What is not yet wired is
> account *health as persisted state*: the relay's live view is in memory and nothing writes the
> `account_health` table.

---

## 1. What the relay has to work with

The snapshot's `ProviderPlan` carries `key_strategy`, the `cooldown_scope` that decides how far a
refusal spreads (§6), and an `accounts: Vec<AccountPlan>` that is already ordered by ascending
`priority`, with ties keeping authored order. Each plan has `id`,
`priority`, `weight`, `max_concurrent`, `models_allow`, `models_deny`, and credential *references* —
never a value.

Two facts about that list matter for everything below:

- **The relay must not re-sort it.** The comment on the field is explicit: the authored array order is
  the tie-break the operator sees in the panel. A relay that sorts by `(priority, id)` would break the
  determinism the operator configured.
- **Disabled accounts are already gone.** The compiler drops `enabled = false` accounts, so the relay
  never evaluates that flag. This is why `AccountState::Disabled` in a live table can only come from a
  change made after the snapshot was compiled — and why that change triggers a recompile instead.

A combo step may also narrow the pool before any strategy runs: `StepPlan::accounts` is `None` for
"every account of this provider" and `Some(list)` for the accounts the operator selected by id or by
tag. The filter is applied to the candidate list first, so everything below — the strategy, the
cooldown checks, the failover — operates on the smaller set, and a healthy account the step excluded
is never used to rescue it. That is a separate concern from the strategy and is documented in
[accounts, tags and egress](32-accounts-tags-and-egress.md) §1.

### The declared balance, and the one route ranked by it

`AccountPlan` also carries `credit_cents`, compiled from an account's optional `credit_usd`. It is the
one figure in account selection that is not a limit the provider reported but a balance the operator
declared: useful for a provider whose balance the router cannot read (an OpenAI key has no allowance
endpoint), and the only way to make a fine-tuning job predictable before it is sent.

It matters on exactly one route. `POST /v1/fine_tuning/jobs` spends money before any work exists, and
the provider answers with a refusal that cannot be turned into a job, so the relay only starts one on
an account whose known credit is **strictly more than $15.00**, and when several qualify it takes the
largest. "Known" means the declared `credit_usd`, or else a cached USD balance fetched within the last
24 hours; an account with neither is unknown, not zero, and does not qualify. The dollars behind that
comparison are read only from figures that explicitly say `USD` — a percentage window or a bare credit
count is never treated as money. Reading or controlling a job (`GET`, `events`, `checkpoints`,
`pause`, `resume`, `cancel`) ignores the balance entirely: those requests spend nothing and must reach
the account that owns the job.

`credit_usd` is a floor for that one decision, not a spend meter. It is not decremented as requests are
served, and the router still cannot predict an ordinary request's `402`. What it can do is react: if
the chosen account refuses for money — a `402`, or a `400` whose body names credits — the relay cools
that account and tries the next funded sibling before the client sees anything. A job that was already
created cannot move, because the provider owns it; only the creation request can fail over. Declare a
balance with `mr account add … --credit-usd <amount>` or change it with
`mr account set-credit <provider> <account> --usd <amount>`; the panel's account table shows the same
number and clears it back to unknown.

---

## 2. The four strategies

The four strategies are a closed set (`KeyStrategy::ALL`-style exhaustive match), and they share one
property: **every strategy skips unusable accounts.** The difference between them is only which usable
account they pick.

| Strategy | Config spelling | Picks | Costs |
|---|---|---|---|
| `priority` | `priority` (also `first`, `fill-first`) | the first usable account in ascending `priority` | one scan to the first usable entry; keeps prompt caches warm |
| `round-robin` | `round-robin` (also `roundrobin`, `rr`, `rotate`) | the next usable account after the last one chosen | a rotation cursor, which is mutable state |
| `random` | `random` (also `rand`) | a uniformly random usable account | nothing to store; no fairness guarantee |
| `least-used` | `least-used` (also `leastused`) | the usable account with the largest `max_concurrent` | a sort of the eligible set; nothing stored |

`KeyStrategy::parse` normalises case, underscores and spaces to hyphens, and accepts the aliases in
the table. `fill-first` is OmniRoute's spelling for priority, kept so a migrated configuration does
not need editing.

### `priority` — deterministic and sticky

Scan the accounts in compiled order and take the first one that is usable. That is the whole
algorithm.

It is the default (`KeyStrategy::Priority` carries `#[default]`), and it is the right default because
of a property that has nothing to do with fairness: a provider's prompt cache is warm on the account
that served the previous turn. Rotating accounts on every request of a conversation means paying
cold-cache prices on every turn. Priority keeps a conversation on one account until that account
becomes unusable, then moves to the next and stays there.

The cost is that the first account takes all the traffic until it breaks. If it has a rate limit and
you keep several accounts to avoid it, `priority` is the wrong choice — that is what `round-robin` is
for.

### `round-robin` — spread the load

Keep a cursor, take the next usable account after it, advance past the one chosen.

The important subtlety is what the cursor counts. If the cursor advances through the **post-filter**
list — the usable accounts at this moment — then an account that is temporarily rate-limited does not
consume a turn, and when it returns it re-enters at a fair position. If the cursor indexed the
*unfiltered* list and skipped unusable entries while advancing, an account in a long backoff would
consume turns it could not serve and shift the rotation permanently. The intended semantics are the
first: the cursor is over the eligible set for this request.

Because a round-robin cursor is mutable state that must be consistent across workers, it cannot live
in the immutable snapshot (see [routing snapshot](04-routing-snapshot.md) §8). Its exact placement is
a conductor-side decision, and it is the clearest example of the design's central split: the snapshot
publishes the *order* and the *strategy*; the counters live with the state, not the table.

### `random` — for unbalanced shards

Pick uniformly at random from the usable accounts. It stores nothing and needs no coordination between
workers, which makes it the only strategy whose behaviour is identical in one process and in eight.

Use it when the accounts are not interchangeable — several upstream keys behind an unbalanced shard,
or a pool where you cannot know in advance which one is fast. Documented in the enum as "useful when
upstream shards are unbalanced".

The cost is the mirror image of priority: no stickiness, so a conversation can land on a different
account every turn and lose its prompt cache. It also has no fairness guarantee beyond the law of
large numbers — over six requests it can easily pick one account four times.

### `least-used` — cost-aware balancing

Pick the usable account with the fewest requests so far. Ties are broken by compiled order, which
means priority order, which means the tie-break is deterministic rather than incidental.

The doc comment says "best for keeping a pool fresh when requests have wildly different costs". The
underlying metric is a request count, not a token count or a dollar amount — so two accounts can have
equal counts and wildly unequal spend. Treat it as a load spreader, not a budget balancer.

The cost is a per-account counter that must be readable on the request path and written after each
request. Nothing is free about a counter the relay writes: it is shared mutable state with the same
placement question as the round-robin cursor, and it has the same answer.

---

## 3. Worked examples

Take three accounts of one provider, all enabled, in compiled order A, B, C with `priority` 0, 1, 2 —
so the list the relay sees is `[A, B, C]`. All three allow the requested model, so health is the only
filter. Six consecutive requests, no failures:

| Request | `priority` | `round-robin` | `random` (one possible draw) | `least-used` |
|---|---|---|---|---|
| 1 | A | A | C | A |
| 2 | A | B | B | B |
| 3 | A | C | C | C |
| 4 | A | A | A | A |
| 5 | A | B | C | B |
| 6 | A | C | B | C |
| **Totals** | A×6 | A×2 B×2 C×2 | A×1 B×2 C×3 | A×2 B×2 C×2 |

- `priority` is deterministic and sticky: A serves every request until it becomes unusable.
- `round-robin` is a strict cycle; its cursor moves through the eligible set.
- `random` has no guarantee, and this draw is deliberately uneven — three of six to C — because
  unevenness is the honest expectation over a short run. A uniform draw is only fair in aggregate.
- `least-used` produces the same totals as round-robin here and differs in mechanism: it reads the
  counter rather than a cursor, so an unequal starting position stays unequal until the counts level.
  Starting with A at 10 requests and B and C at 0 selects B then C then A, whereas round-robin would
  start wherever its cursor happened to be.

### One account is rate-limited mid-sequence

The interesting case, and the one all four strategies must handle identically: request 3 returns 429
from A, so A becomes `RateLimited` with an `available_after`. Requests 4–6 see `[B, C]`.

| Request | `priority` | `round-robin` | `random` | `least-used` |
|---|---|---|---|---|
| 1 | A | A | C | A |
| 2 | A | B | B | B |
| 3 | **A → 429** | **C** | **C** | **C** |
| 4 | B | B | B | B |
| 5 | B | C | C | C |
| 6 | B | B | B | B |

Four behaviours are worth separating out.

**`priority` moves down and stays down.** From request 4 it selects B and keeps selecting B until B
fails or A's `available_after` passes. A is skipped, not removed: when its cooldown expires it is
eligible again, and because it is first in the compiled order it resumes serving. That is the desired
shape for a sticky strategy — the account that was preferred before the outage is preferred after it.

**`round-robin` advances past the ineligible account without giving it a turn.** The cursor is over
the eligible set, so with A out the cycle over `[B, C]` is B, C, B, C. Had the cursor indexed the
unfiltered list and skipped A while advancing, A's skipped turns would still consume rotation slots
and the pattern would be distorted. When A returns it rejoins the eligible set at the cursor's
position rather than at the front.

**`random` and `least-used` need the same filter as the other two.** A is excluded from the draw, not
merely deprioritised — "pick at random, then fall back if it is unusable" and "pick at random among
usable accounts" are different algorithms, and only the second is correct. The same applies to
`least-used`: the ranking is taken over eligible accounts, or an account that is out for an hour would
keep winning a slot it cannot serve.

**`least-used` is a capacity ranking, not a load measurement.** The relay sorts the eligible
accounts by `max_concurrent` and takes the first, so the strategy reflects the capacity the operator
declared, not the traffic each account has actually seen. It is a load spreader and not a health
signal, and it is why the strategy must never be used as a proxy for "which account is best right
now" — that question belongs to `AccountState`, not to a static number.

The four strategies differ in which usable account they pick. They do not differ in whether an
unusable account can be picked, and there is no strategy — including `random` — for which that is a
probabilistic question.

---

## 4. What "unusable" means

An account is a candidate for selection if and only if it is in `AccountState::Ready`. Every other
state is skipped, by every strategy, without exception.

| `AccountState` | Config spelling | Set when | Clears when |
|---|---|---|---|
| `Ready` | `ready` | usable now | — |
| `Disabled` | `disabled` | the operator set `enabled = false` | the operator re-enables it (and the snapshot is recompiled) |
| `RateLimited` | `rate-limited` | the upstream returned 429 or a quota signal | `available_after` passes |
| `Backoff` | `backoff` | repeated transport or 5xx failures | `available_after` passes |
| `AuthFailed` | `auth-failed` | the token expired and could not be refreshed | credentials are repaired and verified |
| `QuotaExhausted` | `quota-exhausted` | every configured quota window is exhausted | the next window reset |

`AccountState::is_usable()` is a one-line match on `Ready`, and it is the *only* definition of
usable in the codebase. There is no second place where "can I use this account" is computed, which is
what stops the strategies from drifting apart.

Two consequences worth naming:

- **A state is an observation, not a configuration.** `Account::configured_state()` answers a
  different question — what the authored `enabled` flag implies before any traffic is seen — and
  returns `Ready` or `Disabled` only. The live state is a separate lookup.
- **The `Backoff` and `AuthFailed` states are the reason a pool recovers without an operator.** They
  are timers, not latches. A revoked key stays `AuthFailed` until it is repaired, because retrying it
  on every request is how a router turns one bad credential into a rate-limit penalty for the whole
  provider.

---

## 5. `models_allow` / `models_deny`, and where they apply

An account may be usable and still not be allowed to serve the model being requested. The filtering is
per model id, and it happens **after** health and **before** the strategy:

```text
accounts in compiled order
  → drop accounts whose live state is not Ready          (health)
  → drop accounts that do not allow the requested model  (permission)
  → apply the strategy to what remains                   (selection)
```

```text
allow = ["claude-*", "gpt-5"]      deny = []
→ serves claude-opus-4-1, claude-sonnet-4-5, gpt-5

allow = ["*"]                      deny = ["gpt-5-mini"]
→ serves everything except gpt-5-mini

allow = []                         deny = []
→ serves anything (an empty allow list is not "nothing", it is "no restriction")
```

`Account::allows_model` defines the rule exactly, and two details are easy to get wrong:

- **`models_deny` always wins over `models_allow`.** The deny check runs first and returns `false`
  immediately. That is what lets an operator write `allow = ["*"], deny = ["this-one"]` instead of
  enumerating everything else.
- **Matching supports a single trailing `*`.** `glob_match` is a prefix match, not a regex:
  `claude-*` matches `claude-opus-4-1`, and a `*` anywhere except the end is a literal character.
  `*` alone matches everything. This is deliberate — a regex engine is a large dependency for what is
  always a prefix match in practice.

The ordering matters when an account is the only one that allows a model. If the model-permitted
account is also rate-limited, the eligible set is empty and the request fails with the no-account
error in §7 — it does **not** fall through to an account that is healthy but forbidden to serve that
model. Routing a request to an account that must not serve it is worse than failing it.

`models_allow` and `models_deny` are copied into every `AccountPlan`, so the relay evaluates them
per request. [Routing snapshot](04-routing-snapshot.md) §5 records why that is not a compile-time
decision.

Operators edit these lists directly from the panel (the **Models** column on a provider's account
table, or the *Models allowed / Models blocked* fields on the add-account form) and from the CLI
(`mr account add … --model-allow claude-* --model-deny gpt-5-mini`; `mr account list` shows the
result). An empty allow list and an empty deny list are the same thing — the account serves any
model.



### The plan gate, and how the three checks compose

A provider's named model plans (see [configuration](03-configuration.md#model-plans-model_plans-and-the-
accounts-model_plan)) add a third per-model check between the deny list and the allow list. An account
naming a plan may serve only that plan's models; an account naming no plan passes the gate untouched,
which is every account that existed before plans did.

```text
deny entry matches?           → refused, whatever the plan or the allow list say
plan named and model outside it? → refused
allow list non-empty and model outside it? → refused
otherwise                     → allowed
```

The order is deliberate. Deny first, because it is the operator's exception-carving tool and must survive
any other statement: `allow = ["*"], deny = ["gpt-5-mini"]` keeps working on a plan that includes
`gpt-5-mini`. The plan before the allow list, because both must pass - the plan is a catalogue statement
about the tier, not an override of the account's own lists. A model shared by the plan and denied by the
allow list is refused, and so is a model the allow list permits but the plan does not carry.

An empty plan - `"models": []` - is the plan saying "this tier serves nothing", which is a different
statement from naming no plan at all. That distinction is the whole reason the field is optional rather
than an empty-by-default list: an empty-by-default list would silently starve every account that never
mentioned plans.

The case the field exists for is the free-tier key that answers a paid model with `403 tier_not_allowed`.
Without the gate, the relay parks that account as quota-exhausted for an hour - treating a *catalogue*
refusal as a *capacity* one, which is both the wrong diagnosis and a needless outage: the account serves
its own tier perfectly the whole time.

Plans are filters, not exclusive assignments, and this is where that pays off. Two plans may share a
model - a provider's "free" and "edu" tiers both carrying `gpt-5-mini`, say. Both accounts stay
candidates for that model, in the order the strategy already chose, and **the first account in the order
with quota serves**. The plan gate never reorders, never load-balances, and never breaks a tie; it only
removes accounts that could not have answered anyway. An operator who wants a preference among the two
expresses it the way they always have: `priority`, or the free-first billing label.

---

## 6. Health is per account, never per provider

This is the single most important operational rule in this document, and the one both reference
projects got wrong. A provider is **not** healthy or dead. Its accounts are. The provider-level value
is a *derived rollup*, computed by one function so the panel, the compiler and any future metrics
endpoint cannot disagree:

```rust
ProviderHealth::from_counts(total, usable)
```

where `Provider::health(state_of)` defines the inputs as:

```text
total  = accounts that are enabled                            (accounts dropped by the operator are not counted)
usable = enabled accounts whose live state is Ready
```

| Enabled accounts | Usable | Reported | Reads as |
|---|---|---|---|
| 0 | 0 | `Unconfigured` | nothing is set up here |
| > 0 | 0 | `Dead` | everything configured is failing |
| > 0 | < total | `Degraded` | something is wrong, but traffic flows |
| > 0 | = total | `Healthy` | fine |

Only `Healthy` and `Degraded` are `is_serviceable()`. `Dead` and `Unconfigured` both mean no traffic,
but they mean different things to the operator, and conflating them is how a panel trains people to
ignore it.

### The two subtle cases

**One account returning 401 does not disable the provider.** With six accounts and one `AuthFailed`,
the rollup is `Degraded`, not `Dead`, and selection routes around the bad account. This is the whole
reason health is tracked per account: a router that pools its provider's accounts into one health flag
takes an entire provider offline because one key was rotated on a Tuesday.

**A refusal can be narrower than the account.** The tracked unit is the credential, but a `429`
that means "this account has spent its Pro allowance" is not a fact about the credential — it is a
fact about the model. A provider's `cooldown_scope` (`account`, the default; `model`; or `provider`)
decides how far a refusal spreads, and every `KeyStrategy` above skips exactly the accounts and models
it parks. Under `model`, an account refused for one model keeps serving its siblings; under
`provider`, one refused model is skipped on every account, because an untried key would be refused
the same way. See [quota tracking](08-quota-tracking.md#what-a-refusal-is-recorded-against-cooldown_scope).

**A provider whose every account is deliberately disabled is `Unconfigured`, not `Dead`.** This
follows from `total` counting only *enabled* accounts: disable all three accounts and `total` becomes
zero, which is the `Unconfigured` row. It is not an accident of the arithmetic — it is the intended
semantics. A deliberate operator action is not an outage, and painting the panel red for something
working exactly as instructed teaches the operator to ignore red. `Dead` is reserved for the case
where accounts are configured and *none* of them can currently serve.

The distinction is not cosmetic. A `Dead` provider is a paging condition; an `Unconfigured` provider
is an unfinished setup. A `Degraded` provider is neither — it is a state the router handles silently
by selecting a different account.

---

## 7. When no account is usable

The eligible set can be empty for four distinct reasons, and they need four distinct messages:

1. the provider has no accounts at all;
2. every account is disabled by the operator;
3. every account is temporarily unavailable (`backoff`, `rate-limited`, `quota-exhausted`);
4. accounts are usable but none is permitted to serve this model (`models_allow`/`models_deny`).

The relay answers with a routing error — a 4xx the client can act on — and does **not** contact any
upstream, because there is nothing to contact. It must not be a generic 503 for three reasons:

- **A 503 tells the client "try again", and retrying is the one thing that cannot help.** With every
  account in backoff, a retry storm is the failure mode you least want to amplify. A 429-shaped
  failure with the earliest known reset is actionable; a 503 is an invitation to hammer.
- **The four causes have four different fixes**, and only the operator can tell them apart. "No
  accounts" is a missing step; "all disabled" is an instruction; "all cooling down" is a wait; "none
  permitted" is a `models_allow` mistake. One opaque error makes a five-second diagnosis into a
  support thread.
- **It is not an upstream failure.** The upstream was never called. Reporting a provider error for a
  local routing decision misattributes the fault and sends the operator to the wrong logs.

*The relay does distinguish the broad cases programmatically today: a name that resolves to no usable
step gets a `model_not_found` error, and steps that exist with every account unavailable get the
relay's own 429 with the code `no_usable_accounts` and a `Retry-After` derived from the earliest known
reset. What is still the design rather than the code is the finer distinction — separate signals for
"no accounts", "all disabled", "all cooling down" and "none permitted" — so a client can back off
intelligently from the right cause rather than from prose. `Error::NotFound` in
`mr-core/src/error.rs` defines the generic text; the finer HTTP mapping is the part still being
refined.*

---

## 8. Reset-aware priority

`ComboStrategy::ResetAwarePriority` is the one combo strategy that changes traversal order at runtime,
and it exists because the alternative — removing an exhausted step from the chain — loses information
the chain needs.

**Unavailable steps are demoted, never removed.** A step with no usable account moves below every
healthy step and stays in the plan. When its earliest known reset (`available_after` on the account,
or the next quota-window reset) passes, it is **restored to its authored position** — the demotion is
recomputed on each selection from the reset time, so there is no timer to wait on and no configuration
to re-save.

Removal would be simpler and wrong for three reasons:

- **The chain would silently shorten.** `hedge.participants` and `on_winner_fail`'s stable step are
  indices into the step list; removing a step renumbers everything after it. The compiler already has
  to remap those indices when a step is disabled — doing it again at runtime, per request, on a
  changing step set, is a class of bug with no upside.
- **The order is the operator's statement of preference, not a cache.** A step that is out for twenty
  minutes is still the step the operator wants first. A router that forgets that has to reconstruct it
  from a config the relay is not allowed to read.
- **`reset-aware-priority` is only needed because resets exist.** If the strategy removed steps, it
  would be indistinguishable from a chain that was edited by the router — and the operator's next
  panel view would disagree with the file they wrote.

The cost is visible in the relaying: a demoted step is still a place a request can go if everything
above it fails, and it may fail again immediately. That is the correct trade for a chain whose top
entries are quota-bound: trying a step that is about to reset is better than refusing the request, and
the account-level state machine refuses it cheaply if the reset has not actually passed.

`ComboStrategy::needs_availability()` returns true only for this strategy, which is how the machinery
knows to maintain per-step availability stamps for a combo — and, by omission, how it knows not to pay
for them under `priority` and `round-robin`.

The strategy vocabulary is `priority`, `round-robin`, `reset-aware-priority` (also `reset-aware`,
`resetaward`, `quota-aware`). The interaction with quotas and resets in full is developed in the
[combos](06-combos.md) reference and illustrated in a worked configuration in the
[combo cookbook](combo-cookbook.md).

---

## 9. Where the state lives, and how to observe it

Account state is **observed, not authored**, and it is stored accordingly:

| Data | Location | Written by |
|---|---|---|
| `enabled`, `priority`, `weight`, `models_allow`, `models_deny` | `config.json`, per account | the operator, the panel, or `mr` |
| Live account health (cooldown, reset time, failure count) | the relay process's memory (`manarouter-relay/src/select.rs`), keyed by account id — or by account-and-model, or provider-and-model, when `cooldown_scope` widens the key | the relay, from the `429`/`401` it observes |
| Round-robin cursor | the relay's in-memory selection state, not the snapshot | the relay, per request |

The schema has four tables — `account_health`, `usage`, `oauth_credential` and `oplog` — and the
`usage` table exists with `usage_by_account()` reading it while `account_health` has its own read path,
but **nothing writes either one from traffic**: the relay's live view never leaves the process and no
code calls an account-health write path either. So `/api/quota`, which aggregates `usage`, returns
empty in a real deployment, while cooldowns themselves work.

The rule stated in [configuration](03-configuration.md) §11 is unconditional: **never in
`config.json`.** Health is a moving observation; putting it in the authored file would mean the panel
rewrites the operator's configuration every time a request fails, the file's history becomes
unreadable, and a config copied between machines carries one machine's outages to the other. It would
also break unknown-key preservation's promise, which is that the file is exactly what a human or the
panel authored.

Observe it in two places:

- **The panel's provider/account view**, which is intended to render the rollup per provider and the
  state per account via `ProviderHealth::from_counts`. Because no health row is written, what it can
  actually show today is the authored account list, not live cooldowns; the relay-local view is not
  exposed over HTTP.
- **Restarting the relay**, which is the only supported way to clear a stuck cooldown today: the
  in-memory map is rebuilt empty and every account is eligible again. Deleting `state.sqlite` is safe
  for authored configuration — nothing in it is hand-written — but stop the relay first, and note that
  recorded usage and oplog history are lost with the file; it does *not* clear cooldowns, which were
  never in the file.

---

## See also

- [Configuration](03-configuration.md) — `key_strategy` in the authored file, and §11 on per-account health
- [Routing snapshot](04-routing-snapshot.md) — the `AccountPlan` the relay selects from
- [Combos](06-combos.md) — `reset-aware-priority` as a combo strategy
- [Accounts, tags and egress](32-accounts-tags-and-egress.md) — narrowing the pool per step, and where an account's traffic leaves from
- [The hedged race](07-hedged-race.md) — what happens when the chosen step dies
- [Security](21-security.md) — how a credential is attached once an account is chosen
- [LLM_INDEX](LLM_INDEX.md) — the `KeyStrategy` and `AccountState` vocabularies
