import { parseConfig, patchConfig, renderValidation } from './config-editor.js';
import { api } from './api.js';
import { h, chip, field, formActions, toggle, errorBlock, applyFieldErrors, clearFieldErrors } from './dom.js';
import {
  describePortChange, moveStep, probePathListProblem, probePathProblem,
  QUOTA_PROBE_CHAT_PATH, QUOTA_PROBE_DEFAULT_PATHS,
} from './format.js';

function plainObject(value) {
  return value && typeof value === 'object' && !Array.isArray(value) ? value : {};
}

export async function renderSettings(mount, ctx) {
  const portsCard = h('div', { class: 'card wide' }, h('h2', {}, 'Listen ports'));
  const latencyCard = h('div', { class: 'card' }, h('h2', {}, 'Relay connection pool'));
  const accessCard = h('div', { class: 'card' }, h('h2', {}, 'Client-key access'));
  const diagnosticsCard = h('div', { class: 'card' }, h('h2', {}, 'Relay diagnostics'));
  const quotaDisplayCard = h('div', { class: 'card wide' }, h('h2', {}, 'Quota display'));
  const quotaProbeCard = h('div', { class: 'card wide' }, h('h2', {}, 'Quota probing'));
  const pricingCard = h('div', { class: 'card wide' }, h('h2', {}, 'Pricing data'));
  const passwordCard = h('div', { class: 'card' }, h('h2', {}, 'Panel password'));
  const updatesCard = h('div', { class: 'card wide' }, h('h2', {}, 'Updates'));
  const rawCard = h('div', { class: 'card wide' }, h('h2', {}, 'Raw configuration'));

  const sections = [
    { id: 'settings-access', label: 'Network & access', cards: [portsCard, accessCard, passwordCard] },
    { id: 'settings-relay', label: 'Relay', cards: [latencyCard, diagnosticsCard, pricingCard] },
    { id: 'settings-quota', label: 'Quota', cards: [quotaDisplayCard, quotaProbeCard] },
    { id: 'settings-system', label: 'System', cards: [updatesCard, rawCard] },
  ];

  const nav = h('nav', { class: 'settings-nav', 'aria-label': 'Settings sections' },
    ...sections.map(({ id, label }) => h('button', {
      class: 'btn',
      type: 'button',
      onclick: () => document.getElementById(id)?.scrollIntoView({ behavior: 'smooth', block: 'start' }),
    }, label)));

  mount.replaceChildren(
    nav,
    ...sections.map(({ id, label, cards }) => h('section', { class: 'settings-section', id },
      h('h2', { class: 'settings-section-title' }, label),
      h('div', { class: 'settings-grid' }, ...cards))),
  );

  const rawConfig = api.getRaw('/api/config/raw');
  const initialConfig = rawConfig.then(parseConfig);
  const configCard = (card, title, render) => initialConfig.then(render, (err) => {
    card.replaceChildren(h('h2', {}, title), errorBlock(err));
  });

  await Promise.all([
    renderPorts(),
    renderPassword(),
    renderLatency(rawConfig, initialConfig),
    renderPricing(),
    renderUpdates(),
    configCard(accessCard, 'Client-key access', renderAccess),
    configCard(diagnosticsCard, 'Relay diagnostics', renderDiagnostics),
    configCard(quotaDisplayCard, 'Quota display', renderQuotaDisplay),
    configCard(quotaProbeCard, 'Quota probing', renderQuotaProbe),
  ]);
  renderRaw();

  async function renderPorts() {
    portsCard.append('loading…');
    let ports;
    try {
      ports = await api.get('/api/ports');
      ctx.state.ports = ports;
    } catch (err) {
      portsCard.replaceChildren(h('h2', {}, 'Listen ports'), errorBlock(err));
      return;
    }

    const relay = ports.relay ?? {};
    const control = ports.control ?? {};
    const relayHost = h('input', { class: 'input mono', type: 'text', value: relay.host ?? '', 'data-field': 'relay_host', 'aria-label': 'Relay host' });
    const relayPort = h('input', { class: 'input mono', type: 'number', value: relay.port ?? '', 'data-field': 'relay_port', 'aria-label': 'Relay port' });
    const ctrlHost = h('input', { class: 'input mono', type: 'text', value: control.host ?? '', 'data-field': 'control_host', 'aria-label': 'Control host' });
    const ctrlPort = h('input', { class: 'input mono', type: 'number', value: control.port ?? '', 'data-field': 'control_port', 'aria-label': 'Control port' });

    const preview = h('div');
    const saveBtn = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save ports');
    const restartBtn = h('button', { class: 'btn', type: 'button' }, 'Restart panel');
    const pendingChip = chip('pending restart', 'chip-amber', 'Saved changes are not live yet');

    function dirty() {
      return (relayHost.value !== (relay.host ?? ''))
        || (Number(relayPort.value) !== Number(relay.port ?? NaN))
        || (ctrlHost.value !== (control.host ?? ''))
        || (Number(ctrlPort.value) !== Number(control.port ?? NaN));
    }

    function renderPreview() {
      const isDirty = dirty();
      const changes = isDirty
        ? describePortChange({
            relay: { host: relayHost.value, port: Number(relayPort.value), running_port: relay.running_port },
            control: { host: ctrlHost.value, port: Number(ctrlPort.value), running_port: control.running_port },
          })
        : describePortChange(ports);
      preview.replaceChildren();
      if (changes.length) {
        preview.append(h('ul', { class: 'hint settings-list' }, ...changes.map((c) => h('li', {}, c))));
      } else if (ports.restart_pending) {
        preview.append(h('p', { class: 'hint' }, 'No unsaved edits; a previously saved change is still waiting for the restart.'));
      }
      pendingChip.style.display = isDirty || ports.restart_pending ? '' : 'none';
      saveBtn.disabled = !isDirty;
    }

    for (const el of [relayHost, relayPort, ctrlHost, ctrlPort]) el.addEventListener('input', renderPreview);

    saveBtn.addEventListener('click', async () => {
      saveBtn.disabled = true;
      try {
        await api.put('/api/ports', {
          relay: { host: relayHost.value.trim(), port: Number(relayPort.value) },
          control: { host: ctrlHost.value.trim(), port: Number(ctrlPort.value) },
        });
        ctx.toast.warning('Port change saved. It applies on the next restart — the relay is still listening on the old port.', null);
        await ctx.refreshPorts();
        await renderPorts();
      } catch (err) {
        applyFieldErrors(portsCard, err);
        if (!err.details?.length) ctx.toast.error('Could not save the ports', err);
        saveBtn.disabled = false;
      }
    });

    restartBtn.addEventListener('click', () => ctx.restartFlow());

    portsCard.replaceChildren(
      h('h2', {}, 'Listen ports'),
      h('p', { class: 'hint settings-lede' }, 'Port and host edits apply when the affected service restarts.'),
      h('div', { class: 'grid-2' },
        h('fieldset', { class: 'plain' },
          h('legend', {}, 'Relay (data plane)'),
          field('Host', relayHost),
          field('Port', relayPort, { hint: `currently running on ${relay.running_port ?? '—'}` })),
        h('fieldset', { class: 'plain' },
          h('legend', {}, 'Control plane (panel + API)'),
          field('Host', ctrlHost),
          field('Port', ctrlPort, { hint: `currently running on ${control.running_port ?? '—'} — this panel moves with it` }))),
      pendingChip,
      preview,
      formActions(restartBtn, saveBtn),
    );
    renderPreview();
  }

  async function renderPassword() {
    let passwordSet = true;
    try {
      const health = ctx.state.health ?? await api.get('/api/health');
      passwordSet = Boolean(health.password_set);
    } catch {}

    const current = h('input', { class: 'input', type: 'password', autocomplete: 'current-password', 'data-field': 'current' });
    const next = h('input', { class: 'input', type: 'password', autocomplete: 'new-password', 'data-field': 'new' });
    const confirmIn = h('input', { class: 'input', type: 'password', autocomplete: 'new-password', 'data-field': 'confirm' });
    const save = h('button', { class: 'btn btn-primary', type: 'submit' }, passwordSet ? 'Change password' : 'Set password');

    const form = h('form', { novalidate: true },
      h('p', { class: 'hint settings-lede' },
        passwordSet
          ? 'The password is stored as an Argon2id hash; the panel never sees the plaintext again.'
          : 'No password is set. The control plane is reachable without one from allowed hosts — setting one is recommended.'),
      passwordSet ? field('Current password', current) : null,
      h('div', { class: 'grid-fields' },
        field('New password', next),
        field('Repeat new password', confirmIn)),
      formActions(save));

    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      clearFieldErrors(form);
      if (next.value !== confirmIn.value) {
        applyFieldErrors(form, { message: 'The two new passwords do not match.', details: [] });
        return;
      }
      save.disabled = true;
      try {
        const body = passwordSet ? { current: current.value, new: next.value } : { new: next.value };
        await api.post('/api/password', body);
        ctx.toast.success('Password updated.');
        current.value = next.value = confirmIn.value = '';
        if (ctx.state.session) ctx.state.session.password_required = true;
        if (!passwordSet) {
          if (ctx.state.health) ctx.state.health.password_set = true;
          await renderPassword();
          return;
        }
      } catch (err) {
        applyFieldErrors(form, err);
        if (!err.details?.length) ctx.toast.error('Could not change the password', err);
      }
      save.disabled = false;
    });

    passwordCard.replaceChildren(h('h2', {}, 'Panel password'), form);
  }

  async function renderLatency(rawConfigPromise, initialConfigPromise) {
    latencyCard.append('loading…');
    try {
      await rawConfigPromise;
    } catch (err) {
      latencyCard.replaceChildren(h('h2', {}, 'Relay connection pool'), errorBlock(err));
      return;
    }

    let config;
    try {
      config = await initialConfigPromise;
    } catch (err) {
      latencyCard.replaceChildren(
        h('h2', {}, 'Relay connection pool'),
        h('p', { class: 'hint' }, 'Could not safely read the current configuration. Use the raw configuration editor to inspect it.'),
        errorBlock(err),
      );
      return;
    }

    const latency = plainObject(config.latency);
    const defaults = { pool_idle_secs: 90, pool_max_idle_per_host: 4 };
    const effective = {
      pool_idle_secs: Number.isInteger(latency.pool_idle_secs) && latency.pool_idle_secs >= 0
        ? latency.pool_idle_secs : defaults.pool_idle_secs,
      pool_max_idle_per_host: Number.isInteger(latency.pool_max_idle_per_host) && latency.pool_max_idle_per_host >= 1
        ? latency.pool_max_idle_per_host : defaults.pool_max_idle_per_host,
    };
    const lowResource = effective.pool_idle_secs === 30 && effective.pool_max_idle_per_host === 2;
    const profileToggle = toggle('Low-resource profile (30s idle, 2 connections per host)', {
      checked: lowResource,
      help: 'Use shorter idle connection lifetime and a smaller per-host connection pool to retain fewer sockets.',
    });
    const profile = profileToggle.input;
    const advanced = h('details', { class: 'settings-advanced' });
    const idleSecs = h('input', { class: 'input mono', type: 'number', min: '0', max: '86400', step: '1', value: String(effective.pool_idle_secs), 'aria-label': 'Idle connection lifetime in seconds' });
    const maxIdle = h('input', { class: 'input mono', type: 'number', min: '1', step: '1', value: String(effective.pool_max_idle_per_host), 'aria-label': 'Maximum idle connections per host' });
    const status = h('div');
    const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save pool settings');
    const restart = h('p', { class: 'hint' }, 'Relay restart required: saving updates conductor configuration, but the running relay does not hot-reload these pool settings.');

    const updateProfileFromValues = () => {
      profile.checked = Number(idleSecs.value) === 30 && Number(maxIdle.value) === 2;
    };
    profile.addEventListener('change', () => {
      idleSecs.value = String(profile.checked ? 30 : defaults.pool_idle_secs);
      maxIdle.value = String(profile.checked ? 2 : defaults.pool_max_idle_per_host);
    });
    idleSecs.addEventListener('input', updateProfileFromValues);
    maxIdle.addEventListener('input', updateProfileFromValues);
    advanced.open = !lowResource;

    save.addEventListener('click', async () => {
      clearFieldErrors(latencyCard);
      status.replaceChildren();
      const idleValue = Number(idleSecs.value);
      const maxValue = Number(maxIdle.value);
      if (!Number.isInteger(idleValue) || idleValue < 0 || idleValue > 86400) {
        applyFieldErrors(latencyCard, { message: 'Idle connection lifetime must be an integer from 0 to 86400 seconds.', details: [] });
        return;
      }
      if (!Number.isInteger(maxValue) || maxValue < 1) {
        applyFieldErrors(latencyCard, { message: 'Maximum idle connections per host must be an integer of at least 1.', details: [] });
        return;
      }
      save.disabled = true;
      try {
        await patchConfig((latest) => {
          latest.latency = { ...plainObject(latest.latency), pool_idle_secs: idleValue, pool_max_idle_per_host: maxValue };
        });
        status.replaceChildren(chip('Saved · relay restart required', 'chip-amber'), restart);
        ctx.toast.warning('Pool settings saved. Restart the relay for them to take effect.', null);
      } catch (err) {
        applyFieldErrors(latencyCard, err);
        if (!err.details?.length) status.replaceChildren(errorBlock(err));
      }
      save.disabled = false;
    });

    advanced.append(
      h('summary', {}, 'Advanced controls'),
      field('Idle connection lifetime (seconds)', idleSecs, { hint: '0–86400; shorter lifetimes release idle sockets sooner.' }),
      field('Maximum idle connections per host', maxIdle, { hint: 'At least 1; lower values reduce retained sockets across provider hosts.' }),
    );
    latencyCard.replaceChildren(
      h('h2', {}, 'Relay connection pool'),
      h('p', { class: 'hint' }, `Effective settings: ${effective.pool_idle_secs}s idle lifetime · ${effective.pool_max_idle_per_host} idle connection(s) per host. These values are read from the effective configuration, using defaults only when fields are absent or invalid.`),
      profileToggle.row,
      advanced,
      restart,
      h('div', { class: 'settings-actions' }, save),
      status,
    );
  }

  function renderAccess(config) {
    const noKey = toggle('Allow requests without a client key', {
      checked: config.no_key_required === true,
      help: 'When enabled, callers may use this relay without a client key. This can spend your upstream provider quota.',
    });
    const allowRemote = toggle('Allow keyless access on a remote relay bind', {
      checked: config.allow_remote_without_key === true,
      help: 'Explicitly permits an unauthenticated relay on a non-loopback address. Anyone who can reach it may use your provider accounts and incur charges.',
    });
    const warning = h('p', { class: 'hint' }, 'Remote exposure warning: do not enable remote keyless access on a network you do not fully trust. A remote open relay can let other people consume your provider quota or spend your money. Keep both switches off unless this exposure is deliberate.');
    const status = h('div');
    const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save access settings');
    save.addEventListener('click', async () => {
      let previous = null;
      save.disabled = true;
      try {
        await patchConfig((latest) => {
          previous = { noKey: latest.no_key_required, remote: latest.allow_remote_without_key };
          latest.no_key_required = noKey.input.checked;
          latest.allow_remote_without_key = allowRemote.input.checked;
        });
        await renderValidation(status);
        ctx.toast.success('Client-key access settings saved.');
      } catch (err) {
        if (previous) {
          noKey.input.checked = previous.noKey === true;
          allowRemote.input.checked = previous.remote === true;
        }
        status.replaceChildren(errorBlock(err));
      } finally {
        save.disabled = false;
      }
    });
    accessCard.replaceChildren(
      h('h2', {}, 'Client-key access'),
      h('p', { class: 'hint' }, 'Control whether the relay accepts requests with no client key. These are relay authentication settings, not upstream provider credentials.'),
      noKey.row, allowRemote.row, warning,
      formActions(save), status,
    );
  }

  function renderDiagnostics(config) {
    const debugLog = toggle('Log all messages for debugging (debugLogMessages)', {
      checked: config.debugLogMessages === true,
      help: 'Off by default: when enabled, every admitted request payload is written to the relay journal with a timestamp, truncated to 4 KiB. Request bodies may contain private user content — enable only while debugging.',
    });
    const rlr = plainObject(config.rateLimitRetry);
    const holdMs = h('input', {
      class: 'input mono', type: 'number', min: '0', max: '86400000', step: '1000',
      value: String(Number.isInteger(rlr.max_total_hold_ms) && rlr.max_total_hold_ms >= 0 ? rlr.max_total_hold_ms : 120000),
      'aria-label': 'Silent rate-limit hold ceiling in milliseconds',
    });
    const status = h('div');
    const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save diagnostics settings');

    save.addEventListener('click', async () => {
      clearFieldErrors(diagnosticsCard);
      status.replaceChildren();
      const holdValue = Number(holdMs.value);
      if (!Number.isInteger(holdValue) || holdValue < 0 || holdValue > 86400000) {
        applyFieldErrors(diagnosticsCard, { message: 'Hold ceiling must be an integer from 0 to 86400000 milliseconds.', details: [] });
        return;
      }
      save.disabled = true;
      try {
        await patchConfig((latest) => {
          latest.debugLogMessages = debugLog.input.checked;
          latest.rateLimitRetry = { ...plainObject(latest.rateLimitRetry), max_total_hold_ms: holdValue };
        });
        status.replaceChildren(chip('Saved', 'chip-green'));
        ctx.toast.success('Relay diagnostics settings saved.');
      } catch (err) {
        applyFieldErrors(diagnosticsCard, err);
        if (!err.details?.length) status.replaceChildren(errorBlock(err));
      }
      save.disabled = false;
    });

    diagnosticsCard.replaceChildren(
      h('h2', {}, 'Relay diagnostics'),
      h('p', { class: 'hint' },
        'Debug logging and the rate-limit hold ceiling. RESOURCE_EXHAUSTED refusals always fail over to the next account and then the next combo step (reset-aware priority); this ceiling only bounds how long a plain throttle may be held silently before it is surfaced.'),
      debugLog.row,
      field('Silent rate-limit hold ceiling (ms)', holdMs, {
        hint: '0–86400000. A throttled request waits out its stated holdoff (Retry-After or reset) and retries until served, or until this ceiling is reached and it fails over or returns the refusal.',
      }),
      formActions(save), status,
    );
  }

  function renderQuotaDisplay(config) {
    const display = plainObject(config.quota?.display);
    const mode = h('select', { class: 'input', 'aria-label': 'Quota display mode' },
      h('option', { value: 'chunks', selected: (display.mode ?? 'chunks') === 'chunks' }, 'Chunks'),
      h('option', { value: 'percentage', selected: display.mode === 'percentage' }, 'Percentage'));
    const chunks = h('input', {
      class: 'input mono', type: 'number', min: '1', max: '200', step: '1',
      value: String(Number.isInteger(display.chunks) ? display.chunks : 20),
      'aria-label': 'Global quota chunk count',
    });
    const refreshOnLoad = toggle('Refresh quota when opening the Quota view', {
      checked: display.reset_on_load === true,
      help: 'When enabled, opening the Quota view refreshes every account from provider endpoints. This can make provider requests and hit rate limits; it does not run inference.',
    });
    const status = h('div');
    const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save quota display');
    save.addEventListener('click', async () => {
      const count = Number(chunks.value);
      if (!Number.isInteger(count) || count < 1 || count > 200) {
        status.replaceChildren(h('div', { class: 'form-errors', role: 'alert' }, 'Global chunk count must be an integer from 1 to 200.'));
        return;
      }
      save.disabled = true;
      try {
        await patchConfig((latest) => {
          const quota = plainObject(latest.quota);
          quota.display = { ...plainObject(quota.display), mode: mode.value, chunks: count, reset_on_load: refreshOnLoad.input.checked };
          latest.quota = quota;
        });
        await renderValidation(status);
        ctx.toast.success('Quota display settings saved.');
      } catch (err) {
        status.replaceChildren(errorBlock(err));
      } finally {
        save.disabled = false;
      }
    });
    quotaDisplayCard.replaceChildren(
      h('h2', {}, 'Quota display'),
      h('p', { class: 'hint' }, 'Choose how remaining quota is rendered. Chunk count is global across accounts and applies in chunks mode.'),
      field('Display mode', mode, { help: 'Chunks display approximate blocks of remaining allowance; percentage displays a percentage where the provider supplies enough information.' }),
      field('Global chunk count', chunks, { hint: '1–200 chunks per full allowance.' }),
      refreshOnLoad.row,
      formActions(save), status,
    );
  }

  function renderQuotaProbe(config) {
    const section = plainObject(config.quotaProbe);
    const inherited = !Array.isArray(section.paths);
    const paths = (inherited ? QUOTA_PROBE_DEFAULT_PATHS : section.paths).map((path) => String(path));

    const walk = toggle('Walk the candidate list', {
      checked: section.enabled !== false,
      help: 'When this is off, an account whose provider has no dedicated quota reader and which declares no quota endpoint is left off the Quota view: nothing is requested from it and no allowance is shown. That is exactly the behaviour from before this section existed.',
    });
    const chatProbe = toggle(`Also try a one-token POST to ${QUOTA_PROBE_CHAT_PATH}`, {
      checked: section.chat_completion_probe !== false && section.chatCompletionProbe !== false,
      help: 'Tried only after every path above has answered nothing. It sends one short request and reads the rate-limit headers from the reply. That consumes a little of the account\'s allowance and is billed even when the reply carries no recognizable headers.',
    });
    const model = h('input', {
      class: 'input mono', type: 'text', placeholder: 'the model this account uses',
      value: typeof section.model === 'string' ? section.model : '',
    });
    const list = h('div');
    const status = h('div');
    let inputs = [];

    function syncPaths() {
      inputs.forEach((input, index) => { if (index < paths.length) paths[index] = input.value; });
    }

    function checkInput(input, problem) {
      const bad = probePathProblem(input.value);
      problem.textContent = bad ? `This candidate ${bad}.` : '';
      if (bad) input.setAttribute('aria-invalid', 'true');
      else input.removeAttribute('aria-invalid');
    }

    function reorder(from, to) {
      const next = moveStep(paths, from, to);
      paths.splice(0, paths.length, ...next);
      drawPaths();
    }

    function drawPaths() {
      inputs = [];
      list.replaceChildren();
      if (!paths.length) {
        list.append(h('p', { class: 'hint' }, 'No candidates: no account is probed by this list. Add a path, or switch the walk off above if that is what you mean to say.'));
        return;
      }
      paths.forEach((path, index) => {
        const input = h('input', {
          class: 'input mono', type: 'text', value: path, placeholder: '/v1/balance',
          'aria-label': `Candidate ${index + 1} path`,
        });
        const problem = h('p', { class: 'hint', id: `probe-path-problem-${index}` });
        input.setAttribute('aria-describedby', problem.id);
        input.addEventListener('input', () => checkInput(input, problem));
        checkInput(input, problem);

        const up = h('button', {
          class: 'btn btn-sm', type: 'button', title: 'Move earlier', disabled: index === 0,
          'aria-label': `Move candidate ${index + 1} earlier`,
          onclick: () => { syncPaths(); reorder(index, index - 1); },
        }, '\u2191');
        const down = h('button', {
          class: 'btn btn-sm', type: 'button', title: 'Move later', disabled: index === paths.length - 1,
          'aria-label': `Move candidate ${index + 1} later`,
          onclick: () => { syncPaths(); reorder(index, index + 1); },
        }, '\u2193');
        const remove = h('button', {
          class: 'btn btn-sm', type: 'button',
          'aria-label': `Remove candidate ${index + 1}`,
          onclick: () => { syncPaths(); paths.splice(index, 1); drawPaths(); },
        }, 'Remove');

        inputs.push(input);
        list.append(h('div', { class: 'settings-path' },
          h('div', { class: 'settings-path-row' },
            h('span', { class: 'hint mono settings-path-n' }, String(index + 1)),
            input, up, down, remove),
          problem));
      });
    }
    drawPaths();

    const addPath = h('button', {
      class: 'btn', type: 'button',
      onclick: () => { syncPaths(); paths.push(''); drawPaths(); },
    }, 'Add candidate');
    const resetPaths = h('button', {
      class: 'btn', type: 'button',
      onclick: () => { syncPaths(); paths.splice(0, paths.length, ...QUOTA_PROBE_DEFAULT_PATHS); drawPaths(); },
    }, 'Reset to the built-in list');

    const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save quota probing');
    save.addEventListener('click', async () => {
      syncPaths();
      const problem = probePathListProblem(paths);
      if (problem) {
        status.replaceChildren(h('div', { class: 'form-errors', role: 'alert' },
          h('strong', {}, `Candidate ${problem.index + 1} cannot be probed:`),
          h('p', {}, `it ${problem.problem}.`)));
        return;
      }
      save.disabled = true;
      try {
        await patchConfig((latest) => {
          const next = {
            ...plainObject(latest.quotaProbe),
            enabled: walk.input.checked,
            paths: [...paths],
            chat_completion_probe: chatProbe.input.checked,
          };
          const named = model.value.trim();
          if (named) next.model = named;
          else delete next.model;
          latest.quotaProbe = next;
        });
        await renderValidation(status);
        ctx.toast.success('Quota probing saved. Refresh an account on the Quota view to try the new list.');
      } catch (err) {
        status.replaceChildren(errorBlock(err));
      } finally {
        save.disabled = false;
      }
    });

    quotaProbeCard.replaceChildren(
      h('h2', {}, 'Quota probing'),
      h('p', { class: 'hint settings-lede' },
        'Some providers report no allowance through an endpoint this router knows. For those, the router walks the candidate paths below against the account\'s own base URL, in order, and reads the first candidate that answers. Every request is made as that account, so it can count against the account\'s rate limit; a refresh from the Quota view is what runs the walk, and the page then names the candidate that answered. A single account can override this list in the configuration file, under its own quotaProbe key.'),
      walk.row,
      h('p', { class: 'hint settings-subhead' }, 'Candidates, in the order they are tried:'),
      list,
      h('p', { class: 'hint' }, inherited
        ? 'This deployment names no candidate list, so the router is walking the built-in candidates shown here. Saving writes this list into the configuration file explicitly.'
        : 'Each candidate is a path on the provider\'s own base URL: an account\'s credential is never sent to another host, so a full URL is refused rather than fetched.'),
      formActions(addPath, resetPaths),
      chatProbe.row,
      field('Model the one-token probe names', model, { hint: 'The router does not guess a model id. Leave this empty to skip the POST candidate even while it is enabled above.' }),
      formActions(save),
      status,
    );
  }

  async function renderPricing() {
    const status = h('p', { class: 'hint', role: 'status' });
    const sync = h('button', { class: 'btn', type: 'button' }, 'Sync bundled prices');
    sync.addEventListener('click', async () => {
      sync.disabled = true;
      status.textContent = 'Applying bundled price metadata…';
      try {
        const result = await api.post('/api/pricing/sync', {});
        const changed = Number(result?.updated ?? 0);
        status.textContent = `Bundled price metadata synced; ${changed} configured model(s) updated. Manual prices are preserved.`;
        ctx.toast.success('Bundled pricing metadata synced.');
      } catch (err) {
        status.textContent = `Pricing sync failed: ${err.message}`;
      } finally {
        sync.disabled = false;
      }
    });
    pricingCard.replaceChildren(
      h('h2', {}, 'Pricing data'),
      h('p', { class: 'hint' }, 'Sync model price metadata from the bundled LiteLLM-derived table. This does not contact providers or estimate request costs; missing prices are unknown, not free.'),
      sync,
      status,
    );
  }

  function renderRaw() {
    const ta = h('textarea', {
      class: 'input settings-raw', rows: '18', spellcheck: 'false',
      'aria-label': 'Raw configuration file contents',
    });
    const result = h('div');
    const loadBtn = h('button', { class: 'btn', type: 'button' }, 'Reload');
    const validateBtn = h('button', { class: 'btn', type: 'button' }, 'Validate');
    const saveBtn = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save configuration');

    async function loadRaw() {
      ta.value = 'loading…';
      try {
        ta.value = await api.getRaw('/api/config/raw');
      } catch (err) {
        ta.value = '';
        result.replaceChildren(errorBlock(err));
      }
    }
    loadBtn.addEventListener('click', loadRaw);

    validateBtn.addEventListener('click', async () => {
      validateBtn.disabled = true;
      result.replaceChildren(h('p', { class: 'hint' }, 'Validating…'));
      try {
        await renderValidation(result, { showReadOnly: true });
      } catch (err) {
        result.replaceChildren(errorBlock(err));
      } finally {
        validateBtn.disabled = false;
      }
    });

    saveBtn.addEventListener('click', async () => {
      const ok = await ctx.confirm({
        title: 'Overwrite the configuration file?',
        message: 'The file is the single source of truth — this save writes exactly what is in the editor, and the routing snapshot is recompiled.',
        confirmLabel: 'Save configuration',
        danger: false,
      });
      if (!ok) return;
      saveBtn.disabled = true;
      try {
        await api.putRaw('/api/config/raw', ta.value);
        ctx.toast.success('Configuration saved.');
        result.replaceChildren();
        await Promise.all([ctx.refreshPorts(), ctx.loadProviders(true), ctx.refreshHealth()]).catch(() => {});
      } catch (err) {
        result.replaceChildren(errorBlock(err));
        ctx.toast.error('Save failed', err);
      } finally {
        saveBtn.disabled = false;
      }
    });

    let loaded = false;
    const disclosure = h('details', { class: 'settings-advanced' },
      h('summary', {}, 'Edit raw configuration JSON'),
      h('p', { class: 'hint settings-lede' },
        'The whole config file, exactly as on disk (secrets omitted by the API). Structured views elsewhere in the panel edit the same file.'),
      ta,
      formActions(loadBtn, validateBtn, saveBtn),
      result,
    );
    disclosure.addEventListener('toggle', () => {
      if (disclosure.open && !loaded) {
        loaded = true;
        void loadRaw();
      }
    });

    rawCard.replaceChildren(
      h('h2', {}, 'Raw configuration'),
      h('p', { class: 'hint settings-lede' },
        'Inspect, validate, or directly edit config.json when a structured form does not cover a field.'),
      disclosure,
    );
  }

  async function renderUpdates() {
    let st;
    try {
      st = await api.get('/api/updates/status');
    } catch (err) {
      updatesCard.replaceChildren(h('h2', {}, 'Updates'), errorBlock(err));
      return;
    }
    const toggleCtl = toggle('Check for updates automatically', {
      checked: st.enabled !== false,
      hint: 'Opt out at any time. When enabled, an Update button appears in the top bar only when a newer release is published.',
      onChange: async (e) => {
        const next = e.currentTarget.checked;
        try {
          await api.put('/api/updates/config', { enabled: next });
          ctx.toast.success(next ? 'Update checks enabled.' : 'Update checks disabled.');
          await renderUpdates();
        } catch (err) {
          ctx.toast.error('Could not save update preference', err);
        }
      },
    });
    const checkBtn = h('button', {
      class: 'btn',
      type: 'button',
      onclick: async () => {
        checkBtn.disabled = true;
        try {
          await api.post('/api/updates/check', {});
          await renderUpdates();
        } catch (err) {
          ctx.toast.error('Update check failed', err);
        } finally {
          checkBtn.disabled = false;
        }
      },
    }, 'Check now');
    const summary = st.update_available && st.latest_version
      ? `Update available: ${st.current_version} → ${st.latest_version}`
      : `Current version: ${st.current_version}${st.latest_version ? ` (latest: ${st.latest_version})` : ''}`;
    updatesCard.replaceChildren(
      h('h2', {}, 'Updates'),
      toggleCtl.row,
      h('div', { class: 'settings-updates-row' },
        h('p', { class: 'hint settings-updates-summary' }, summary),
        checkBtn),
    );
  }
}
