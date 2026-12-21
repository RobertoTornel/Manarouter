# Manarouter manual

Manarouter gives applications one local AI endpoint and gives operators control over where requests go. A provider supplies models, a provider account supplies credentials, and a combo defines how the relay chooses among models. Applications send client keys to the relay. The conductor and its panel maintain configuration; the relay serves inference from local configuration and state.

## Components

| Part | What it owns |
| --- | --- |
| [Relay](relay.md) | Listener, startup recovery, runtime dependencies |
| [Routing](routing.md) | Admission, route selection, retries, quotas, and Lean proofs |
| [Inference API](api.md) | Client endpoints, streaming, and local API behavior |
| [Conductor and panel](panel.md) | Administration, authentication, and recovery |
| [Configuration and state](configuration.md) | Files, snapshots, vault, and reload scope |
| [Command line](cli.md) | Installation, local operations, and independent supervision |
| [Accounts](accounts.md) | Identity matching, client-key ownership, and credential proxies |
| [Providers](providers.md) | Catalog, custom endpoints, adapters, model sync, and OAuth |
| [GPU rentals](gpu-rentals.md) | Sizing, deployment, serving, lifecycle, and Colab and Kaggle notebooks |
| [GPU jobs](gpu-jobs.md) | Job submission, state, and cleanup |
| [Peers and updates](peers.md) | P2P config/credential sync, pairing codes, conflicts, failover, and opt-out updates |

## Guides

- [Design and review panel UI](guides/ui-design.md)
- [Stage and test on ports 20903 and 20904](guides/staging-and-testing.md)
- [Decide when and how to add a test](guides/writing-tests.md)
- [Add a custom provider](guides/custom-provider.md)
- [Add a GPU rental platform](guides/gpu-rental-platform.md)
- [Create Colab notebooks](guides/colab-notebooks.md)
- [Create Kaggle notebooks](guides/kaggle-notebooks.md)
- [Design philosophy](design-philosophy.md)
