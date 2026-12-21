# Command line

> **Simplify, then add lightness** — Lotus motto

`mr` is the operator CLI. Run `mr --help` and `mr COMMAND --help` for the flags built into the installed version. `--json` is a global option for machine-readable read output; `--config-dir DIR` selects a configuration directory.

## Install or upgrade

Run [installer.sh](../installer.sh) on Linux x86-64 or ARM64 to install the latest published
release. This path requires curl, tar and sha256sum. The installer verifies the archive, then
switches to the new bundle. Re-running it upgrades the binaries and bundled panel assets.
`MANAROUTER_RELEASE_URL` can point at a specific release's asset directory. The installer only
installs published release binaries and does not build from source.

Add `--systemd-user` for separate relay and conductor units. Add `--no-start` to install the
units without starting them. The release workflow packages and publishes the assets on a
`v*` tag.

## Commands

- `mr provider add|list|show|test|remove ...` manages upstream definitions.
- `mr account add|list|remove ...` manages provider accounts and credentials. Use `mr account add PROVIDER --secret-stdin` and enter the secret in the terminal, then send EOF; do not put secrets in command arguments.
- `mr models sync|list PROVIDER` refreshes and displays a provider model catalogue. Sync may contact the provider and consume quota.
- `mr combo add|list|show|remove ...` manages operator-defined multi-step routes.
- `mr key create|list|disable ...` manages client keys accepted by the relay. `mr key create --label LABEL --print` prints a key once; save it securely.
- For key creation or rotation with `--json`, add `--print` to receive the new key in the response.
- `mr raw send PROVIDER PATH ...` makes a custom request to one upstream provider using its stored credential. Use `--allow-origin https://control.example.com` to authorize an additional trusted destination for that request.
- `mr notebook create` writes a notebook to stdout, offline and without contacting any service; the same file works in Colab or Kaggle, where you import it manually. Redirect the output into a file:
  - `mr notebook create --llama-cpp --model owner/gguf-repo --quant Q4_K_M --cache-quant q8_0 --context 4096 --gpu T4 > model.ipynb` builds the default llama.cpp notebook: it downloads a GGUF model from a public Hugging Face repository and the pinned llama.cpp CUDA 12.8 prebuilt tools, and runs one finite `llama-cli` response per run. `--quant`, `--cache-quant` (both KV caches), `--context`, `--max-tokens`, `--gguf-file` (an exact file, overriding quant matching) and `--revision` adjust the prefilled settings; the defaults match the panel dialog.
  - `mr notebook create --model owner/repo --gpu T4 > model.ipynb` builds a Transformers notebook that runs finite interactive text generation for a Hugging Face model; the existing behavior is unchanged when `--llama-cpp` is absent.
  - `mr notebook create --script task.py --gpu T4 > task.ipynb` wraps a Python script's code as a custom notebook.
  - `--gpu` records your GPU preference in the notebook; it is a visible hint, not a request the exporter sends. Select the runtime in the platform's settings when you import and run the notebook. See [Create Colab notebooks](guides/colab-notebooks.md), [Create Kaggle notebooks](guides/kaggle-notebooks.md), and [GPU rentals](gpu-rentals.md).
- `mr doctor` checks local config, credentials, snapshot, and ports. `mr doctor --live` checks the running relay with a throwaway key; `mr doctor --live MODEL` also sends a small completion that may incur a charge.
- `mr serve` runs the relay and conductor together in the foreground. `--relay-port PORT` and `--control-port PORT` are temporary port overrides.
- `mr migrate` imports an earlier OmniRoute installation; it is dry-run by default.
- `mr version` reports version and config locations.

The `config` and `vault` command groups currently return an explicit unimplemented error. Use the panel or edit local configuration when needed.

## Process supervision

`mr serve` finds `manarouter-relay` and `manarouter-conductor` beside the `mr` executable first, then on `PATH`. Build from the repository with `cargo build --release`, or install using `installer.sh`. It supervises each child independently: a missing binary or child exit is reported for that service while the other can remain available. Ctrl-C or SIGTERM requests orderly shutdown.

For unattended operation, the installer can install systemd user units. The relay and conductor are separate units; restart the one whose function needs recovery. A control-plane restart does not require restarting a healthy relay.

## Exit codes

`mr` reports 0 for success, 1 for general failure (including I/O, network, or vault errors), 2 for usage errors, 3 for validation failure, and 4 when a named resource is not found.
