# 35 — The staging rulebook: how to test without touching prod

The one-sentence version: **prod is defined by its data directory, not by its
port — keep the directories separate and prod cannot be hurt.**

This document is the standing rulebook for any change that has to run a real
Manarouter process before it is trusted. `docs/32-test-relay.md` is the
provider-probing procedure that follows these rules; this document is the
rules themselves, why they exist, and what promoting a verified change to prod
requires. They were written after the mistral-vibe-api work (December 2026)
and this rulebook generalises it.

## 1. What "prod" and "staging" actually are

There is exactly one production instance and any number of throwaway
instances. Which one a process belongs to is decided entirely by two
environment variables, read by `mr-core` (`config.rs`, `config_dir()` /
`state_dir()`):

| Instance | Config dir | State dir | Ports | Lifetime |
|---|---|---|---|--- |
| **prod** | `~/.config/manarouter` | `~/.local/state/manarouter` | 20900 / 20901 | permanent, systemd user units |
| **staging** | anything else, conventionally `/tmp/opencode/mr-test/config` | `/tmp/opencode/mr-test/state` | 20903 (relay), 20913 (panel) | as long as the work needs; killed after |

The isolation is structural, not disciplinary. A staging process launched with
its own `MANAROUTER_CONFIG_DIR` and `MANAROUTER_STATE_DIR` **cannot** read or
write prod's `vault.enc`, `vault.key`, SQLite store, or `config.json` — there
is no code path that reaches across the directory boundary. Misconfiguring the
staging instance breaks staging only.

The name of the trap: `mr` and the binaries resolve their data through those
env vars *silently*. Run the wrong command in a shell that still has
`MANAROUTER_CONFIG_DIR` exported and you are operating on staging while
believing you are on prod (or the reverse). Every command in this rulebook
therefore spells the env vars out inline (`env VAR=… cmd`), never relies on an
export from an earlier command, and §4's self-check exists because of exactly
this trap.

Port 20902 is reserved: nothing else may bind it, so a future harness can rely
on finding it free.

## 2. The rules (each exists because breaking it hurts)

1. **Never start, stop, or restart anything bound for prod's directories or
   ports.** No `systemctl --user restart`, no `mr serve` without explicit test
   env vars, no `kill` of a PID you have not confirmed belongs to staging. The
   current prod PIDs are discoverable via
   `systemctl --user status manarouter-relay manarouter-conductor` — if a PID
   does not appear there, it is not prod and may be signalled; if it does,
   leave it alone.
2. **Never copy state from staging back to prod.** Data flows prod → staging
   only, when needed, and file-level (`vault.enc` + `vault.key` + a read-only
   dump of the store), never by running a tool against both. In the common
   case (new platform, new provider, panel change) staging needs **none** of
   prod's state — a fresh empty vault is not a limitation, it is part of the
   test. Copying `vault.key` is copying every stored credential; treat the
   request to do so as needing justification, not as a default.
3. **A login performed from staging is a real login.** The staging panel talks
   to the same real providers as the prod panel. A Freebuff/Codex/Copilot
   device sign-in stores its token in the staging vault — that part is safe —
   but it also creates a real upstream session, consumes upstream quota, and
   may lock a session slot (`model_locked`, session limits). Get explicit
   consent before the first sign-in of any platform from staging, state what
   it will do upstream, and prefer a captured/mock upstream (the §32 capture
   proxy) when the goal is to test *our* code rather than the vendor's.
4. **Copy credentials one direction, and mind the refresh grant.** When a test
   genuinely needs a live credential, follow §32's rules: sync
   production → test file-level, and remember the refresh grant is shared by
   every copy of the tokens — a staging relay that rotates a single-use
   refresh token kills the prod account at its next rotation. Prefer testing
   with a fresh staging-local login (rule 3) over syncing a prod credential.
5. **Never edit prod's `config.json` as part of a test.** Staging gets its own
   hand-written minimal config (below). If a change requires editing
   configuration to test, that edit happens in the staging config, and the
   prod equivalent is applied only through the documented promotion path
   (§4), as a deliberate, announced step.
6. **Secrets never travel through the test harness.** Staging client keys and
   staging provider secrets live in staging's own vault via the normal flows
   (`mr account add --secret-stdin`, `mr key create --print` against the
   staging config dir). No secret in a shell command line, a log file, the
   repo, or this document. The staging vault.key is disposable; prod's is not.
7. **Cost is a staging concern too.** Upstream calls from staging can bill.
   Keep probes few and `max_tokens` small; `GET /v1/models` is the free first
   check; a capture proxy (§32) makes most protocol work free.
8. **Kill staging when done.** The instance is two PIDs and a temp directory.
   After the work: `kill` the staging PIDs (never `pkill` by name — prod
   processes carry the same binary names), then optionally remove
   `/tmp/opencode/mr-test`. Nothing in staging is worth keeping; anything
   learned belongs in a doc or a commit.

## 3. The staging recipe (copy-paste)

The full sequence for standing up an isolated instance. The release-path
binaries are used when testing a *shipped* build; `target/debug` when testing
a *working-tree* build — say which in the handoff.

```bash
# 0. Working tree builds cleanly first (never test a build that failed).
cargo build -p manarouter-relay -p manarouter-conductor -p mr-cli

# 1. Fresh staging directories.
mkdir -p /tmp/opencode/mr-test/config /tmp/opencode/mr-test/state

# 2. Minimal staging config — relay 20903, panel 20913. Not a copy of prod's.
cat > /tmp/opencode/mr-test/config/config.json <<'EOF'
{
  "format_version": 1,
  "relay": { "host": "127.0.0.1", "port": 20903, "reuse_port": true, "backlog": 1024 },
  "control": { "host": "127.0.0.1", "port": 20913 }
}
EOF

# 3. Start both processes with the isolation env vars spelled inline.
env MANAROUTER_CONFIG_DIR=/tmp/opencode/mr-test/config \
    MANAROUTER_STATE_DIR=/tmp/opencode/mr-test/state \
    target/debug/manarouter-relay --port 20903 > /tmp/opencode/mr-test/relay.log 2>&1 &
env MANAROUTER_CONFIG_DIR=/tmp/opencode/mr-test/config \
    MANAROUTER_STATE_DIR=/tmp/opencode/mr-test/state \
    target/debug/manarouter-conductor > /tmp/opencode/mr-test/conductor.log 2>&1 &
sleep 3

# 4. Verify — the free checks. 200 on both proves staging, not prod: prod
#    answers on 20900/20901, never on 20903/20913.
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:20903/v1/models
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:20913/

# 5. A staging client key, when a request needs one. The env vars select the
#    staging instance; the key exists only there.
env MANAROUTER_CONFIG_DIR=/tmp/opencode/mr-test/config \
    MANAROUTER_STATE_DIR=/tmp/opencode/mr-test/state \
    target/debug/mr key create --label staging --print
```

Shell-history note: the key's plaintext lands in history via `--print` exactly
once, on the operator's own machine, for the staging instance only. The
prod-side discipline (never echo a client key into chat or a file in the repo)
still applies.

### Verifying you are on staging (the 30-second self-check)

Before any write-shaped action against a running instance, confirm which one
you are talking to:

```bash
# Staging's panel answers on 20913 with an empty provider list on a fresh
# instance. Prod's panel is on 20901 and answers only from its own host:100.x
# bind. If 20913 answers, you are on staging. If it does not, staging is down
# — find out why; do not fall back to 20901.
curl -s http://127.0.0.1:20913/api/config | head -c 200
```

And before killing anything, confirm ownership:

```bash
# Both PIDs must carry the staging env or be children of this shell. Compare
# against prod's PIDs from systemctl --user status first.
ps -o pid,cmd -p <relay_pid> <conductor_pid>
cat /proc/<pid>/environ | tr '\0' '\n' | grep MANAROUTER_CONFIG_DIR
```

## 4. Promotion: how a change reaches prod

Staging proves the build; **promotion is a separate, deliberate act**, never a
side effect of testing. The gate is a green checklist, and the act is either
the documented deploy (copy release binaries + `systemctl --user restart`) or
— for the common case here — the operator doing it themselves. The agent's
job ends at a verified build and a written summary.

### The gate (all of these, in order)

1. **Narrow tests pass:** the crates touched, e.g.
   `cargo test -p mr-core freebuff` for the OAuth platform work.
2. **Broad checks pass:** `cargo fmt --all -- --check`,
   `cargo clippy --workspace --all-targets -- -D warnings`,
   `scripts/check-secrets.sh`, `cargo test` (workspace), and the panel suite
   (`node --test panel/test/`). Record the versions/counts in the summary.
3. **Staging evidence, not assertion:** the change was exercised against a
   running staging instance (free checks at minimum; a real login only with
   consent per rule 3), and the summary says exactly what was observed —
   e.g. "`GET /api/oauth` on 20913 lists `freebuff` with flows device" —
   not "should work".
4. **No prod mutation during the work.** The summary states it: prod's config,
   vault, store, and processes were untouched, and how that was ensured (env
   isolation, port separation, no signals to prod PIDs).
5. **The working tree is committed or stashable.** Promotion is built from a
   commit, never from a dirty tree that a later edit could change under you.

### The act

For a binary-only change (no config migration needed), the documented path is
§32's deploy: build release, copy the two binaries to `~/.local/bin/`, and
`systemctl --user restart manarouter-relay manarouter-conductor`. That
restart is a **prod action** — in this working arrangement the agent does not
perform it. The agent's promotion responsibility is:

- a clean tree,
- a green gate,
- and a summary whose last line tells the operator exactly what to run,
  verbatim, including the restart command.

The operator runs it. After the restart, the free checks against prod
(`GET /v1/models` on 20900, panel on 20901) confirm the new build came up —
and a failure there is a prod incident, which is why the gate, not the
restart, is where the agent's work is verified.

### Config changes reaching prod

A catalogue or panel change (like the Freebuff catalogue entry) ships inside
the binary; no config edit is needed. If a change ever *does* require editing
prod's `config.json`, the edit is prepared as a file the operator reviews and
applies via the panel (or `mr config` when it exists), never edited in place
by the agent while prod is running.

## 5. What breaks each rule (the incident each rule prevents)

| If you… | the failure looks like | which rule |
|---|---|---|
| `systemctl --user restart manarouter-relay` mid-test | prod drops in-flight requests; OAuth refreshes race | 1 |
| `mr serve` without test env vars | binds/conflicts prod's 20900/20901, or worse, loads prod config into a build under test | 1, 5 |
| Copy staging's `vault.enc` back | staging secrets enter prod; any corruption is now in prod | 2 |
| Test a sign-in "just to see" | a real upstream session, consumed quota, a locked session slot | 3 |
| Sync a credential, then let staging refresh it | prod's single-use refresh grant consumed; prod account dies at next rotation | 4 |
| Edit prod config "temporarily" | prod runs a test value after the test ends | 5 |
| Export `MANAROUTER_CONFIG_DIR` once, run 20 commands | the 21st command silently targets the wrong instance | §1 trap, §3 self-check |
| Leave staging running | a future session kills the wrong PID pair, or the stale staging panel answers a later probe meant for prod | 8 |

## 6. Summarising a staging session

A staging handoff ends with the answers to six questions, verifiable from the
transcript:

1. What was the change?
2. What ran in staging (commands + observed output, not intentions)?
3. What did **not** run (logins not performed, prod paths not touched)?
4. What is still running? (Nothing, after rule 8; name the PIDs otherwise.)
5. What is the promotion command, verbatim, for the operator?
6. What did not get verified, and what would verify it?

Questions 3 and 6 are the ones that keep this honest: staging is for proving
things, and the un-proven remainder must be named, not implied.
