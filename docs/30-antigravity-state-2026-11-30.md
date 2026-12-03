# Antigravity: measured state, 2026-11-30

An earlier note in this session claimed Antigravity's credentials were "expired" and that a
renewal was needed. That was wrong, and this records what is actually true so nobody re-labels a
healthy provider as broken.

## Credentials are fine, and `expires_at` is not a health signal

All three enabled accounts answer `200`. The database says otherwise, which is the trap:

| Account | `expires_at` | Verdict per the row | Actually serving |
| - | - | - | - |
| Torcan Casa | 2026-11-27 17:14 | expired 71.7 h ago | **200** |
| Roberto Tornel Candel | 2026-11-29 14:25 | expired 26.5 h ago | **200** |
| Music Youtube | 2026-11-29 14:26 | expired 26.5 h ago | **200** |

`expires_at` is the *access* token's expiry. A Google access token lives about an hour; the
refresh token underneath it is what matters, and the relay uses it on demand. Confirmed rather
than assumed: `revision` stays at 1 and `updated_at` does not move after successful requests, so
the refreshed access token is held in memory and never written back to `oauth_credential`.

**Consequence:** a row that reads "expired" is the normal, healthy steady state for this platform.
Do not diagnose Antigravity from `expires_at`, and do not send the operator through a re-login on
that basis. Read `account_health` (all three: no state, 0 consecutive failures) and send a request.

## Measured behaviour

```
15 concurrent requests, gemini-2.5-flash   -> 15/15 HTTP 200, 15/15 useful answers, 1.3 s total
streaming (SSE)                             -> 5 frames, [DONE], assembled "1, 2, 3, 4, 5", finish stop
quota (retrieveUserQuota, 0.4 h old)        -> Torcan Casa 487 used, Roberto 4, Music Youtube 0
```

## The one real failure, and it is not authentication

`gemini-3-flash` at `max_tokens: 64` returns **200 with empty `content`** and
`finish_reason: length`, because reasoning consumes the whole allowance:

| model | max_tokens | reasoning tokens | content |
| - | - | - | - |
| gemini-3-flash | 64 | 59 | `"P"` (truncated) |
| gemini-3-flash | 256 | 83 | `"PONG"` |
| gemini-3-flash | 512 | 92 | `"PONG"` |

This is the same *symptom* as the Modal one fixed in `04aa4c2` — a 200 that carries no answer —
but it is **not** the same bug, and the Modal cure does not transfer. The level variants do not
actually stop the thinking:

| model | max_tokens | reasoning tokens | content | finish |
| - | - | - | - | - |
| gemini-3-flash | 64 | 59 | `"P"` | length |
| gemini-3-flash-none | 64 | **57** | `"PONG"` | stop |
| gemini-3-flash-low | 64 | 58 | `"PONG"` | length |

The `-none` variant still spent 57 of its 64 tokens reasoning; it only fit the answer because the
remaining three were enough for `PONG`. The 57-vs-59 spread is noise, not a control. Google
documents the reason: the Gemini 3.x models **always** use thinking, and it cannot be turned off
([Firebase AI Logic](https://firebase.google.com/docs/ai-logic/thinking) — "You cannot disable or
turn off thinking for these models"). The floor for `*-flash` is the `minimal` level, not zero.

So unlike vLLM, where `thinking_token_budget: 0` is an instruction the engine honours, there is no
zero to send here — a zero budget has nothing to bind to. The relay must not fake one: capping a
budget the surface does not accept would be inventing a capability this platform lacks.

A zero was actually sent here once, to find out rather than to assume, and it changed nothing.
That change is now reverted (`ab04ad1`), because the measurement did not support it:

| model | max_tokens | reasoning tokens | content | finish |
| - | - | - | - | - |
| gemini-3.8-flash-low | 32 | 29 | `""` | length |
| gemini-3.8-flash-low | 64 | 60 | `""` | length |
| gemini-3.8-flash-low | 128 | 64 | `"PONG"` | stop |

The wire body carried `thinkingConfig: {thinkingLevel: "low", thinkingBudget: 0}` — the budget
really was zero and the surface returned `200`, not an error — and thinking still consumed the whole
allowance. `thinkingLevel` is what binds; a numeric budget on the same object does not override it.
Sending both is not merely redundant, it is the shape another Gemini surface rejects outright:
Google AI Studio answers `400` with "You can only set only one of thinking budget and thinking
level" when the two appear together. So there is nothing to gain by sending the budget and a
correctness reason not to.

The honest guidance is therefore about the allowance, not the level: give `gemini-3-flash` 256+
output tokens for a short answer, or it spends the allowance thinking and returns `content: null`
with `finish_reason: length`. This is a real constraint on using the model for cheap,
latency-sensitive calls, and it belongs in the provider's notes rather than in a silent clamp.

## Stale model catalog, measured 2026-12-01

A request for `gemini-3.8-flash-low` answered `404 Requested entity was not found` from the
upstream — a Google status, not a relay one. Sweeping all 34 configured models settled why:

| Result | Models |
| - | - |
| `404` | `gemini-3.8-flash-low` / `-medium` / `-high`, `gemini-4-argon-low` / `-medium` / `-high`, `gpt-oss-120b-medium` |
| `400` | `gemini-3.1-flash-image` (rejects a text-only turn) |
| `200` | the other 27, including `gemini-3.8-flash-tiered` |

So authentication is fine and the catalog is not: `gemini-3.8-flash-tiered` answers while the
three fixed-level 3.8 spellings 404, which reads as Google replacing per-level ids with the tiered
one. Nothing in the relay is wrong, and no amount of re-login fixes a 404.

There is no supported way to refresh this catalog. `mr models sync` refuses outright —
"`antigravity` is an OAuth provider and has no stored credential for the CLI to use" — and the
conductor's `POST /api/providers/{id}/models/sync` reaches `AuthKind::OAuth => {}`, an empty arm
whose own comment says the conductor cannot mint an OAuth session. Both paths assume a static
credential; Antigravity mints a token per request inside the relay. Until a sync path runs through
the relay's OAuth, the model list is whatever was last entered by hand.

## If a re-login genuinely is needed

`mr` has no `login` subcommand; the OAuth flows live on the conductor's control API and in the
panel. The route is the panel at `http://127.0.0.1:20901` → Providers → Antigravity → add
account, which drives `POST /api/oauth/antigravity/authorize` and opens the Google consent screen.
`mr account add antigravity --secret-stdin` exists but takes a pasted credential, so it is the
wrong tool for an OAuth platform — there is no secret to paste.

Before starting one, confirm the account is actually failing: check `account_health`, then send a
request. A re-login does not fix a 429, and it does not fix reasoning that eats the answer.

## Short-burst 429s are a rate limit, not the weekly quota (measured 2026-12-02)

Between 07:02 and 07:35 UTC both accounts answered `429 RESOURCE_EXHAUSTED` for
`gemini-4-hydrogen-high` (99 refusals logged, two bursts of a few minutes each), while
`retrieveUserQuota` kept reporting the weekly window at 99.7% / 100% remaining with a reset
six days out. Both are true: the weekly allowance is nearly untouched, and the *per-minute*
burst cap is what exhausted. `RESOURCE_EXHAUSTED` is the one status Google sends for both, so
the weekly numbers cannot refute a short-burst refusal and a re-login cannot fix either.

The relay handled it as designed: hold and retry silently up to the 15 s ceiling, then stop
and let the combo's sibling steps carry the request. Two minutes of quiet and the next
request answered `200` again (multi-turn, correct recall, `finish_reason: stop`), so nothing
is parked and nothing needs an operator.

Consequence for diagnosis: a 429 storm on one model, with the weekly window nearly full, is
burst pacing. Wait it out or lower the client's request rate; do not re-login, and do not
read the weekly total as contradicting the refusal.

## A third, distinct refusal: `503 MODEL_CAPACITY_EXHAUSTED` (measured 2026-12-03)

Antigravity answers a model it cannot place *at this instant* with a third shape, which is neither
a 429 nor a spent window:

```json
{"error": {"code": 503, "status": "UNAVAILABLE",
           "message": "No capacity available for model gemini-4-hydrogen-high on the server",
           "details": [{"reason": "MODEL_CAPACITY_EXHAUSTED", ...}]}}
```

The word "exhausted" in the reason string is the trap. This is a cold pool for one model, and it
refills within seconds: 20 sequential single-turn requests returned 14 answers and 6 of these,
interleaved, with the same two accounts answering fine either side of each refusal. It is not
`RESOURCE_EXHAUSTED`, which carries a reset instant and means the window is spent.

The relay misread it. It landed as `CooldownReason::Backoff`, and `advance_step` is true for
everything that is not `RateLimited`, so the request failed over and then surfaced in **0.7 s** —
while the capacity it wanted was available, and while the relay's own 15 s silent-hold budget went
unused. Fixed in `manarouter-relay`: the body is recognised as a per-model capacity throttle and
classified `RateLimited`, so it holds and re-probes like a 429.

| measurement (20 sequential, same accounts) | before | after |
| - | - | - |
| `200` | 14 | **19** |
| `503` surfaced to the client | 6 | **1** |
| slowest request | 2.1 s | 11.2 s (held, then ceiling) |
| burst of 6 concurrent | — | **6/6 `200`** |

The one remaining failure is the intended behaviour: it held for the full 15 s ceiling and then
surfaced rather than hanging, which is the ceiling's whole purpose. The hold itself is visible in
the journal as `upstream throttled the step; holding and re-probing silently`, followed by the
re-probe and `served`.

Consequence for diagnosis: a `503` naming `MODEL_CAPACITY_EXHAUSTED` on one model is neither a
credential problem nor a spent window. It clears on its own; the relay now waits for it instead of
failing the request. Do not re-login, and do not read it as the weekly total contradicting itself.
