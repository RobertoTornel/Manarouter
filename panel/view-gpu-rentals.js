// view-gpu-rentals.js — rented GPU capacity behind one route.
//
// Inventory: deployments (model + engine chip, endpoint, state, monthly cap bar, per-row
// Deploy/Stop/Restart/Logs/Edit/Delete), accounts (drag-priority rows, fingerprints only)
// and HF tokens. Setup: one dialog — Platform, GPU, Serving engine, Model (drop target +
// probe), Quant, Stream/Batch, Context with the derived max concurrency under it, an
// Advanced disclosure (cache quant, requantize, non-approved-N in red, GPU utilization,
// command preview + override), then the review footer with the monthly cap.
//
// The arithmetic lives in gpu-setup-model.js; this file renders and posts. No innerHTML:
// server strings enter the DOM as text nodes through h(). No command-line instructions.

import { api } from './api.js';
import { h, chip, emptyState, errorBlock } from './dom.js';
import { contentDialog } from './dialog.js';
import { formatCompact } from './format.js';

function pick(obj, ...keys) {
  if (!obj || typeof obj !== 'object') return null;
  for (const k of keys) {
    const v = obj[k];
    if (v !== undefined && v !== null) return v;
  }
  return null;
}

function asString(v) {
  return v === undefined || v === null ? '' : String(v);
}

function asNumber(v) {
  if (typeof v === 'number') return Number.isFinite(v) ? v : null;
  if (typeof v === 'string' && v.trim() !== '') {
    const n = Number(v);
    return Number.isFinite(n) ? n : null;
  }
  return null;
}

function listOf(v) {
  return Array.isArray(v) ? v : [];
}

function objectOf(v) {
  return v && typeof v === 'object' && !Array.isArray(v) ? v : null;
}

function dashes(v) {
  const s = asString(v).trim();
  return s || '—';
}

function httpUrl(value) {
  try {
    const url = new URL(String(value));
    return url.protocol === 'https:' || url.protocol === 'http:' ? url.href : null;
  } catch {
    return null;
  }
}

function dataTable(headers, rows) {
  return h('div', { class: 'table-scroll' },
    h('table', { class: 'tbl' },
      h('thead', null, h('tr', null, headers.map((x) => h('th', { scope: 'col' }, x)))),
      h('tbody', null, rows)));
}

function section(title, ...children) {
  return h('section', { class: 'card gpu-section' }, h('h2', null, title), ...children);
}

function button(label, onClick, opts = {}) {
  const b = h('button', {
    class: opts.className || 'btn',
    type: 'button',
    title: opts.title || null,
    disabled: opts.disabled || null,
  }, label);
  if (onClick) b.addEventListener('click', onClick);
  return b;
}

function mono(value) {
  return h('span', { class: 'mono' }, dashes(value));
}

function hint(text) {
  return h('p', { class: 'hint' }, text);
}

function fieldLabel(text) {
  return h('label', { class: 'field-label' }, text);
}

function gib(bytes) {
  const n = asNumber(bytes);
  return n == null ? null : Math.round((n / 1024 ** 3) * 10) / 10;
}

function gpuVramText(gpu) {
  const n = asNumber(pick(gpu, 'vram_bytes', 'vramBytes'));
  if (n != null) return gib(n) + ' GiB';
  const vg = asNumber(pick(gpu, 'vram_gib', 'vramGib'));
  return vg == null ? '' : vg + ' GiB';
}

function gpuPriceText(gpu) {
  const perHour = asNumber(pick(gpu, 'price_usd_per_hour', 'priceUsdPerHour'));
  if (perHour != null) return '$' + perHour.toFixed(2) + ' / h';
  return '';
}

function usd(v) {
  const n = asNumber(v);
  return n == null ? '—' : '$' + n.toFixed(2);
}

const RED_STATES = ['dead', 'error', 'unhealthy', 'failed', 'down', 'unreachable'];
const AMBER_STATES = ['degraded', 'warning', 'pending', 'starting', 'restarting', 'cooling', 'cooldown'];
const GREEN_STATES = ['healthy', 'ok', 'active', 'up', 'ready', 'running', 'connected'];

function stateChip(word) {
  const v = String(word ?? '').toLowerCase();
  const cls = RED_STATES.includes(v) ? 'chip-red'
    : AMBER_STATES.includes(v) ? 'chip-amber'
    : GREEN_STATES.includes(v) ? 'chip-green'
    : 'chip-neutral';
  return chip(dashes(word), cls);
}

function engineChip(dep) {
  return dep.engineLabel
    ? chip(dep.engineLabel, 'chip-neutral gpu-engine-chip', dep.engine)
    : null;
}

function capBar(spent, cap, label) {
  const measured = asNumber(spent);
  const ceiling = asNumber(cap);
  if (ceiling == null || ceiling <= 0) return null;
  const share = measured != null ? Math.min(1, measured / ceiling) : 0;
  const pct = Math.round(share * 100);
  const cls = share >= 1 ? ' is-over' : share >= 0.8 ? ' is-near' : '';
  const measuredText = measured != null ? usd(measured) : '—';
  const fill = h('div', {
    class: 'gpu-capbar-fill' + cls,
    style: 'width:' + Math.max(2, pct) + '%',
  });
  const track = h('div', {
    class: 'gpu-capbar-track',
    role: 'progressbar',
    'aria-valuemin': '0',
    'aria-valuemax': '100',
    'aria-valuenow': String(pct),
    'aria-label': label || (measuredText + ' of ' + usd(ceiling)),
  }, fill);
  const box = h('div', { class: 'gpu-capbar' }, track);
  box.append(h('span', { class: 'mono gpu-capbar-figures' }, measuredText + ' / ' + usd(ceiling)));
  return box;
}

function outcomeBlock(outcome) {
  if (!outcome) return null;
  const box = h('div', { class: 'gpu-outcome' });
  if (outcome.ok) {
    box.append(h('span', { class: 'chip chip-green' }, 'ok'));
    if (outcome.detail) box.append(h('span', { class: 'hint mono' }, outcome.detail));
    return box;
  }
  box.append(h('span', { class: 'chip chip-red' }, 'failed'));
  box.append(h('span', { class: 'hint' }, outcome.detail || 'The conductor refused the request.'));
  return box;
}

// ---------------------------------------------------------------------------
// Normalisers.
// ---------------------------------------------------------------------------

function normaliseAccount(raw) {
  const a0 = objectOf(raw) ?? {};
  return {
    id: asString(a0.id),
    label: asString(pick(a0, 'label')) || asString(a0.id),
    platform: asString(a0.platform),
    priority: asNumber(a0.priority),
    quotaUsd: asNumber(a0.quota_usd),
    spendUsd: asNumber(a0.usage?.cost_usd),
    usageUnavailable: asString(a0.usage_unavailable).trim() || null,
    credentialFingerprint: asString(a0.credential_fingerprint).trim() || null,
    apiCredentialFingerprint: asString(a0.api_credential_fingerprint).trim() || null,
    hfTokenFingerprint: asString(a0.hf_token_fingerprint).trim() || null,
    raw: a0,
  };
}

function normaliseDeployment(raw) {
  const d = objectOf(raw) ?? {};
  return {
    providerId: asString(pick(d, 'provider_id', 'providerId')),
    label: asString(d.label).trim() || null,
    repo: asString(pick(d, 'model', 'repo')),
    revision: asString(d.revision).trim() || null,
    engine: asString(pick(d, 'engine', 'engine_id')).trim() || null,
    engineLabel: asString(d.engine_label).trim() || asString(pick(d, 'engine', 'engine_id')).trim() || null,
    modelFile: asString(d.model_file).trim() || null,
    gpu: asString(d.gpu),
    gpuCount: Math.max(1, asNumber(d.gpu_count) ?? 1),
    weightQuant: asString(d.weight_quant).trim() || null,
    kvCacheDtype: asString(pick(d, 'kv_cache_dtype')).trim() || null,
    maxModelLen: asNumber(d.max_model_len),
    maxNumSeqs: asNumber(d.max_num_seqs),
    mode: asString(d.mode).trim() || 'streaming',
    monthlyCapUsd: asNumber(d.monthly_cap_usd),
    monthSpendUsd: asNumber(d.month_spend_usd),
    monthWindow: objectOf(d.month_window),
    baseUrl: asString(d.base_url).trim() || null,
    state: asString(d.state).trim() || null,
    comboIds: listOf(d.combo_ids).map(String),
  };
}

function normaliseHfToken(raw) {
  const t = objectOf(raw) ?? {};
  return {
    id: asString(t.id),
    label: asString(pick(t, 'label')) || asString(t.id),
    fingerprint: asString(t.fingerprint).trim() || null,
    note: asString(t.note).trim() || null,
  };
}

async function applyCall(payload) {
  return (await api.post('/api/gpu/apply', payload)) ?? {};
}

function dialogRoot() {
  return document.getElementById('dialogs') ?? document.body;
}

// ---------------------------------------------------------------------------
// Deployments table and per-row lifecycle actions.
// ---------------------------------------------------------------------------

function deploymentRow(view, ctx, dep) {
  const tr = h('tr', { class: 'gpu-dep-row', 'data-provider-id': dep.providerId });
  const modelCell = h('td', null,
    h('div', { class: 'gpu-model-cell' },
      h('span', { class: 'mono' }, dep.repo || '—'),
      dep.revision ? h('span', { class: 'hint' }, '@' + dep.revision) : null),
    engineChip(dep));
  const endpointCell = h('td', { class: 'gpu-endpoint-cell' },
    dep.baseUrl
      ? h('span', { class: 'mono gpu-endpoint', title: dep.baseUrl }, dep.baseUrl)
      : h('span', { class: 'hint' }, '—'));
  const stateCell = h('td', null,
    dep.state ? stateChip(dep.state) : h('span', { class: 'hint' }, '—'));
  const capCell = h('td', null,
    capBar(dep.monthSpendUsd, dep.monthlyCapUsd, 'Monthly spend against the cap')
    || h('span', { class: 'hint' }, 'no cap'));
  const deployBtn = button('Deploy',
    () => lifecycleAction(view, ctx, dep, 'deploy-deployment', 'Deploy'),
    { className: 'btn btn-primary' });
  const stopBtn = button('Stop',
    () => lifecycleAction(view, ctx, dep, 'stop-deployment', 'Stop'));
  const restartBtn = button('Restart',
    () => lifecycleAction(view, ctx, dep, 'restart-deployment', 'Restart'));
  const logsBtn = button('Logs', () => logsFlow(view, ctx, dep));
  const editBtn = button('Edit', () => setupModelDialog(view, ctx, dep));
  const deleteBtn = button('Delete', () => deleteDeploymentFlow(view, ctx, dep), { className: 'btn btn-danger' });
  tr.lifecycleButtons = [deployBtn, stopBtn, restartBtn, editBtn, deleteBtn];
  for (const button of tr.lifecycleButtons) button.disabled = view.pendingLifecycle.has(dep.providerId);
  const actionsCell = h('td', null, h('div', { class: 'gpu-actions' },
    deployBtn, stopBtn, restartBtn, logsBtn, editBtn, deleteBtn));
  const outcome = h('div', { role: 'status' });
  actionsCell.append(outcome);
  const prior = view.lastOutcome && view.lastOutcome[dep.providerId];
  if (prior) {
    outcome.replaceChildren(outcomeBlock(prior));
  }
  tr.append(modelCell, endpointCell, stateCell, capCell, actionsCell);
  tr.outcome = outcome;
  return tr;
}

async function lifecycleAction(view, ctx, dep, action, label) {
  const id = dep.providerId;
  if (view.pendingLifecycle.has(id)) return;
  view.pendingLifecycle.add(id);
  const disable = (disabled) => {
    for (const button of view.rowFor(id)?.lifecycleButtons ?? []) button.disabled = disabled;
  };
  disable(true);
  try {
    try {
      const reply = await applyCall({ action, provider_id: id });
      const state = asString(pick(reply, 'state')).trim();
      view.lastOutcome[id] = { ok: true, detail: state || null };
      ctx.toast.success(`${label} accepted${state ? ` (${state})` : ''}.`);
    } catch (error) {
      view.lastOutcome[id] = { ok: false, detail: errorMessage(error) };
      ctx.toast.error(`${label} failed`, error);
    }
    view.rowFor(id)?.outcome.replaceChildren(outcomeBlock(view.lastOutcome[id]));
    await view.refresh();
  } finally {
    view.pendingLifecycle.delete(id);
    disable(false);
  }
}

function errorMessage(err) {
  return asString(err?.message).trim() || 'The request failed.';
}

async function logsFlow(view, ctx, dep) {
  let result = null;
  let error = null;
  try {
    result = await applyCall({ action: 'deployment-logs', provider_id: dep.providerId });
  } catch (err) {
    error = err;
  }
  let closeRef = null;
  const done = contentDialog(dialogRoot(), 'Logs — ' + (dep.label || dep.providerId), (body, close) => {
    closeRef = close;
    if (error) {
      body.append(errorBlock(error));
    } else if (result) {
      const tail = asString(pick(result, 'output_tail', 'tail', 'logs')).trim();
      if (tail) {
        body.append(h('pre', { class: 'gpu-pre' }, tail));
      } else {
        body.append(h('p', { class: 'hint' }, 'The conductor returned no log lines.'));
      }
    }
    const closeBtn = button('Close', () => close());
    body.append(h('div', { class: 'dialog-actions' }, closeBtn));
  });
  await done;
}

async function deleteDeploymentFlow(view, ctx, dep) {
  const holders = dep.comboIds.filter(Boolean);
  let inCombos = '';
  if (holders.length) {
    inCombos = ' It is a step of ' + holders.length + ' combo' + (holders.length === 1 ? '' : 's')
      + ', which will drop that step.';
  }
  const ok = await (ctx.confirm ? ctx.confirm({
    title: 'Delete deployment \u201C' + (dep.label || dep.providerId) + '\u201D?',
    message: 'The provider and route are removed.' + inCombos
      + ' Any client still asking for this model fails until it is pointed elsewhere.',
    confirmLabel: 'Delete deployment',
    danger: true,
  }) : Promise.resolve(true));
  if (!ok) return;
  try {
    const payload = { action: 'delete-deployment', provider_id: dep.providerId };
    if (holders.length) payload.force = true;
    await applyCall(payload);
    ctx.toast.success('Deployment deleted.');
  } catch (err) {
    ctx.toast.error('Could not delete the deployment', err);
  }
  await view.refresh();
}

// ---------------------------------------------------------------------------
// Accounts: drag-priority rows, fingerprints only, delete via confirm.
// ---------------------------------------------------------------------------

function accountRow(view, ctx, account) {
  const tr = h('tr', { class: 'row-draggable', 'data-account-id': account.id });
  const grip = h('span', { class: 'gpu-drag-grip', title: 'Drag to reorder', 'aria-hidden': 'true' }, '⋮⋮');
  const pri = h('td', { class: 'gpu-priority-cell' }, grip,
    account.priority == null ? h('span', { class: 'hint' }, '—') : mono(String(account.priority)));
  const idCell = h('td', null,
    h('span', { class: 'mono' }, account.id),
    account.label && account.label !== account.id ? h('span', { class: 'hint' }, ' · ' + account.label) : null);
  const credCell = h('td', null, credentialFingerprints(account));
  const quotaCell = h('td', null, accountQuotaCell(account));
  const deleteBtn = button('Delete', () => deleteAccountFlow(view, ctx, account), { className: 'btn btn-danger' });
  const actionsCell = h('td', null, h('div', { class: 'gpu-actions' }, deleteBtn));
  tr.append(pri, idCell, credCell, quotaCell, actionsCell);
  return tr;
}

function credentialFingerprints(account) {
  const cell = h('div', { class: 'gpu-cred-cell' });
  if (account.credentialFingerprint) {
    cell.append(h('div', null, mono(account.credentialFingerprint)));
  } else {
    cell.append(h('span', { class: 'hint' }, 'no credential'));
  }
  if (account.apiCredentialFingerprint) {
    cell.append(h('div', null, h('span', { class: 'hint' }, 'api '), mono(account.apiCredentialFingerprint)));
  }
  if (account.hfTokenFingerprint) {
    cell.append(h('div', null, h('span', { class: 'hint' }, 'hf '), mono(account.hfTokenFingerprint)));
  }
  return cell;
}

function accountQuotaCell(account) {
  const bar = capBar(account.spendUsd, account.quotaUsd, 'Spend against the quota');
  if (bar) return bar;
  const cell = h('div', { class: 'gpu-quota-cell' });
  cell.append(h('span', { class: 'mono' }, account.spendUsd != null ? usd(account.spendUsd) : '—'));
  return cell;
}

async function deleteAccountFlow(view, ctx, account) {
  const ok = await (ctx.confirm ? ctx.confirm({
    title: 'Delete account \u201C' + (account.label || account.id) + '\u201D?',
    message: 'The stored credential goes with it. Deployments that bill through this account stop being payable.',
    confirmLabel: 'Delete account',
    danger: true,
  }) : Promise.resolve(true));
  if (!ok) return;
  try {
    await applyCall({ action: 'delete-account', account: { id: account.id } });
    ctx.toast.success('Account deleted.');
  } catch (err) {
    ctx.toast.error('Could not delete the account', err);
  }
  await view.refresh();
}

function attachPriorityDrag(view, tbody, accounts) {
  let draggedId = null;
  function rowOf(target) {
    return target && typeof target.closest === 'function' ? target.closest('tr[data-account-id]') : null;
  }
  function endDrag() {
    draggedId = null;
    document.body?.classList.remove('gpu-dragging');
    tbody.querySelectorAll('.drag-over, .dragging').forEach((row) => {
      row.classList.remove('drag-over');
      row.classList.remove('dragging');
    });
  }
  tbody.addEventListener('dragstart', (e) => {
    const row = rowOf(e.target);
    if (!row) return;
    draggedId = row.dataset.accountId;
    row.classList.add('dragging');
    document.body?.classList.add('gpu-dragging');
    if (e.dataTransfer) {
      e.dataTransfer.effectAllowed = 'move';
      try { e.dataTransfer.setData('text/plain', draggedId); } catch { /* external only */ }
    }
  });
  tbody.addEventListener('dragend', endDrag);
  tbody.addEventListener('dragover', (e) => {
    if (!draggedId) return;
    const row = rowOf(e.target);
    if (!row || row.dataset.accountId === draggedId) return;
    e.preventDefault();
    tbody.querySelectorAll('tr.drag-over').forEach((other) => {
      if (other !== row) other.classList.remove('drag-over');
    });
    row.classList.add('drag-over');
  });
  tbody.addEventListener('dragleave', (e) => {
    const row = rowOf(e.target);
    if (row) row.classList.remove('drag-over');
  });
  tbody.addEventListener('drop', (e) => {
    const row = rowOf(e.target);
    if (!row || !draggedId || row.dataset.accountId === draggedId) return;
    e.preventDefault();
    const targetId = row.dataset.accountId;
    const order = accounts.map((acc) => String(acc.id));
    const from = order.indexOf(String(draggedId));
    const to = order.indexOf(String(targetId));
    endDrag();
    if (from < 0 || to < 0) return;
    order.splice(to, 0, order.splice(from, 1)[0]);
    view.reorderAccounts(order);
  });
}

// ---------------------------------------------------------------------------
// Colab sign-in. window.open fires before any await, inside the click handler,
// so the browser treats it as a user gesture; the status endpoint is then polled
// every 2 s until it stops saying pending.
// ---------------------------------------------------------------------------

const COLAB_LOGIN_POLL_MS = 2000;
const COLAB_LOGIN_MAX_POLLS = 150;

async function colabSignIn({ quotaProject = '' } = {}) {
  const started = await api.post('/api/gpu/lanes/colab/login',
    quotaProject ? { quota_project: quotaProject } : {});
  const sessionId = asString(started.session_id);
  const url = httpUrl(started.authorization_url);
  if (url) window.open(url, '_blank', 'noopener');
  for (let poll = 0; poll < COLAB_LOGIN_MAX_POLLS; poll += 1) {
    await new Promise((resolve) => setTimeout(resolve, COLAB_LOGIN_POLL_MS));
    const status = await api.get('/api/gpu/lanes/colab/login/status?session_id='
      + encodeURIComponent(sessionId));
    if (asString(status.state) !== 'pending') return status;
  }
  throw new Error('The Colab sign-in did not complete in time. Try again.');
}

async function addAccountFlow(view, ctx) {
  let closeRef = null;
  const done = contentDialog(dialogRoot(), 'Add account', (body, close) => {
    closeRef = close;
    // The platforms the backend's create-account action knows how to serve, plus a free-form
    // entry for anything else (the backend stores unknown slugs as `custom:<slug>`). Kept here
    // rather than derived from /api/gpu/catalog: the catalog names platforms with GPUs; this
    // dialog names platforms with credentials, and the two sets are not the same.
    const PLATFORMS = [
      { id: 'modal', label: 'Modal', credential: 'token-pair' },
      { id: 'kaggle', label: 'Kaggle', credential: 'single-token' },
      { id: 'colab', label: 'Google Colab', credential: 'oauth-grant' },
      { id: 'custom', label: 'Other (custom platform)', credential: 'single-token' },
    ];
    const idInput = h('input', { class: 'input', 'data-field': 'account_id', placeholder: 'account id' });
    const labelInput = h('input', { class: 'input', 'data-field': 'label', placeholder: 'label' });
    const customInput = h('input', {
      class: 'input mono', 'data-field': 'custom_platform',
      placeholder: 'platform slug, e.g. runpod', style: 'display:none',
    });
    const statusBox = h('div', { class: 'gpu-signin-status' });
    const noteBox = h('div', { class: 'gpu-signin-note' });
    // Colab's grant halves (sent as an oauth_grant object). Hidden for every other platform.
    const accessToken = h('input', { class: 'input', type: 'password', 'data-field': 'access_token', placeholder: 'paste a grant by hand (optional)' });
    const refreshToken = h('input', { class: 'input', type: 'password', 'data-field': 'refresh_token', placeholder: 'lets the lane renew it (optional)' });
    // Modal's credential halves, and the single token Kaggle/custom take.
    const tokenId = h('input', { class: 'input mono', type: 'password', 'data-field': 'token_id', placeholder: 'Token ID (wk-…)' });
    const tokenSecret = h('input', { class: 'input mono', type: 'password', 'data-field': 'token_secret', placeholder: 'Token Secret (ws-…)' });
    const singleToken = h('input', { class: 'input mono', type: 'password', 'data-field': 'token', placeholder: 'the platform API token' });
    const workspace = h('input', { class: 'input mono', 'data-field': 'workspace', placeholder: 'workspace, e.g. mana' });
    const platformSel = h('select', { class: 'input', 'data-field': 'platform' },
      ...PLATFORMS.map((p) => h('option', { value: p.id }, p.label)));
    const signInButton = button('Sign in with Google', async () => {
      signInButton.disabled = true;
      statusBox.replaceChildren(h('span', { class: 'hint' }, 'Waiting for the sign-in to finish…'));
      try {
        const result = await colabSignIn({});
        paintResult(result);
      } catch (err) {
        statusBox.replaceChildren(errorBlock(err));
      } finally {
        signInButton.disabled = false;
      }
    }, { className: 'btn btn-primary' });
    function paintResult(result) {
      if (asString(result.state) === 'done') {
        statusBox.replaceChildren(h('span', { class: 'chip chip-green' }, 'signed in'));
        const account = objectOf(result.account) ?? {};
        const suggestedId = asString(account.id) || asString(result.suggested_account_id);
        const suggestedLabel = asString(result.suggested_label) || asString(account.label);
        if (suggestedId) idInput.value = suggestedId;
        if (suggestedLabel) labelInput.value = suggestedLabel;
        const note = asString(result.quota_project_note);
        if (note) {
          noteBox.replaceChildren(h('p', { class: 'gpu-signin-note-text' }, note));
        }
      } else {
        statusBox.replaceChildren(h('span', { class: 'chip chip-red' }, 'failed'));
        const message = asString(result.error);
        if (message) statusBox.append(h('span', { class: 'hint' }, message));
      }
    }
    const saveButton = button('Save account', async () => {
      saveButton.disabled = true;
      try {
        const choice = platformSel.value;
        const account = {
          id: idInput.value.trim(),
          label: labelInput.value.trim(),
        };
        if (choice === 'custom') {
          const slug = customInput.value.trim();
          if (!slug) throw new Error('Name the platform first: a slug like `runpod` or `lambda`.');
          account.platform = 'custom:' + slug;
        } else {
          account.platform = choice;
        }
        if (choice === 'modal') {
          const ws = workspace.value.trim();
          if (!ws) throw new Error('A Modal account needs its workspace: the name its apps deploy into.');
          account.workspace = ws;
          const id = tokenId.value.trim();
          const secret = tokenSecret.value.trim();
          if (id && secret) {
            account.token_id = id;
            account.token_secret = secret;
          } else if (id || secret) {
            throw new Error('The Modal credential is two halves: fill both Token ID and Token Secret, or neither (to record the account without a credential).');
          }
        } else if (choice === 'kaggle' || choice === 'custom') {
          const token = singleToken.value.trim();
          if (token) account.token = token;
        } else if (choice === 'colab') {
          const access = accessToken.value.trim();
          const refresh = refreshToken.value.trim();
          if (access || refresh) {
            account.oauth_grant = {};
            if (access) account.oauth_grant.access_token = access;
            if (refresh) account.oauth_grant.refresh_token = refresh;
          }
          // No grant fields filled: the request carries no oauth_grant, which the backend reads
          // as "the browser sign-in already stored it" — so a sign-in-then-save round trip needs
          // no re-paste.
        }
        await applyCall({ action: 'create-account', account });
        ctx.toast.success('Account saved.');
        close();
      } catch (err) {
        ctx.toast.error('Could not save the account', err);
      } finally {
        saveButton.disabled = false;
        await view.refresh();
      }
    }, { className: 'btn btn-primary' });
    const cancelBtn = button('Cancel', () => close());

    // Per-platform form: which controls exist, and what the hint says. Rebuilt on change rather
    // than toggled, so a platform switch never leaves a stale value behind in a hidden field.
    const dynamicBox = h('div', {});
    function platformInfo() {
      return PLATFORMS.find((p) => p.id === platformSel.value) ?? PLATFORMS[0];
    }
    function fieldRow(labelText, input, hintText) {
      const row = h('div', { class: 'field' }, fieldLabel(labelText), input);
      if (hintText) row.append(h('p', { class: 'hint' }, hintText));
      return row;
    }
    function renderPlatform() {
      const info = platformInfo();
      const isColab = info.id === 'colab';
      const isModal = info.id === 'modal';
      const isCustom = info.id === 'custom';
      customInput.style.display = isCustom ? '' : 'none';
      signInButton.style.display = isColab ? '' : 'none';
      dynamicBox.replaceChildren();
      dynamicBox.append(
        h('div', { class: 'field' }, fieldLabel('Platform'), platformSel),
        isCustom ? fieldRow('Platform slug', customInput, 'Stored as a custom platform; the backend accepts any slug.') : null,
      );
      if (isColab) {
        dynamicBox.append(
          fieldRow('Access token', accessToken, 'Optional: leave both blank after a browser sign-in and the stored grant is used.'),
          fieldRow('Refresh token', refreshToken, 'Optional: lets the Colab lane renew the grant itself.'),
        );
      } else if (isModal) {
        dynamicBox.append(
          fieldRow('Workspace', workspace, 'The Modal workspace this account deploys into — the half of the app URL Manarouter can know without deploying.'),
          fieldRow('Token ID', tokenId, 'Both halves, or neither: the pair is one credential (wk-… . ws-…).'),
          fieldRow('Token Secret', tokenSecret, null),
        );
      } else {
        dynamicBox.append(fieldRow(
          isCustom ? 'API token' : 'Kaggle token (KGAT)',
          singleToken,
          isCustom
            ? 'One opaque token, sent the way the platform expects. Optional: an account can be recorded before its credential exists.'
            : 'One opaque token from kaggle.com/settings — it may contain no dot.',
        ));
      }
    }
    platformSel.addEventListener('change', renderPlatform);
    renderPlatform();

    body.append(
      h('div', { class: 'field' }, fieldLabel('Account id'), idInput),
      h('div', { class: 'field' }, fieldLabel('Label'), labelInput),
      dynamicBox,
      h('div', { class: 'dialog-actions' }, signInButton),
      statusBox,
      noteBox,
      h('div', { class: 'dialog-actions' }, cancelBtn, saveButton));
  });
  await done;
}

// ---------------------------------------------------------------------------
// The model-add dialog: Platform, GPU, Serving engine, Model (+drop, +probe),
// Quant, Stream/Batch, Context + derived max concurrency, Advanced, review footer.
// ---------------------------------------------------------------------------

function gpusForPlatform(catalog, platformId) {
  const body = objectOf(catalog) ?? {};
  const platforms = listOf(body.platforms);
  const platform = platforms.find((p) => asString(objectOf(p)?.id) === platformId);
  return listOf(objectOf(platform)?.gpus);
}

function firstPlatformId(catalog) {
  const platforms = listOf(objectOf(catalog)?.platforms);
  return asString(objectOf(platforms[0])?.id);
}

function parseRepoText(text) {
  const raw = String(text ?? '').trim();
  if (!raw) return null;
  try {
    const url = new URL(raw);
    const parts = url.pathname.split('/').filter(Boolean);
    if (parts[0] === 'datasets') parts.shift();
    if (parts.length >= 2) {
      return { repo: parts[0] + '/' + parts[1], revision: parts.slice(2).join('/') || '' };
    }
    return null;
  } catch {
    const m = raw.match(/^([\w.-]+)\/([\w.-]+)(?:@(.+))?$/);
    return m ? { repo: m[1] + '/' + m[2], revision: m[3] ?? '' } : null;
  }
}

function makeDropTarget(input, onDrop) {
  input.addEventListener('dragover', (e) => {
    e.preventDefault();
    input.classList.add('gpu-drop-hover');
  });
  input.addEventListener('dragleave', () => input.classList.remove('gpu-drop-hover'));
  input.addEventListener('drop', (e) => {
    e.preventDefault();
    input.classList.remove('gpu-drop-hover');
    const text = e.dataTransfer ? e.dataTransfer.getData('text/plain') : '';
    onDrop(text);
  });
}

function selectControl(name, choices, current, onChange) {
  const sel = h('select', { class: 'input', 'data-field': name });
  const values = choices.map((c) => String(c.value));
  const currentText = String(current ?? '');
  if (!values.includes(currentText)) {
    sel.append(h('option', { value: '' }, 'Choose…'));
  }
  for (const c of choices) {
    const opt = h('option', { value: String(c.value) }, c.label);
    if (String(c.value) === currentText) opt.selected = true;
    sel.append(opt);
  }
  sel.value = values.includes(currentText) ? currentText : '';
  sel.addEventListener('change', () => onChange(sel.value));
  return sel;
}

function numberControl(name, current, onChange) {
  const input = h('input', { class: 'input', type: 'number', 'data-field': name,
    value: current == null ? '' : String(current) });
  input.addEventListener('input', () => onChange(input.value));
  return input;
}

function probeReadout(probe) {
  const box = h('div', { class: 'gpu-probe-readout' });
  if (probe.gated === true) {
    const gated = h('p', { class: 'gpu-probe-gated' },
      'The repository is gated; an HF token is needed to pull it.');
    box.append(gated);
  }
  const params = asNumber(probe.params?.total ?? probe.params);
  if (params != null) box.append(hint('Parameters: ' + formatCompact(params)));
  const kv = probe.kv_cache ?? probe.kvCache;
  if (kv && typeof kv === 'object') {
    const bits = [];
    for (const key of ['layers', 'heads', 'head_dim', 'bytes_per_token']) {
      const v = asNumber(kv[key]);
      if (v != null) bits.push(key.replace(/_/g, ' ') + ' ' + v);
    }
    if (bits.length) box.append(hint('KV geometry: ' + bits.join(', ')));
  }
  const source = asString(probe.geometry_source ?? probe.source).trim();
  if (source) box.append(hint('Geometry source: ' + source));
  return box;
}

function buildDeploymentPayload(mod, draft, catalog, dep) {
  const d = mod.normalizeEngineDraft(draft, catalog);
  const engineFields = mod.engineApplyFields(draft, catalog);
  const deployment = {
    repo: d.repo,
    gpu: d.gpu,
    gpu_count: Math.max(1, Math.trunc(d.gpuCount ?? 1)),
    weight_quant: d.weightQuant || 'none',
    kv_cache_dtype: d.kvCacheDtype || 'auto',
    mode: d.mode === 'batch' ? 'batch' : 'streaming',
    ...engineFields,
  };
  if (d.maxModelLen != null) deployment.max_model_len = Math.max(1, Math.trunc(d.maxModelLen));
  if (d.maxNumSeqs != null) deployment.max_num_seqs = Math.max(1, Math.trunc(d.maxNumSeqs));
  if (d.mode === 'batch') {
    const batch = { size: Math.max(1, Math.trunc(d.batchSize ?? 1)) };
    if (d.batchFill === 'timeout') {
      batch.fill = 'timeout';
      batch.timeout_secs = Math.max(1, Math.trunc(d.batchTimeoutSecs ?? 1));
    }
    deployment.batch = batch;
  }
  if (d.revision) deployment.revision = d.revision;
  if (dep) {
    return { action: 'update-deployment', provider_id: dep.providerId, deployment };
  }
  return { action: 'create-deployment', deployment };
}

function prefillFromDeployment(catalog, dep) {
  return {
    platform: firstPlatformId(catalog),
    gpu: dep.gpu,
    gpuCount: dep.gpuCount,
    engine: dep.engine ?? null,
    repo: dep.repo,
    revision: dep.revision ?? '',
    modelFile: dep.modelFile ?? '',
    weightQuant: dep.weightQuant ?? 'none',
    kvCacheDtype: dep.kvCacheDtype ?? 'auto',
    maxModelLen: dep.maxModelLen,
    maxNumSeqs: dep.maxNumSeqs,
    mode: dep.mode ?? 'streaming',
    batchSize: null,
    batchFill: 'full',
    batchTimeoutSecs: null,
    gpuUtilization: null,
    commandOverride: '',
    monthlyCapUsd: dep.monthlyCapUsd,
    probe: null,
  };
}

async function setupModelDialog(view, ctx, dep = null) {
  const catalog = view.catalog ?? {};
  const mod = view.model ?? {};
  const draft = dep
    ? prefillFromDeployment(catalog, dep)
    : mod.emptyEngineDraft(firstPlatformId(catalog));
  const engines = mod.catalogEngines ? mod.catalogEngines(catalog) : [];
  if (!dep && !engines.length) {
    ctx.toast.info('The catalog carries no engine table yet; vLLM is the only engine offered.');
  }
  const state = { draft, probe: null, error: null };
  let closeRef = null;
  const done = contentDialog(dialogRoot(), dep ? 'Edit deployment' : 'Add model', (body, close) => {
    closeRef = close;
    paint(body, close);
  });

  function dialogCard() {
    const root = dialogRoot();
    if (!root || typeof root.querySelectorAll !== 'function') return null;
    const cards = root.querySelectorAll('.dialog');
    return cards.length ? cards[cards.length - 1] : null;
  }

  function repaint() {
    const card = dialogCard();
    if (!card) return;
    const content = card.querySelector('.dialog-body') ?? card;
    paint(content, () => closeRef());
  }

  function softRepaint() {
    // Live derivations only — concurrency, non-approved-N warning, command preview.
    // A full repaint would steal focus from the input being typed in.
    const card = dialogCard();
    if (!card) return;
    const derived = mod.maxConcurrency
      ? mod.maxConcurrency(state.draft, catalog, state.probe)
      : { known: false, value: null, missing: [] };
    const value = card.querySelector('.gpu-concurrency-value');
    if (value) {
      value.textContent = derived.known ? String(derived.value) : '—';
      value.classList.toggle('is-unknown', !derived.known);
    }
    const basis = card.querySelector('.gpu-concurrency-basis');
    if (basis) {
      basis.textContent = derived.known ? derived.basis : (derived.missing ?? []).join('; ');
    }
    if (mod.serveCommandPreview) {
      const preview = mod.serveCommandPreview(state.draft, catalog);
      const box = card.querySelector('.gpu-command-preview');
      if (box) {
        box.textContent = preview ?? 'Nothing generated yet: name a model first.';
      }
    }
    if (mod.nonApprovedN) {
      const warn = mod.nonApprovedN(state.draft, catalog, state.probe);
      let warnBox = card.querySelector('.gpu-nonapproved-n');
      if (warn && warn.warn) {
        if (!warnBox) {
          warnBox = h('p', { class: 'gpu-nonapproved-n' });
          const advanced = card.querySelector('.gpu-advanced-body');
          if (advanced) advanced.append(warnBox);
        }
        warnBox.textContent = warn.message;
      } else if (warnBox) {
        warnBox.remove();
      }
    }
  }

  function paint(body, close) {
    body.replaceChildren();
    const form = h('div', { class: 'form-fields' });
    // 1. Platform
    const platforms = listOf(objectOf(catalog)?.platforms).map((p) => ({
      value: asString(objectOf(p)?.id),
      label: asString(objectOf(p)?.label) || asString(objectOf(p)?.id),
    }));
    const onPlatform = (v) => {
      state.draft.platform = v;
      state.draft.gpu = ''; // a card belongs to a platform; changing it drops the card
      repaint();
    };
    const platformSelect = selectControl('platform', platforms, state.draft.platform, onPlatform);
    form.append(h('div', { class: 'field' }, fieldLabel('Platform'), platformSelect));
    // 2. GPU cards, price + VRAM on the face
    const gpus = gpusForPlatform(catalog, state.draft.platform);
    const gpuCards = h('div', { class: 'gpu-card-picker' });
    for (const gpu of gpus) {
      const id = asString(objectOf(gpu)?.id);
      const card = h('button', { type: 'button' },
        h('span', { class: 'gpu-card-name' }, id));
      card.classList.add('gpu-card-choice');
      if (state.draft.gpu === id) card.classList.add('is-chosen');
      const sub = [gpuVramText(gpu), gpuPriceText(gpu)].filter(Boolean).join(' · ');
      if (sub) {
        card.append(h('span', { class: 'hint' }, sub));
      }
      card.addEventListener('click', () => {
        state.draft.gpu = id;
        repaint();
      });
      gpuCards.append(card);
    }
    if (!gpus.length) {
      gpuCards.append(h('span', { class: 'hint' }, 'This platform lists no cards.'));
    }
    form.append(h('div', { class: 'field' }, fieldLabel('GPU'), gpuCards));
    // 3. Serving engine
    let engineChoices = engines.map((e) => ({ value: e.id, label: e.label }));
    if (!engineChoices.length) {
      engineChoices = [{ value: 'vllm', label: 'vLLM' }];
    }
    const chosenEngine = engines.find((e) => e.id === state.draft.engine) ?? null;
    const onEngine = (v) => {
      state.draft.engine = v;
      repaint();
    };
    const engineSelect = selectControl('engine', engineChoices, state.draft.engine, onEngine);
    const engineField = h('div', { class: 'field' }, fieldLabel('Serving engine'), engineSelect);
    const engineNotes = chosenEngine ? asString(chosenEngine.notes) : '';
    if (engineNotes) {
      engineField.append(hint(engineNotes));
    }
    form.append(engineField);
    // 4. Model: text input + drop target, revision, Probe button, readout
    const repoInput = h('input', { class: 'input', 'data-field': 'repo',
      placeholder: 'owner/name (or drop a repo URL here)' });
    repoInput.value = state.draft.repo ?? '';
    repoInput.addEventListener('input', () => {
      state.draft.repo = repoInput.value;
      softRepaint();
    });
    makeDropTarget(repoInput, (text) => {
      const parsed = parseRepoText(text);
      if (!parsed) return;
      state.draft.repo = parsed.repo;
      if (parsed.revision && !state.draft.revision) {
        state.draft.revision = parsed.revision;
      }
      repaint();
    });
    const revisionInput = h('input', { class: 'input', 'data-field': 'revision',
      placeholder: 'revision (optional)' });
    revisionInput.value = state.draft.revision ?? '';
    revisionInput.addEventListener('input', () => {
      state.draft.revision = revisionInput.value;
    });
    const probeButton = button('Probe', async () => {
      probeButton.disabled = true;
      try {
        const request = { repo: state.draft.repo };
        if (state.draft.revision) request.revision = state.draft.revision;
        if (state.draft.modelFile) request.model_file = state.draft.modelFile;
        const probe = await api.post('/api/gpu/probe', request);
        state.probe = probe;
        state.draft.probe = probe;
        repaint();
      } catch (err) {
        state.error = err;
        repaint();
      } finally {
        probeButton.disabled = false;
      }
    });
    form.append(h('div', { class: 'field' },
      fieldLabel('Model'), repoInput, revisionInput,
      h('div', { class: 'dialog-actions' }, probeButton)));
    if (state.probe) {
      form.append(probeReadout(state.probe));
    }
    // 5. Quant, filtered by the chosen engine
    const quants = mod.engineQuants ? mod.engineQuants(catalog, state.draft.engine) : [];
    const onQuant = (v) => {
      state.draft.weightQuant = v;
      softRepaint();
    };
    const quantSelect = selectControl('weightQuant', quants, state.draft.weightQuant, onQuant);
    form.append(h('div', { class: 'field' }, fieldLabel('Quant'), quantSelect));
    // 6. Stream / Batch
    const modeBox = h('div', { class: 'gpu-mode-picker' });
    for (const entry of [['streaming', 'Stream'], ['batch', 'Batch']]) {
      const modeBtn = h('button', { type: 'button' }, entry[1]);
      modeBtn.classList.add('gpu-card-choice');
      if (state.draft.mode === entry[0]) modeBtn.classList.add('is-chosen');
      modeBtn.addEventListener('click', () => {
        state.draft.mode = entry[0];
        repaint();
      });
      modeBox.append(modeBtn);
    }
    form.append(h('div', { class: 'field' }, fieldLabel('Stream / batch'), modeBox));
    if (state.draft.mode === 'batch') {
      const onBatchSize = (v) => {
        state.draft.batchSize = v;
        softRepaint();
      };
      const batchSize = numberControl('batchSize', state.draft.batchSize, onBatchSize);
      form.append(h('div', { class: 'field' }, fieldLabel('Batch size'), batchSize));
      const fillChoices = [
        { value: 'full', label: 'Wait until full' },
        { value: 'timeout', label: 'Ship after a timeout' },
      ];
      const onFill = (v) => {
        state.draft.batchFill = v;
        repaint();
      };
      const fillSelect = selectControl('batchFill', fillChoices, state.draft.batchFill, onFill);
      form.append(h('div', { class: 'field' }, fieldLabel('Ship a batch when'), fillSelect));
      if (state.draft.batchFill === 'timeout') {
        const onTimeout = (v) => {
          state.draft.batchTimeoutSecs = v;
        };
        const timeout = numberControl('batchTimeoutSecs', state.draft.batchTimeoutSecs, onTimeout);
        form.append(h('div', { class: 'field' }, fieldLabel('Timeout (seconds)'), timeout));
      }
    }
    // 7. Context, with the derived max concurrency immediately below it
    const onContext = (v) => {
      state.draft.maxModelLen = v;
      softRepaint();
    };
    const contextInput = numberControl('maxModelLen', state.draft.maxModelLen, onContext);
    const derived = mod.maxConcurrency
      ? mod.maxConcurrency(state.draft, catalog, state.probe)
      : { known: false, value: null, missing: ['the setup model did not load'] };
    const concurrency = h('div', { class: 'gpu-concurrency' },
      h('span', { class: 'gpu-concurrency-label' }, 'Max concurrency:'),
      h('span', { class: 'gpu-concurrency-value' + (derived.known ? '' : ' is-unknown') },
        derived.known ? String(derived.value) : '—'),
      h('span', { class: 'hint gpu-concurrency-basis' },
        derived.known ? derived.basis : (derived.missing ?? []).join('; ')));
    form.append(h('div', { class: 'field' },
      fieldLabel('Context (max concurrency below, from real VRAM)'), contextInput, concurrency));
    // 8. Advanced disclosure
    form.append(buildAdvanced(state, mod, catalog));
    // 9. Review footer: endpoint, price, monthly cap
    const gpu = gpus.map((g) => objectOf(g)).find((g) => asString(g?.id) === state.draft.gpu) ?? null;
    const derivedUrl = mod.modalBaseUrl ? mod.modalBaseUrl(state.draft) : null;
    const endpointBox = h('div', null,
      h('span', { class: 'hint' }, 'Endpoint'),
      h('div', { class: 'mono' }, derivedUrl || '—'));
    const priceBox = h('div', null,
      h('span', { class: 'hint' }, 'Price / hour'),
      h('div', { class: 'mono' }, gpu ? (gpuPriceText(gpu) || '—') : '—'));
    const capInput = h('input', { class: 'input', type: 'number', min: '0', step: '0.01',
      'data-field': 'monthlyCapUsd', placeholder: 'no cap' });
    if (state.draft.monthlyCapUsd != null) {
      capInput.value = String(state.draft.monthlyCapUsd);
    }
    capInput.addEventListener('input', () => {
      state.draft.monthlyCapUsd = asNumber(capInput.value);
    });
    const capBox = h('div', null, fieldLabel('Monthly cap (USD)'), capInput);
    form.append(h('div', { class: 'gpu-review-footer' }, endpointBox, priceBox, capBox));
    // 10. Actions
    const saveButton = button(dep ? 'Save changes' : 'Add model', async () => {
      saveButton.disabled = true;
      try {
        const payload = buildDeploymentPayload(mod, state.draft, catalog, dep);
        await applyCall(payload);
        ctx.toast.success(dep ? 'Deployment updated.' : 'Deployment created.');
        close();
      } catch (err) {
        state.error = err;
        repaint();
      } finally {
        saveButton.disabled = false;
        await view.refresh();
      }
    }, { className: 'btn btn-primary' });
    const cancelBtn = button('Cancel', () => close());
    body.append(form);
    body.append(h('div', { class: 'dialog-actions' }, cancelBtn, saveButton));
    if (state.error) {
      body.append(errorBlock(state.error));
    }
  }
}

function buildAdvanced(state, mod, catalog) {
  const adv = h('details', { class: 'disclosure gpu-advanced' });
  adv.append(h('summary', null, 'Advanced'));
  const inner = h('div', { class: 'stack disclosure-body' });
  const kvs = mod.engineKvDtypes ? mod.engineKvDtypes(catalog, state.draft.engine) : [];
  const onKv = (v) => {
    state.draft.kvCacheDtype = v;
  };
  const kvSelect = selectControl('kvCacheDtype', kvs, state.draft.kvCacheDtype, onKv);
  inner.append(h('div', { class: 'field' }, fieldLabel('Cache quant'), kvSelect));
  const probe = state.probe;
  if (probe && mod.quantOptions && state.draft.gpu) {
    const opts = mod.quantOptions(probe, state.draft.gpu, catalog);
    const missing = (opts.unavailable ?? []).find((u) => u.id === state.draft.weightQuant);
    if (missing && missing.requantize) {
      inner.append(hint('The repository does not ship ' + state.draft.weightQuant + '; a requantize plan is recorded, never run by this panel.'));
    }
  }
  const util = h('input', { class: 'input', type: 'range', min: '0.1', max: '1', step: '0.01',
    'data-field': 'gpuUtilization' });
  util.value = String(state.draft.gpuUtilization ?? 0.92);
  const utilValue = h('span', { class: 'mono gpu-util-value' }, util.value);
  util.addEventListener('input', () => {
    state.draft.gpuUtilization = asNumber(util.value);
    utilValue.textContent = util.value;
  });
  inner.append(h('div', { class: 'field' }, fieldLabel('GPU utilization'), util, utilValue));
  const preview = mod.serveCommandPreview ? mod.serveCommandPreview(state.draft, catalog) : null;
  const previewBox = h('pre', { class: 'gpu-pre gpu-command-preview', 'data-field': 'commandPreview' },
    preview ?? 'Nothing generated yet: name a model first.');
  const override = h('textarea', { class: 'input', rows: '2', 'data-field': 'commandOverride',
    placeholder: 'Command override (replaces the preview when set)' });
  override.value = state.draft.commandOverride ?? '';
  override.addEventListener('input', () => {
    state.draft.commandOverride = override.value;
  });
  inner.append(h('div', { class: 'field' },
    fieldLabel('Command sent to server'), previewBox, override));
  adv.append(inner);
  return adv;
}

export async function render(mount, ctx, param = null) {
  let catalog, rentals, model;
  try {
    [catalog, rentals, model] = await Promise.all([
      api.get('/api/gpu/catalog').catch(() => ({})),
      api.get('/api/gpu/rentals'),
      import('./gpu-setup-model.js').catch(() => null),
    ]);
  } catch (error) {
    mount.replaceChildren(errorBlock(error), button('Retry', () => render(mount, ctx, param)));
    return;
  }
  if (model && model.catalogEngines && !model.catalogEngines(catalog).length) {
    ctx.toast.info('The catalog carries no engine table yet; vLLM is the only engine offered.');
  }
  const rows = new Map();
  let refreshId = 0;
  const view = {
    catalog,
    model,
    rowFor(providerId) { return rows.get(String(providerId)) ?? null; },
    pendingLifecycle: new Set(),
    lastOutcome: Object.create(null),
    async refresh() {
      const request = ++refreshId;
      try {
        const latest = await api.get('/api/gpu/rentals');
        if (request === refreshId) {
          rentals = latest;
          paint();
        }
      } catch {
        if (request === refreshId) ctx.toast.warning('Could not refresh GPU rentals. Reload this view to check the current state.');
      }
    },
    async reorderAccounts(order) {
      const ranked = new Map(order.map((id, i) => [String(id), i]));
      for (const raw of listOf(rentals?.accounts)) {
        const acc = normaliseAccount(raw);
        const priority = ranked.get(String(acc.id));
        if (priority == null) continue;
        try {
          await applyCall({ action: 'update-account', account: { id: acc.id, priority } });
        } catch (err) {
          ctx.toast.error('Could not reorder account ' + acc.id, err);
        }
      }
      await view.refresh();
    },
  };
  function paint() {
    const deps = listOf(rentals?.deployments).map(normaliseDeployment);
    const accounts = listOf(rentals?.accounts).map(normaliseAccount);
    const tokens = listOf(rentals?.hf_tokens).map(normaliseHfToken);
    rows.clear();
    for (const dep of deps) {
      rows.set(dep.providerId, deploymentRow(view, ctx, dep));
    }
    const depRows = deps.map((dep) => rows.get(dep.providerId));
    const accountsSection = section('Accounts',
      accounts.length
        ? dataTable(['Priority', 'Account', 'Credentials', 'Quota'], accounts.map((acc) => accountRow(view, ctx, acc)))
        : emptyState('No accounts yet. Add one to rent against.'),
      h('div', { class: 'gpu-actions' },
        button('Add account', () => addAccountFlow(view, ctx), { className: 'btn btn-primary' })));
    mount.replaceChildren(
      section('Deployments',
        depRows.length
          ? dataTable(['Model', 'Endpoint', 'State', 'Monthly cap', 'Actions'], depRows)
          : emptyState('No deployments yet. Add a model to deploy one.'),
        h('div', { class: 'gpu-actions' },
          button('Add model', () => setupModelDialog(view, ctx), { className: 'btn btn-primary' }))),
      accountsSection,
      section('HF tokens',
        tokens.length
          ? dataTable(['Token', 'Fingerprint', 'Note'], tokens.map((t) => tokenRow(t)))
          : emptyState('No HF tokens recorded.')));
    const accountsBody = accountsSection.querySelector('tbody');
    if (accountsBody) attachPriorityDrag(view, accountsBody, accounts);
  }
  paint();
}

function tokenRow(t) {
  return h('tr', null,
    h('td', null, mono(t.id)),
    h('td', null, t.fingerprint ? mono(t.fingerprint) : h('span', { class: 'hint' }, '—')),
    h('td', null, dashes(t.note)));
}
