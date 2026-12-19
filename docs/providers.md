# Providers: catalog, adapters, and account data

> *Simplify, then add lightness.*

This chapter describes how Manarouter identifies upstreams, translates their APIs, discovers
models, and records optional usage information. It is grounded in the provider and dialect code
shipped in this repository; a name in a catalog is not a promise that every upstream feature is
supported.

## The pieces

An operator configures a **provider** (an upstream endpoint and wire dialect), then attaches one or
more **accounts** (credentials) to it. A model belongs to the provider and is addressed through the
gateway as `provider-id/model-id`. A client key is a separate credential for callers of the local
gateway. Never put an upstream credential in a client application or confuse it with a client key.

The compiled-in seed list is [`catalog/providers.toml`](../catalog/providers.toml). The Rust loader
and template validation are in [`crates/mr-core/src/catalog.rs`](../crates/mr-core/src/catalog.rs).
It supplies defaults to the CLI and panel; it is not read on the relay request path and does not
hold operator credentials. Instantiating a template copies endpoint settings into the operator's
configuration. Editing the catalog is a source change, not a way to configure one running
installation.

Provider configuration and validation live in
[`crates/mr-core/src/model.rs`](../crates/mr-core/src/model.rs) and
[`crates/mr-core/src/dialect.rs`](../crates/mr-core/src/dialect.rs). An upstream's **dialect** is
the shape of its HTTP API, not its vendor name. The relay uses the configured dialect to select a
translator and route. A vendor that implements the OpenAI API can usually use the OpenAI dialect;
choosing a similar label does not make an incompatible wire protocol compatible.

## Choose a catalog provider or configure an endpoint

Use the panel's **Providers → Add provider** to select a preset or **Custom (manual)**. Review the
dialect, base URL, authentication style, and capabilities before saving. Add a credential to an
account after creating the provider. The panel's provider editor and presets are in
[`panel/view-providers.js`](../panel/view-providers.js); the server validates the saved provider.

The CLI can instantiate a shipped provider by ID, for example `mr provider add openai`. To add an
OpenAI-compatible service that has no preset, use its API root as the base URL:

```sh
mr provider add myservice \
  --dialect open-ai \
  --base-url https://api.example.invalid/v1 \
  --auth bearer \
  --capability chat \
  --capability models
```

The provider ID may contain ASCII letters, digits, `-`, `_`, and `.` and is at most 64 characters.
The CLI accepts `--label`, repeated `--capability`, and repeated `--header "NAME: VALUE"` too.
`--base-url` must begin with `http://` or `https://`; provider validation limits non-loopback
endpoints to HTTPS. For exact accepted spellings and further options, run `mr provider add --help`.

Authentication choices include `bearer`, `api-key` (defaults to `x-api-key`),
`header:NAME[:PREFIX]`, and `query[:PARAM]`. For custom header authentication, use a name such as
`header:xi-api-key`; put only a non-secret prefix here. Do not put an actual credential in
`--header`, a URL, shell history, or command arguments. Store it on an account through the
interactive terminal input:

```sh
mr account add myservice --secret-stdin
```

Paste the upstream credential in the terminal and send EOF (Ctrl-D). It is stored in the local
encrypted vault; protect the local `vault.key` and its backups. Never paste the credential into
chat. The account command's exact options are available with `mr account add --help`.

## Plans and prices

Use the provider editor's **Plans** tab to define catalogue tiers. Search the provider's models
and select the ones that each plan can serve. Before a model list is available, enter a known
model ID or a trailing-`*` pattern. Assign a plan in the provider's accounts table. An account
without a plan can use every provider model, subject to its own model access rules. See
[Accounts](accounts.md) for credential assignment and egress.

Set model prices in USD per million tokens in the provider's model editor. **Refresh reference
prices** uses the bundled table for that provider's models. Saving an unpriced model also checks
the table. The optional **Reference pricing model** connects a renamed model to a bundled entry
without changing the name sent upstream. For example, `z-ai/glm-5.3-flash` and
`zai/glm-5.3-flash` resolve to the same reference. The full model variant is preserved, so
`glm-5.3-flash` keeps a separate price from `glm-5.3`.

**Sync models** updates prices when the upstream model list includes OpenRouter-style pricing.
Manual rates take precedence, followed by upstream rates and bundled reference rates. Clear both
manual token prices to return to a reference price where available.

## Models and synchronization

Inspect saved entries with `mr models list myservice`; fetch the upstream's model list with
`mr models sync myservice`. Synchronization is a real authenticated upstream `GET /models` request
and may use provider quota or trigger charges. Run it only when you intend to contact that service.
It stores discovered model entries and merges them according to their source; it does not prove a
model supports every declared capability. If the endpoint has no compatible model-list route,
record or add model entries through the supported configuration/panel workflow instead of
assuming sync will work. See [`crates/mr-cli/src/models.rs`](../crates/mr-cli/src/models.rs).

The CLI provider test is also a real authenticated request. It can exercise the first saved model
or a model specified with `--model`; it may consume quota. Do not treat successful model listing
as proof that chat, streaming, tools, images, or other routes behave compatibly.

## Dialect adapters

The closed set of dialects and capability compatibility rules are in
[`crates/mr-core/src/dialect.rs`](../crates/mr-core/src/dialect.rs) and
[`crates/mr-core/src/model.rs`](../crates/mr-core/src/model.rs). Wire conversions live in
[`crates/mr-dialects/src`](../crates/mr-dialects/src). The adapter registry is
[`crates/mr-dialects/src/lib.rs`](../crates/mr-dialects/src/lib.rs). Some dialects are vendor
specific and include protocol behavior beyond ordinary JSON path forwarding.

There are two distinct tasks:

1. **Configure a compatible endpoint.** If the service speaks a supported dialect and the
   supported routes match, configure its base URL, auth, headers, and capabilities. A route
   override can change a static path for a client route where configuration supports it. This
   cannot change request or response bodies, streaming events, transport, or per-request path
   parameters.
2. **Implement a new wire dialect or OAuth platform.** If the endpoint needs a different body,
   event stream, handshake, or transport, add and test adapter code, register the dialect and its
   capabilities, and update validation/config serialization as needed. OAuth is separate: an
   `oauth` auth setting names an implemented platform, it does not create an OAuth login flow.
   Implement the OAuth client, token lifecycle and account integration before advertising a new
   platform.

For code work, start with the registry and dialect definitions above, then inspect the relay's
routing and translation caller and the dialect unit/fixture tests. Match the test coverage for the
wire behavior being added; a catalog row alone is not an adapter.

## OAuth sign-in

In the provider's account form, select **Connect** and follow the sign-in instructions. For a loopback redirect that cannot load in your browser, paste the full callback URL into the form. Select **Cancel sign-in** during any OAuth flow to stop the pending attempt. See the [provider sign-in form](../panel/view-providers.js) and [OAuth session registry](../crates/mr-core/src/oauth/session.rs).

## Quota and pricing metadata

Provider templates may include documented quota-window hints. Account quota readers are separately
registered in [`crates/mr-core/src/quota/registry.rs`](../crates/mr-core/src/quota/registry.rs),
with provider-specific implementations in [`crates/mr-core/src/quota`](../crates/mr-core/src/quota).
Quota display and probing depend on those implementations and the provider's API; a catalog quota
hint does not mean live quota probing exists. Treat quota results as provider-reported status, not
as a billing guarantee.

Pricing and model metadata are data maintained separately in
[`catalog/pricing.json`](../catalog/pricing.json) and
[`catalog/model_meta.json`](../catalog/model_meta.json). They are not inferred from a successful
sync. Verify the source, currency, and freshness before using a displayed price for a cost
estimate; missing metadata is not free usage. Provider requests can incur charges.

## Legacy migration

The implemented import is specifically `mr migrate omniroute`; it is not a general importer for
arbitrary provider files. Its default is a read-only plan, and `--apply` performs the import. The
migration has provider/account-specific rules, including credential handling, so inspect
[`crates/mr-cli/src/migrate.rs`](../crates/mr-cli/src/migrate.rs) and
[`crates/mr-core/src/oauth/migrate.rs`](../crates/mr-core/src/oauth/migrate.rs) and run
`mr migrate omniroute --help` before using it. Do not infer support for other legacy formats or
manually rename stale dialect values. Back up relevant configuration before applying a migration.
