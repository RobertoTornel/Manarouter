# Working on Manarouter

Start at the [manual index](docs/index.md) and read the chapter for the code you are changing. Follow **“Simplify, then add lightness”** and the [design philosophy](docs/design-philosophy.md). Verify the implementation and its tests before claiming behavior.

- The relay is the inference service. The conductor owns the web panel and administrative API. Preserve independent startup, shutdown, and recovery.
- Comments are not allowed in code, styles, or markup. Make the code clear enough to stand on its own; if a comment feels necessary, refactor the code instead. Consolidate decisions behind one source of truth and pass the result as a simple flag or value rather than repeating the same choice in multiple places.
- Preserve unrelated working-tree changes. Characterize behavior at normal entry points before simplifying the path. Run focused tests and broader checks appropriate to the edit.
- For panel UI changes, use the [UI design guide](docs/guides/ui-design.md) to plan the workflow, reuse components, and review accessibility and interaction states.
- Use the [test guide](docs/guides/writing-tests.md) to decide when to add a test and choose the narrowest boundary that can catch the regression.
- Use the [staging guide](docs/guides/staging-and-testing.md) for local tests. Set separate `MANAROUTER_CONFIG_DIR` and `MANAROUTER_STATE_DIR` before using staging ports 20903 and 20904.
- Treat provider credentials, client keys, vault keys, and panel passwords as secrets. Never ask for them in chat or put them in command arguments, logs, or generated files. Use `mr account add PROVIDER --secret-stdin` and save a client key's one-time output securely.
- Testing against a provider is allowed on the cheapest model that provider offers; choose that model for any real-endpoint test. Get the operator's consent before syncing models, generating against a more expensive model or endpoint, or starting billable GPU work. Explain the effect and ask before changing or deleting live configuration, credentials, or rental records.
- Always take a backup before changing live configuration, credentials, state, or deployment binaries, and keep backups outside the active paths.
- Always test changes on the test panel and test relay first; keep their config, state, and ports isolated from production. Never test on the live panel or live relay.
- The panel defaults to local access. Check auth, network restrictions, and TLS before advising on remote access.
