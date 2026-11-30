# The catalogue's `modal` entry points at nothing

`catalog/providers.toml` carries an entry with id `modal`, and it is not a Modal endpoint:

```toml
[[providers]]
id = "modal"
label = "Modal"
dialect = "open-ai"
base_url = "https://api.modal.ai/v1"
auth = { type = "bearer" }
note = "UNCERTAIN: recorded from the reference router's registry, not confirmed against the vendor's own documentation..."
```

Measured on 2026-11-30:

```
$ getent hosts api.modal.ai
76.223.54.146   api.modal.ai
13.248.169.48   api.modal.ai

$ curl -sS -o /dev/null -w '%{http_code}' --max-time 20 https://api.modal.ai/v1/models
curl: (35) OpenSSL/3.0.13: error:0A000458:SSL routines::tlsv1 unrecognized name
http=000
```

The name resolves, so this is not a missing DNS record. It is worse: the address answers on 443 and
then fails the TLS handshake with `unrecognized_name`, which is a server with no certificate for
this host — a parked domain in front of a shared load balancer, not an API. A handshake that never
completes cannot produce a 401, a 404 or any other upstream answer, so a provider created from this
template cannot work and cannot fail informatively either.

## Why it is worth a note rather than a shrug

Modal's own product is `modal.com`; `modal.ai` is a different domain that happens to resolve.
`modal.com` has no OpenAI-compatible chat endpoint at all — deployment is CLI and gRPC, and this
project's rental path drives the CLI (`crates/manarouter-relay/src/modal_wake.rs`). So there is no
correct `base_url` to substitute: the entry should not exist, and its presence is a claim that Modal
can be used as a hosted chat provider, which is false.

## The namespace cost

The id `modal` is the natural spelling for the thing operators actually want:

```
mr provider add modal/orcarouter/Qwen3.8-27B-Uncensored-NVFP4
```

That spelling is taken by the dead entry, so a "add a rented Modal model by naming it" shorthand
either has to pick a worse name or reclaim `modal`. Reclaiming is the better outcome: the entry
cannot serve anything, and an operator typing `modal` means the rental path every time.

## The wider pattern

164 of 214 catalogue entries carry the same `UNCERTAIN` note, inherited from a reference router's
registry rather than confirmed against each vendor. Most are probably fine. This one was checked and
is not, which is the argument for not treating the file as verified: a catalogue entry is a claim
that a base URL serves a wire dialect, and nothing in the build checks that claim.

Removing or repointing this entry is a change to shipped seed data, not to an operator's config, so
it does not affect any installation that already instantiated a provider from it.
