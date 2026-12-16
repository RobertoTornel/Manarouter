# Add a custom provider

> *Simplify, then add lightness.*

Use this guide when the service you want is not listed as a built-in preset. It assumes the
upstream already speaks a Manarouter-supported wire dialect. A custom provider entry configures an
endpoint; it does not teach Manarouter a new protocol.

## Before you start

Find the upstream's API base URL, supported API shape, authentication method, and model IDs. Decide
which routes it actually supports. For an OpenAI-compatible endpoint, use the URL prefix expected
by its API (often ending in `/v1`) and the `open-ai` dialect. If it has an OpenAI-like URL but a
different request format, check the supported dialect code first; a URL alone cannot establish
compatibility.

Keep the upstream credential in your terminal. Do not paste it into chat, a URL, a static header,
shell history, or command-line arguments. Manarouter's account secret input stores it in the local
vault; protect the vault key and backups.

## Panel steps

1. Open the local panel, normally `http://127.0.0.1:20901`, and open **Providers**.
2. Choose **Add provider**, then **Custom (manual)**.
3. Enter a provider ID and optional label. Select the upstream's actual supported dialect, enter
   its base URL, choose the auth style, and select only the capabilities you have confirmed.
4. Save the provider, open its account controls, and add an account. Enter the secret directly in
   the panel's credential field and save it there. Never send it to the assistant.
5. If the service exposes a compatible model-list endpoint, sync or refresh its models. This
   contacts the upstream and may use quota or incur charges. Otherwise, add model information
   through the available configuration workflow.

The provider editor is implemented in [`panel/view-providers.js`](../../panel/view-providers.js).
The panel and backend enforce the dialect's allowed capabilities; an unsupported capability is
not made to work by checking its box.

## CLI steps

Example for a bearer-authenticated OpenAI-compatible service:

```sh
mr provider add myservice \
  --dialect open-ai \
  --base-url https://api.example.invalid/v1 \
  --auth bearer \
  --capability chat \
  --capability models
mr account add myservice --secret-stdin
```

When prompted by the account command, paste the credential in your terminal and send EOF (Ctrl-D).
The credential is not passed as an argument. Never use a `--secret <value>` form: it can expose a
credential through shell history or the process list. Protect the local `vault.key` file and its
backups.

Provider IDs allow letters, digits, hyphens, underscores, and periods, up to 64 characters. A
custom provider must have a base URL and a dialect; `--base-url` must start with `http://` or
`https://`, and provider validation only permits plain HTTP for loopback endpoints.

### Authentication and extra headers

`--auth` accepts these forms:

| Value | Request authentication |
|---|---|
| `bearer` | `Authorization: Bearer …` |
| `api-key` | API key header, default `x-api-key` |
| `api-key:HEADER` | API key in the named header |
| `header:NAME` | Credential in a header with no prefix |
| `header:NAME:PREFIX` | Credential in a header with the given prefix |
| `query:PARAM` | Credential in the named query parameter, default `key` |

Use query authentication only when the upstream requires it: URLs can be recorded in logs. The
credential itself belongs in the account vault, not in the parameter value or URL. `--header
"NAME: VALUE"` adds a static header for non-secret protocol metadata; do not put credentials there.
For example, `--header "anthropic-version: 2023-06-01"` sets a version header.

Repeat `--capability` for each supported route family. Other available creation options include
`--label`, `--key-strategy`, `--cooldown-scope`, and connection/response timeouts. Run
`mr provider add --help` and `mr account add --help` for the exact options in your build.

## Verify the configuration locally

After saving, these commands inspect local configuration and do not call the upstream:

```sh
mr provider show myservice
mr models list myservice
```

If the upstream supports a compatible model-list route, you can fetch models with:

```sh
mr models sync myservice
```

Sync makes an authenticated upstream request and may consume quota or incur charges. A provider
test is also a real authenticated request; run `mr provider test myservice` only if you intend to
contact the upstream. A successful sync or test does not guarantee every advertised capability,
streaming behavior, tool format, or model is compatible.

Use the model name reported by `mr models list`, typically `myservice/MODEL_ID`, when routing a
request through Manarouter. The local OpenAI-compatible API is normally
`http://127.0.0.1:20900/v1`; its separate client key is required for application requests. Keep
that client key distinct from the upstream account credential. See [Providers](../providers.md)
and the repository's [getting-started guidance](../../README.md).

## When a custom endpoint is not enough

The CLI can configure a custom endpoint only with a dialect the binary already knows. Static
headers and route path overrides cannot translate a new JSON body, event stream, handshake, or
transport. Implementing those requires a code-level dialect and registry/validation changes, with
tests for the upstream wire behavior. Likewise, `--auth oauth:PLATFORM` only selects a platform
already implemented by the OAuth subsystem; it does not create login, refresh, or account support.
See [`crates/mr-dialects/src/lib.rs`](../../crates/mr-dialects/src/lib.rs),
[`crates/mr-core/src/dialect.rs`](../../crates/mr-core/src/dialect.rs), and
[`crates/mr-core/src/oauth`](../../crates/mr-core/src/oauth) before planning that work.
