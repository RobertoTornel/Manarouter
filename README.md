# Manarouter

Manarouter is a self-hosted gateway for AI APIs. Point an app at one local endpoint, give it a client key, and choose a provider model or a **combo** that names a set of possible routes. Manarouter keeps provider credentials in its vault.

The relay serves inference on `127.0.0.1:20900`. The conductor serves the web panel on `127.0.0.1:20901` and manages configuration. The relay can serve configured routes while the panel is down. The panel can diagnose and change configuration while the relay is down. Both processes read local configuration and state, and an optional Kaggle cold wake calls the conductor.

## Run locally

On Linux x86-64 or ARM64, download the installer and run it as your user:

```bash
curl -fsSLo manarouter-install.sh https://raw.githubusercontent.com/RobertoTornel/Manarouter/main/installer.sh
bash manarouter-install.sh
mr serve
```

The installer downloads a release bundle, verifies its SHA-256 checksum, and installs the relay,
conductor, CLI, panel, and manual. Set `--systemd-user` to install separate user services. From a
source checkout, use `./installer.sh --from-checkout` when you want to build local changes.

Open the panel at `http://127.0.0.1:20901`. Add a provider and account, add or sync a model, and create a client key. Configure an OpenAI-compatible client with base URL `http://127.0.0.1:20900/v1` and the client key. Copy the exact model ID from the panel or the relay's `GET /v1/models` response. For Anthropic-compatible clients, use `http://127.0.0.1:20900` and the Messages API.

For user services, installation options, and safe handling of credentials, see the [CLI](docs/cli.md) and [configuration](docs/configuration.md).

## Manual

The [main index](docs/index.md) links to the component reference and all guides. The same manual is available under Docs in the panel.

> Simplify, then add lightness.
