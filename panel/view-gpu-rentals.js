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
import { createNotebook } from './gpu-notebook.js';
import { h, chip, emptyState, errorBlock, field } from './dom.js';
import { contentDialog } from './dialog.js';
import { cacheQuantField, contextField, modelFields, weightQuantField } from './gpu-model-fields.js';
import { serveKaggleModel, showKaggleServes } from './kaggle-serving.js';
import { oauthControls, oauthStart, redirectPaste } from './oauth.js';
import { createSearchSelect } from './search-select.js';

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

function outcomeBlock(outcome, { onAcceptCli = null } = {}) {
  if (!outcome) return null;
  const box = h('div', { class: 'gpu-outcome' });
  if (outcome.ok) {
    box.append(h('span', { class: 'chip chip-green' }, 'ok'));
    if (outcome.detail) box.append(h('span', { class: 'hint mono' }, outcome.detail));
    return box;
  }
  box.append(h('span', { class: 'chip chip-red' }, 'failed'));
  const cliNeeded = outcome.code === 'modal_cli_missing'
    || /modal cli needed/i.test(asString(outcome.detail));
  if (!cliNeeded) {
    box.append(h('span', { class: 'hint' }, outcome.detail || 'The conductor refused the request.'));
    return box;
  }
  const prompt = (message = outcome.detail || '') => {
    const panel = h('div', { class: 'gpu-cli-needed', role: 'group', 'aria-label': 'Modal CLI needed' },
      h('strong', { class: 'gpu-cli-needed-title' }, 'Modal cli needed'),
      h('span', { class: 'hint' }, 'The Modal CLI is required on the conductor host to deploy or control deployments.'),
      h('span', { class: 'hint' }, message));
    if (!onAcceptCli) return panel;
    const accept = button('Accept', async () => {
      accept.disabled = true;
      box.replaceChildren(prompt('Installing the Modal CLI…'));
      box.lastChild.setAttribute('aria-busy', 'true');
      try {
        const reply = await applyCall({ action: 'install-modal-cli' });
        if (!reply?.installed) {
          throw new Error(asString(reply?.message) || 'The Modal CLI installer did not report success.');
        }
        box.replaceChildren(prompt('Modal CLI installed. Retrying…'));
        await onAcceptCli();
      } catch (err) {
        box.replaceChildren(prompt('The Modal CLI install failed.'), errorBlock(err));
      }
    }, { className: 'btn btn-primary' });
    panel.append(h('div', { class: 'gpu-actions' }, accept));
    return panel;
  };
  box.append(prompt());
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
    hfToken: asString(d.hf_token).trim() || null,
    monthlyCapUsd: asNumber(d.monthly_cap_usd),
    monthSpendUsd: asNumber(d.month_spend_usd),
    monthWindow: objectOf(d.month_window),
    baseUrl: asString(d.base_url).trim() || null,
    state: asString(d.state).trim() || null,
    account: asString(d.account).trim() || null,
    accounts: listOf(d.accounts).map((entry) => {
      const a = objectOf(entry) ?? {};
      return { id: asString(a.id).trim(), enabled: a.enabled !== false };
    }).filter((a) => a.id),
    platform: asString(d.platform).trim().toLowerCase() || null,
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
  const enabledIds = deploymentEnabledAccountIds(dep, view);
  const accountsCell = h('td', null,
    enabledIds.length
      ? h('span', { class: 'mono', title: 'Tried in priority order; switches automatically on failure.' },
        enabledIds.join(' → '))
      : h('span', { class: 'hint' }, '—'));
  const deployBtn = button('Deploy',
    () => lifecycleAction(view, ctx, dep, 'deploy-deployment', 'Deploy'),
    { className: 'btn btn-primary' });
  const stopBtn = button('Stop',
    () => lifecycleAction(view, ctx, dep, 'stop-deployment', 'Stop'));
  const restartBtn = button('Restart',
    () => lifecycleAction(view, ctx, dep, 'restart-deployment', 'Restart'));
  const accountsBtn = button('Accounts', () => manageDeploymentAccountsDialog(view, ctx, dep));
  const logsBtn = button('Logs', () => logsFlow(view, ctx, dep));
  const editBtn = button('Edit', () => setupModelDialog(view, ctx, dep));
  const deleteBtn = button('Delete', () => deleteDeploymentFlow(view, ctx, dep), { className: 'btn btn-danger' });
  tr.lifecycleButtons = [deployBtn, stopBtn, restartBtn, accountsBtn, editBtn, deleteBtn];
  for (const button of tr.lifecycleButtons) button.disabled = view.pendingLifecycle.has(dep.providerId);
  const actionsCell = h('td', null, h('div', { class: 'gpu-actions' },
    deployBtn, stopBtn, restartBtn, accountsBtn, logsBtn, editBtn, deleteBtn));
  const outcome = h('div', { role: 'status' });
  actionsCell.append(outcome);
  const prior = view.lastOutcome && view.lastOutcome[dep.providerId];
  if (prior) {
    outcome.replaceChildren(outcomeBlock(prior, {
      onAcceptCli: () => {
        const retry = view.lastAction && view.lastAction[dep.providerId];
        return retry ? retry() : refreshCliAvailability(view);
      },
    }));
  }
  tr.append(modelCell, endpointCell, accountsCell, stateCell, capCell, actionsCell);
  tr.outcome = outcome;
  return tr;
}

function deploymentEnabledAccountIds(dep, view) {
  const rawIds = dep.accounts.length
    ? dep.accounts.filter((a) => a.enabled).map((a) => a.id)
    : (dep.account ? [dep.account] : []);
  const byOrder = new Map();
  const known = view.allAccounts ? view.allAccounts() : [];
  known.forEach((acct, idx) => byOrder.set(acct.id, idx));
  return [...rawIds].sort((a, b) => (byOrder.get(a) ?? Number.MAX_SAFE_INTEGER) - (byOrder.get(b) ?? Number.MAX_SAFE_INTEGER));
}

async function manageDeploymentAccountsDialog(view, ctx, dep) {
  const allAccounts = view.allAccounts ? view.allAccounts() : [];
  const primaryAccount = allAccounts.find((a) => a.id === dep.account);
  const platform = dep.platform || primaryAccount?.platform || 'modal';
  const eligible = allAccounts.filter((a) => a.platform === platform);
  const enabledSet = new Set(deploymentEnabledAccountIds(dep, view));

  await contentDialog(dialogRoot(), 'Accounts — ' + (dep.repo || dep.label || dep.providerId), (body, close) => {
    const status = h('div', { role: 'status' });
    const list = h('div', { class: 'form-fields' });
    const checkboxes = [];
    const saveBtn = button('Save accounts', async () => {
      const selected = eligible
        .filter((acct, idx) => checkboxes[idx]?.checked)
        .map((acct) => ({ id: acct.id, enabled: true }));
      if (!selected.length) {
        status.replaceChildren(errorBlock(new Error('Keep at least one account enabled on this deployment.')));
        return;
      }
      saveBtn.disabled = true;
      try {
        const reply = await applyCall({
          action: 'update-deployment',
          provider_id: dep.providerId,
          accounts: selected,
        });
        const added = listOf(reply?.newly_added_accounts);
        if (reply?.needs_deploy && added.length) {
          ctx.toast.success(`Updated accounts (${selected.length} enabled). Click Deploy to deploy the model to: ${added.join(', ')}.`);
        } else {
          ctx.toast.success(`Updated accounts (${selected.length} enabled).`);
        }
        close();
        await view.refresh();
      } catch (err) {
        status.replaceChildren(errorBlock(err));
        saveBtn.disabled = false;
      }
    }, { className: 'btn btn-primary' });

    function syncCheckboxes() {
      const checked = checkboxes.filter((cb) => cb.checked);
      for (const cb of checkboxes) {
        cb.disabled = checked.length <= 1 && cb.checked;
      }
      saveBtn.disabled = checked.length === 0;
    }

    if (!eligible.length) {
      list.append(hint(`No ${platform} accounts configured yet. Add one in the Accounts section first.`));
      saveBtn.disabled = true;
    } else {
      eligible.forEach((acct, idx) => {
        const id = `dep-acct-${idx}`;
        const cb = h('input', { type: 'checkbox', id, checked: enabledSet.has(acct.id) });
        cb.addEventListener('change', syncCheckboxes);
        checkboxes.push(cb);
        const desc = acct.label && acct.label !== acct.id ? `${acct.label} (${acct.id})` : acct.id;
        const prio = acct.priority != null ? `priority ${acct.priority}` : 'default priority';
        list.append(h('label', { class: 'checkbox-row', for: id },
          cb,
          h('span', null, desc),
          h('span', { class: 'hint' }, prio)));
      });
      syncCheckboxes();
    }

    body.append(
      hint('Enabled accounts are tried in priority order. If the active account fails or runs out of capacity, the router automatically switches to the next enabled account.'),
      list,
      status,
      h('div', { class: 'dialog-actions' },
        button('Cancel', () => close()),
        saveBtn));
  });
}

async function refreshCliAvailability(view) {
  try {
    await view.refresh();
  } catch {
    // The retry action itself re-checks the CLI; a refresh failure is not fatal here.
  }
}

async function lifecycleAction(view, ctx, dep, action, label) {
  const id = dep.providerId;
  if (view.pendingLifecycle.has(id)) return;
  if (view.lastAction) view.lastAction[id] = () => lifecycleAction(view, ctx, dep, action, label);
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
      view.lastOutcome[id] = {
        ok: false,
        code: asString(error?.code).trim() || null,
        detail: errorMessage(error),
      };
      ctx.toast.error(`${label} failed`, error);
    }
    view.rowFor(id)?.outcome.replaceChildren(outcomeBlock(view.lastOutcome[id], {
      onAcceptCli: () => lifecycleAction(view, ctx, dep, action, label),
    }));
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
  const quotaProjectBtn = account.platform === 'colab'
    ? button('Quota project', () => editColabQuotaProject(view, ctx, account))
    : null;
  const actionsCell = h('td', null, h('div', { class: 'gpu-actions' }, quotaProjectBtn, deleteBtn));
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

const COLAB_CLOUD = '/api/gpu/lanes/colab/cloud';

function colabQuotaProjectField({ onEnabled, onBusy } = {}) {
  const title = 'Google Cloud quota project';
  const select = createSearchSelect({ ariaLabel: title, emptyText: 'Type a project ID or number' });
  const status = h('div', { role: 'status' });
  let proposedProject;
  let createdProject;
  const enable = button('Enable Colab API', () => setup(select.value()));
  const create = button('Create project and enable Colab API', () => {
    if (!proposedProject) {
      const suffix = Array.from(crypto.getRandomValues(new Uint8Array(6)), byte =>
        byte.toString(16).padStart(2, '0')).join('');
      proposedProject = `manarouter-colab-${suffix}`;
    }
    select.setValue(proposedProject);
    void setup(proposedProject, true);
  });

  function setDisabled(disabled) {
    select.input.disabled = disabled;
    enable.disabled = disabled;
    create.disabled = disabled;
  }

  async function setup(project, createFirst = false, automatic = false) {
    if (!project) {
      status.replaceChildren(errorBlock(new Error('Choose a Google Cloud project or enter its ID.')));
      select.input.focus();
      return;
    }
    setDisabled(true);
    onBusy?.(true);
    const request = automatic ? { project, automatic } : { project };
    try {
      if (createFirst) {
        status.textContent = `Creating project ${project}…`;
        await api.post(`${COLAB_CLOUD}/projects`, request, { signal: AbortSignal.timeout(65_000) });
        createdProject = project;
        create.hidden = true;
      }
      status.textContent = `Enabling the Colab API for ${project}…`;
      await api.post(`${COLAB_CLOUD}/enable`, request, { signal: AbortSignal.timeout(45_000) });
      status.textContent = 'Colab API enabled and quota project saved.';
      onEnabled?.(project);
    } catch (error) {
      const creationPending = createFirst && createdProject !== project;
      const next = creationPending
        ? `Google may still be creating ${project}. Check the project before retrying setup.`
        : createdProject === project
          ? `Project ${project} is ready. Select Enable Colab API to retry on the same project.`
          : null;
      status.replaceChildren(errorBlock(error), ...(next ? [hint(next)] : []), h('a', {
        href: creationPending ? 'https://console.cloud.google.com/cloud-resource-manager'
          : `https://console.cloud.google.com/apis/library/colaboratory.googleapis.com?project=${encodeURIComponent(project)}`,
        target: '_blank', rel: 'noopener noreferrer',
      }, 'Open Google Cloud Console'));
    } finally {
      setDisabled(false);
      onBusy?.(false);
    }
  }

  async function loadProjects(automaticProject) {
    const automatic = Boolean(automaticProject && !select.value());
    if (automatic) {
      setDisabled(true);
      onBusy?.(true);
      status.textContent = 'Checking Google Cloud projects…';
    }
    try {
      const result = automatic
        ? await api.post(`${COLAB_CLOUD}/select`, { sign_in_project: automaticProject }, { signal: AbortSignal.timeout(45_000) })
        : await api.get(`${COLAB_CLOUD}/projects`, { signal: AbortSignal.timeout(10_000) });
      const projects = result.projects ?? [];
      select.setOptions(projects.map(({ id, label }) => ({ value: id, label, hint: id })));
      if (automatic) {
        if (result.quota_project) {
          select.setValue(result.quota_project);
          status.textContent = `Quota project ${result.quota_project} saved.`;
          onEnabled?.(result.quota_project);
          return;
        }
        if (select.input.isConnected && result.no_projects === true) {
          proposedProject = automaticProject;
          select.setValue(automaticProject);
          await setup(automaticProject, true, true);
          return;
        }
        status.textContent = 'Choose a project to finish Colab setup.';
      }
      if (!select.value()) select.setValue(result.quota_project || (projects.length === 1 ? projects[0].id : ''));
    } catch (error) {
      if (automatic) {
        status.replaceChildren(errorBlock(error), hint('Could not select a quota project automatically. You can choose a project or enter its ID.'));
        void loadProjects();
      }
    } finally {
      if (automatic) {
        setDisabled(false);
        onBusy?.(false);
      }
    }
  }

  return {
    input: select.input, setDisabled, loadProjects,
    row: h('div', { class: 'field' }, fieldLabel(title), select.el,
      hint('Choose an existing project or create one for Colab.'),
      h('div', { class: 'dialog-actions' }, enable, create), status),
  };
}

async function editColabQuotaProject(view, ctx, account) {
  const changed = await contentDialog(dialogRoot(), 'Google Cloud quota project', (body, close) => {
    const projectField = colabQuotaProjectField({
      onBusy: (busy) => { save.disabled = busy; },
      onEnabled: () => close(true),
    });
    const { input, row } = projectField;
    const status = h('div', { role: 'status' });
    const save = button('Save quota project', async () => {
      const project = input.value.trim();
      if (!project) {
        status.replaceChildren(errorBlock(new Error('Enter a Google Cloud project ID or number.')));
        input.focus();
        return;
      }
      save.disabled = true;
      projectField.setDisabled(true);
      try {
        await applyCall({
          action: 'update-account',
          account: { id: account.id, oauth_grant: { quota_project: project } },
        });
        close(true);
      } catch (error) {
        status.replaceChildren(errorBlock(error));
        save.disabled = false;
        projectField.setDisabled(false);
      }
    });
    body.append(row, status, h('div', { class: 'dialog-actions' }, save));
    void projectField.loadProjects();
  });
  if (changed) {
    ctx.toast.success('Colab quota project saved.');
    await view.refresh();
  }
}

function platformPicker(choices, current, onChoose) {
  const picker = createSearchSelect({
    ariaLabel: 'Platform', value: current, selectOnly: true, placeholder: 'Choose a platform',
    onChoose: ({ value }) => onChoose(value),
  });
  picker.input.dataset.field = 'platform';
  picker.setOptions(choices);
  return picker;
}

const COLAB_LOGIN = '/api/gpu/lanes/colab/login';

async function addAccountFlow(view, ctx) {
  let stopSignIn;
  const done = contentDialog(dialogRoot(), 'Add account', (body, close) => {
    // The platforms the backend's create-account action knows how to serve, plus a free-form
    // entry for anything else (the backend stores unknown slugs as `custom:<slug>`). Kept here
    // rather than derived from /api/gpu/catalog: the catalog names platforms with GPUs; this
    // dialog names platforms with credentials, and the two sets are not the same.
    const PLATFORMS = [
      { value: 'modal', label: 'Modal' },
      { value: 'kaggle', label: 'Kaggle' },
      { value: 'colab', label: 'Google Colab' },
      { value: 'custom', label: 'Other (custom platform)' },
    ];
    const idInput = h('input', { class: 'input', 'data-field': 'account_id', placeholder: 'account id' });
    const labelInput = h('input', { class: 'input', 'data-field': 'label', placeholder: 'label' });
    const customInput = h('input', {
      class: 'input mono', 'data-field': 'custom_platform',
      placeholder: 'platform slug, e.g. runpod', style: 'display:none',
    });
    const statusBox = h('div', { class: 'gpu-signin-status' });
    const noteBox = h('div', { class: 'gpu-signin-note' });
    let signedInProject;
    const quotaProject = colabQuotaProjectField({
      onBusy: (busy) => {
        signInButton.disabled = busy;
        saveButton.disabled = busy;
      },
      onEnabled: (project) => {
        signedInProject = project;
        noteBox.replaceChildren();
      },
    });
    // Colab's grant halves (sent as an oauth_grant object). Hidden for every other platform.
    const accessToken = h('input', { class: 'input', type: 'password', 'data-field': 'access_token', placeholder: 'paste a grant by hand (optional)' });
    const refreshToken = h('input', { class: 'input', type: 'password', 'data-field': 'refresh_token', placeholder: 'lets the lane renew it (optional)' });
    // Modal's credential halves, and the single token Kaggle/custom take.
    const modalSecret = (name, placeholder) => h('input', {
      class: 'input mono', type: 'password', autocomplete: 'new-password',
      'data-field': name, placeholder,
    });
    const proxyId = modalSecret('token_id', 'wk-…');
    const proxySecret = modalSecret('token_secret', 'ws-…');
    const tokenId = modalSecret('api_token_id', 'ak-…');
    const tokenSecret = modalSecret('api_token_secret', 'as-…');
    const singleToken = h('input', { class: 'input mono', type: 'password', 'data-field': 'token', placeholder: 'the platform API token' });
    const workspace = h('input', { class: 'input mono', 'data-field': 'workspace', placeholder: 'workspace, e.g. mana' });
    // A pasted `modal token set ...` command or Modal proxy header block fills the credential
    // fields below per account; the textarea is cleared after parsing so secrets do not linger
    // in the dialog DOM, and no parsed value is ever printed back.
    const credentialPaste = h('textarea', {
      class: 'input mono', 'data-field': 'modal_credentials_paste', rows: 3,
      'aria-label': 'Paste Modal credentials', autocomplete: 'off', spellcheck: 'false',
      placeholder: 'modal token set --token-id ak-… --token-secret as-…  (or Modal-Key / Modal-Secret headers)',
    });
    const pasteNote = h('p', { class: 'hint', role: 'status' });
    credentialPaste.addEventListener('input', () => {
      const parsed = view.model?.parseModalCredentials?.(credentialPaste.value);
      if (!parsed?.found) return;
      for (const [input, value] of [
        [tokenId, parsed.apiTokenId],
        [tokenSecret, parsed.apiTokenSecret],
        [proxyId, parsed.proxyTokenId],
        [proxySecret, parsed.proxyTokenSecret],
      ]) {
        if (value) input.value = value;
      }
      if (parsed.profile && !workspace.value.trim()) workspace.placeholder = `workspace for profile ${parsed.profile}`;
      credentialPaste.value = '';
      pasteNote.textContent = parsed.note;
    });
    const platformSel = platformPicker(PLATFORMS, 'modal', (platform) => {
      if (platform !== 'colab') stopSignIn();
      renderPlatform();
    });
    const paste = redirectPaste((attempt, url) => api.post(`${COLAB_LOGIN}/redirect`, {
      session_id: attempt.id, url,
    }, { signal: attempt.signal }));
    const signInButton = h('button', { type: 'button', class: 'btn btn-primary' }, 'Sign in with Google');
    const signIn = oauthControls({
      connect: signInButton,
      async run(attempt) {
        noteBox.replaceChildren();
        statusBox.textContent = 'Starting sign-in…';
        const project = quotaProject.input.value.trim();
        const start = await oauthStart(COLAB_LOGIN, project ? { quota_project: project } : {});
        attempt.use(start.session_id);
        statusBox.replaceChildren('Waiting for you to finish signing in… ', attempt.open(start.authorization_url));
        paste.show(attempt);
        return api.post(`${COLAB_LOGIN}/complete`, { session_id: attempt.id }, { signal: attempt.signal });
      },
      retire: (id, signal) => api.del(`${COLAB_LOGIN}?session_id=${encodeURIComponent(id)}`, { signal }),
      onBusy: (busy) => {
        if (!busy) paste.hide();
        quotaProject.setDisabled(busy);
        saveButton.disabled = busy;
      },
      onSuccess: paintResult,
      onCancel: () => {
        paste.hide();
        statusBox.textContent = 'Sign-in cancelled.';
      },
      onError: (error) => {
        paste.hide();
        statusBox.replaceChildren(errorBlock(error));
      },
    });
    stopSignIn = signIn.stop;
    const signInFields = h('div', {},
      h('div', { class: 'dialog-actions' }, signInButton, signIn.cancel),
      hint('After sign-in, Manarouter picks a Cloud project for Colab and enables the API if needed. If Google finds no projects, it creates one.'),
      statusBox, paste.block, noteBox,
    );

    function paintResult(result) {
      if (asString(result.state) === 'done') {
        statusBox.replaceChildren(h('span', { class: 'chip chip-green' }, 'signed in'));
        const account = objectOf(result.account) ?? {};
        const suggestedId = asString(account.id) || asString(result.suggested_account_id);
        const suggestedLabel = asString(result.suggested_label) || asString(account.label);
        if (suggestedId) idInput.value = suggestedId;
        if (suggestedLabel) labelInput.value = suggestedLabel;
        signedInProject = result.quota_project;
        void quotaProject.loadProjects(result.automatic_project);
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
      quotaProject.setDisabled(true);
      signInButton.disabled = true;
      try {
        const choice = platformSel.value();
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
          for (const [idField, secretField, pair] of [
            [tokenId, tokenSecret, 'Token ID and Token Secret'],
            [proxyId, proxySecret, 'Proxy ID and Proxy Secret'],
          ]) {
            const id = idField.value.trim();
            const secret = secretField.value.trim();
            if (Boolean(id) !== Boolean(secret)) throw new Error(`Fill both ${pair}, or leave both blank.`);
            if (id) {
              account[idField.dataset.field] = id;
              account[secretField.dataset.field] = secret;
            }
          }
        } else if (choice === 'kaggle' || choice === 'custom') {
          const token = singleToken.value.trim();
          if (token) account.token = token;
        } else if (choice === 'colab') {
          const access = accessToken.value.trim();
          const refresh = refreshToken.value.trim();
          const project = quotaProject.input.value.trim();
          const grant = {};
          if (access) grant.access_token = access;
          if (refresh) grant.refresh_token = refresh;
          if (project && (access || refresh || project !== signedInProject)) grant.quota_project = project;
          if (Object.keys(grant).length) account.oauth_grant = grant;
        }
        await applyCall({ action: 'create-account', account });
        ctx.toast.success('Account saved.');
        close();
      } catch (err) {
        ctx.toast.error('Could not save the account', err);
      } finally {
        saveButton.disabled = false;
        quotaProject.setDisabled(false);
        signInButton.disabled = false;
        await view.refresh();
      }
    }, { className: 'btn btn-primary' });
    const cancelBtn = button('Cancel', () => close());

    // Per-platform form: which controls exist, and what the hint says. Rebuilt on change rather
    // than toggled, so a platform switch never leaves a stale value behind in a hidden field.
    const dynamicBox = h('div', {});
    function renderPlatform() {
      const platform = platformSel.value();
      const isColab = platform === 'colab';
      const isModal = platform === 'modal';
      const isCustom = platform === 'custom';
      customInput.style.display = isCustom ? '' : 'none';
      signInFields.hidden = !isColab;
      dynamicBox.replaceChildren();
      if (isCustom) dynamicBox.append(field('Platform slug', customInput));
      if (isColab) {
        dynamicBox.append(
          quotaProject.row,
          field('Access token', accessToken, { hint: 'Leave both token fields blank after signing in with Google.' }),
          field('Refresh token', refreshToken, { hint: 'Optional. Lets Manarouter renew the grant.' }),
        );
      } else if (isModal) {
        dynamicBox.append(
          field('Paste Modal credentials', credentialPaste, { hint: 'Paste a `modal token set` command or Modal-Key/Modal-Secret headers; the credential fields fill per account and the paste is cleared.' }),
          pasteNote,
          field('Workspace', workspace, { hint: 'The Modal workspace where your apps deploy.' }),
          field('Token ID', tokenId, { hint: 'Modal API token for deployment and lifecycle commands. Fill both token fields or leave both blank.' }),
          field('Token Secret', tokenSecret),
          field('Proxy ID', proxyId, { hint: 'Modal proxy token for inference requests. Fill both proxy fields or leave both blank.' }),
          field('Proxy Secret', proxySecret),
        );
      } else {
        dynamicBox.append(field(isCustom ? 'API token' : 'Kaggle token (KGAT)', singleToken));
      }
    }
    renderPlatform();

    body.append(
      field('Account ID', idInput),
      field('Label', labelInput),
      h('div', { class: 'field' }, fieldLabel('Platform'), platformSel.el),
      dynamicBox,
      signInFields,
      h('div', { class: 'dialog-actions' }, cancelBtn, saveButton));
  });
  await done;
  stopSignIn?.();
}

// ---------------------------------------------------------------------------
// The model-add dialog: Platform, GPU, Serving engine, Model (+drop, +probe),
// Quant, Stream/Batch, Context + derived max concurrency, Advanced, review footer.
// ---------------------------------------------------------------------------

async function viewColabGpus() {
  const request = new AbortController();
  const closed = contentDialog(dialogRoot(), 'Colab GPUs', (body) => {
    const results = h('div', { role: 'status' });
    body.append(
      hint('Use these GPU options when choosing a runtime for your Colab notebook.'),
      results,
    );

    async function load() {
      results.textContent = 'Checking Google Colab GPU availability…';
      try {
        const { specs } = await api.get('/api/gpu/lanes/colab/specs', {
          signal: AbortSignal.any([request.signal, AbortSignal.timeout(35_000)]),
        });
        const gpus = listOf(specs).filter((spec) => spec?.variant === 'VARIANT_GPU');
        results.replaceChildren(gpus.length
          ? dataTable(['GPU', 'Runtime shape', 'Eligibility'], gpus.map((spec) => {
            const shape = { SHAPE_STANDARD: 'Standard', SHAPE_HIGHMEM: 'High memory' }[spec.shape];
            const eligibility = spec.eligible === true ? 'Eligible'
              : spec.eligible === false ? 'Ineligible' : 'Unknown';
            return h('tr', {},
              h('td', {}, dashes(spec.accelerator)),
              h('td', {}, shape || dashes(spec.shape)),
              h('td', {}, eligibility),
            );
          }))
          : emptyState('Google returned no GPU runtime specs for this account.'));
      } catch (error) {
        if (!request.signal.aborted) results.replaceChildren(errorBlock(error), button('Retry', load));
      }
    }

    void load();
  });
  await closed;
  request.abort();
}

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

function buildDeploymentPayload(mod, draft, catalog, dep, accountId) {
  const d = mod.normalizeEngineDraft(draft, catalog);
  const engineFields = mod.engineApplyFields(draft, catalog, { clearModelFile: Boolean(dep) });
  const deployment = {
    repo: d.repo,
    gpu: d.gpu,
    gpu_count: Math.max(1, Math.trunc(d.gpuCount ?? 1)),
    weight_quant: d.weightQuant || 'none',
    kv_cache_dtype: d.kvCacheDtype || 'auto',
    mode: d.mode === 'batch' ? 'batch' : 'streaming',
    ...engineFields,
  };
  const basaltMax = mod.basaltMaxRunning ? mod.basaltMaxRunning(d, catalog, d.probe) : null;
  const chosenMax = d.maxModelLen ?? (d.engine === 'basalt' ? mod.BASALT_DEFAULT_CONTEXT : null);
  if (chosenMax != null) deployment.max_model_len = Math.max(1, Math.trunc(chosenMax));
  const seqs = d.maxNumSeqs != null
    ? (d.engine === 'basalt' ? Math.min(Math.max(1, Math.trunc(d.maxNumSeqs)), mod.BASALT_MAX_RUNNING) : Math.max(1, Math.trunc(d.maxNumSeqs)))
    : basaltMax;
  if (seqs != null && seqs > 0) deployment.max_num_seqs = Math.max(1, Math.trunc(seqs));
  if (d.mode === 'batch') {
    const batch = { size: Math.max(1, Math.trunc(d.batchSize ?? 1)) };
    if (d.batchFill === 'timeout') {
      batch.fill = 'timeout';
      batch.timeout_secs = Math.max(1, Math.trunc(d.batchTimeoutSecs ?? 1));
    }
    deployment.batch = batch;
  }
  if (d.revision) deployment.revision = d.revision;
  if (d.platform === 'modal' || dep) deployment.hf_token = d.hfTokenId || null;
  const baseUrl = asString(d.baseUrl).trim();
  if (baseUrl) deployment.base_url = baseUrl;
  else if (dep && dep.baseUrl) deployment.base_url = null; // clear an override back to the derived URL
  if (dep) {
    return { action: 'update-deployment', provider_id: dep.providerId, deployment };
  }
  return { action: 'create-deployment', account_id: accountId, deployment };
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
    hfTokenId: dep.hfToken ?? '',
    hfTokenNeeded: Boolean(dep.hfToken),
    monthlyCapUsd: dep.monthlyCapUsd,
    baseUrl: dep.baseUrl ?? '',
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
  const modalAccounts = view.rentalAccounts('modal');
  const state = { draft, error: null, accountId: modalAccounts.length === 1 ? modalAccounts[0].id : '' };
  let closeRef = null;
  let refreshContext;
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
    refreshContext?.();
    if (mod.serveCommandPreview) {
      const preview = mod.serveCommandPreview(state.draft, catalog);
      const box = card.querySelector('.gpu-command-preview');
      if (box) {
        box.textContent = preview ?? 'Nothing generated yet: name a model first.';
      }
    }
    if (mod.nonApprovedN) {
      const warn = mod.nonApprovedN(state.draft, catalog, state.draft.probe);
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
    if (mod.basaltConversionWarning) {
      const message = mod.basaltConversionWarning(state.draft, catalog);
      let box = card.querySelector('.gpu-basalt-convert-warning');
      if (message) {
        if (!box) {
          box = h('p', { class: 'gpu-signin-note-text gpu-basalt-convert-warning', role: 'status' });
          const engineField = card.querySelector('[data-field="engine"]')?.closest('.field');
          if (engineField) engineField.after(box);
          else card.querySelector('.form-fields')?.prepend(box);
        }
        box.textContent = message;
      } else if (box) {
        box.remove();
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
    const platform = platformPicker(platforms, state.draft.platform, (value) => {
      if (value === state.draft.platform) return;
      state.draft.platform = value;
      state.draft.gpu = '';
      repaint();
      body.querySelector('[data-field="platform"]')?.focus();
    });
    form.append(h('div', { class: 'field' }, fieldLabel('Platform'), platform.el));
    if (state.draft.platform === 'colab') {
      form.append(hint('Colab uses GPU runtimes for notebooks and jobs. Download a notebook to run a model in Colab.'),
        h('div', { class: 'dialog-actions' }, button('Create notebook', () => {
          close();
          void createNotebook(dialogRoot(), 'Colab', catalog);
        }, { className: 'btn btn-primary' }), button('View Colab GPUs', () => {
          close();
          void viewColabGpus();
        })));
      body.append(form);
      return;
    }
    if (state.draft.platform === 'kaggle') {
      form.append(h('div', { class: 'dialog-actions' },
        button('Create notebook', () => {
          close();
          void createNotebook(dialogRoot(), 'Kaggle', catalog);
        }),
        button('Serve model', () => {
          close();
          void serveKaggleModel(dialogRoot(), view.rentalAccounts('kaggle'));
        }, { className: 'btn btn-primary' })));
      body.append(form);
      return;
    }
    if (!dep && state.draft.platform === 'modal' && !modalAccounts.length) {
      form.append(hint('Add a Modal account to choose where to deploy the model.'),
        h('div', { class: 'dialog-actions' }, button('Add Modal account', () => {
          close();
          void addAccountFlow(view, ctx);
        }, { className: 'btn btn-primary' })));
      body.append(form);
      return;
    }
    if (dep) {
      const enabledIds = deploymentEnabledAccountIds(dep, view);
      form.append(h('div', { class: 'field' },
        fieldLabel('Accounts (failover order)'),
        h('div', { class: 'gpu-actions' },
          h('span', { class: 'mono' }, enabledIds.length ? enabledIds.join(' → ') : '—'),
          button('Manage accounts', () => manageDeploymentAccountsDialog(view, ctx, dep))),
        hint('Add or remove accounts for this deployment. The router automatically switches to the next enabled account on failure.')));
    }
    if (!dep && state.draft.platform === 'modal') {
      const accountPicker = createSearchSelect({
        ariaLabel: 'Modal account', selectOnly: true, value: state.accountId, placeholder: 'Choose a Modal account',
        onChoose: ({ value }) => {
          state.accountId = value;
          saveButton.disabled = false;
        },
      });
      accountPicker.setOptions(modalAccounts.map(({ id, label }) => ({ value: id, label, hint: id === label ? null : id })));
      form.append(h('div', { class: 'field' }, fieldLabel('Modal account'), accountPicker.el));
    }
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
      if (v === 'basalt') {
        if (state.draft.maxModelLen == null || state.draft.maxModelLen === '') {
          state.draft.maxModelLen = mod.BASALT_DEFAULT_CONTEXT;
        }
        // Basalt's `--max-running` ceiling is 64; start at the ceiling so a fresh draft deploys
        // with the most concurrency the server admits rather than Basalt's conservative default.
        if (state.draft.maxNumSeqs == null || state.draft.maxNumSeqs === '') {
          state.draft.maxNumSeqs = mod.BASALT_MAX_RUNNING;
        }
      }
      repaint();
    };
    const engineSelect = selectControl('engine', engineChoices, state.draft.engine, onEngine);
    const engineField = h('div', { class: 'field' }, fieldLabel('Serving engine'), engineSelect);
    const engineNotes = chosenEngine ? asString(chosenEngine.notes) : '';
    if (engineNotes) {
      engineField.append(hint(engineNotes));
    }
    form.append(engineField);
    const model = modelFields(state.draft, {
      gguf: mod.engineWantsModelFile(catalog, state.draft.engine) && !mod.engineWantsBasaltFile(catalog, state.draft.engine),
      basalt: mod.engineWantsBasaltFile ? mod.engineWantsBasaltFile(catalog, state.draft.engine) : false,
      onChange: softRepaint,
    });
    form.append(model.fields, weightQuantField(state.draft, catalog, softRepaint));
    if (state.draft.platform === 'modal') {
      const tokens = view.hfTokens();
      const tokenChoices = [
        { value: '', label: 'No token (public repository)' },
        ...tokens.map((t) => ({ value: t.id, label: t.label === t.id ? t.id : `${t.label} (${t.id})` })),
      ];
      const tokenSelect = selectControl('hfTokenId', tokenChoices, state.draft.hfTokenId || '', (value) => {
        state.draft.hfTokenId = value;
        state.draft.hfTokenNeeded = Boolean(value);
        softRepaint();
      });
      const tokenField = h('div', { class: 'field' },
        fieldLabel('Hugging Face token'),
        tokenSelect,
        hint('Recorded under HF tokens; the vault value is never shown. A gated repository or Basalt conversion needs one.'));
      form.append(tokenField);
    }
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
    const context = contextField(state.draft, catalog, softRepaint);
    refreshContext = context.refresh;
    form.append(context.body);
    if (state.draft.engine === 'basalt') {
      const maxRunning = h('input', { class: 'input', type: 'number', min: '1',
        max: String(mod.BASALT_MAX_RUNNING), step: '1', 'data-field': 'maxNumSeqs',
        placeholder: 'derived from the KV estimate' });
      if (state.draft.maxNumSeqs != null) maxRunning.value = String(state.draft.maxNumSeqs);
      maxRunning.addEventListener('input', () => {
        const raw = maxRunning.value.trim();
        if (raw === '') {
          state.draft.maxNumSeqs = null;
        } else {
          const clamped = Math.min(mod.BASALT_MAX_RUNNING, Math.max(1, Math.trunc(Number(raw))));
          state.draft.maxNumSeqs = Number.isFinite(clamped) ? clamped : null;
          if (state.draft.maxNumSeqs != null && String(state.draft.maxNumSeqs) !== raw) {
            maxRunning.value = String(state.draft.maxNumSeqs);
          }
        }
        softRepaint();
      });
      const runningField = h('div', { class: 'field' },
        fieldLabel('Max running (concurrency)'),
        maxRunning,
        hint(`Basalt \`--max-running\`: the number of requests served at once, capped at ${mod.BASALT_MAX_RUNNING}. Blank lets the panel derive it from the KV estimate.`));
      form.append(runningField);
    }
    form.append(buildAdvanced(state, mod, catalog, softRepaint));
    // 9. Review footer: endpoint, price, monthly cap
    const gpu = gpus.map((g) => objectOf(g)).find((g) => asString(g?.id) === state.draft.gpu) ?? null;
    const derivedUrl = mod.modalBaseUrl ? mod.modalBaseUrl(state.draft) : null;
    const overrideUrl = asString(state.draft.baseUrl).trim();
    const endpointValue = h('div', { class: 'mono' }, overrideUrl || derivedUrl || '—');
    const endpointBox = h('div', null,
      h('span', { class: 'hint' }, 'Endpoint'),
      endpointValue);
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
    // When the workspace + app name exceeds DNS's 63-character label limit, Modal truncates the
    // hostname with an unpredictable hash, and the conductor refuses to guess. The override holds
    // the URL `modal deploy` prints; it wins over the derived one in the provider record.
    const baseUrlInput = h('input', { class: 'input mono', type: 'url', 'data-field': 'baseUrl',
      placeholder: 'https://workspace--app-serve.modal.run', value: state.draft.baseUrl ?? '' });
    baseUrlInput.addEventListener('input', () => {
      state.draft.baseUrl = baseUrlInput.value.trim();
      endpointValue.textContent = state.draft.baseUrl || derivedUrl || '—';
    });
    const baseUrlField = h('div', { class: 'field' }, fieldLabel('Override endpoint URL (optional)'), baseUrlInput,
      hint('Leave blank to derive from workspace and app name. If the derived URL is unavailable or `modal deploy` prints a different URL, paste the printed one here.'));
    form.append(h('div', { class: 'gpu-review-footer' }, endpointBox, priceBox, capBox), baseUrlField);
    // 10. Actions
    const saveButton = button(dep ? 'Save changes' : 'Add model', async () => {
      saveButton.disabled = true;
      try {
        const payload = buildDeploymentPayload(mod, state.draft, catalog, dep, state.accountId);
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
    if (!dep && state.draft.platform === 'modal' && !state.accountId) saveButton.disabled = true;
    const cancelBtn = button('Cancel', () => close());
    body.append(form);
    body.append(h('div', { class: 'dialog-actions' }, cancelBtn, saveButton));
    if (state.error) {
      body.append(errorBlock(state.error));
    }
    queueMicrotask(() => softRepaint());
  }
}

function buildAdvanced(state, mod, catalog, refresh) {
  const adv = h('details', { class: 'disclosure gpu-advanced' });
  adv.append(h('summary', null, 'Advanced'));
  const inner = h('div', { class: 'stack disclosure-body' });
  inner.append(cacheQuantField(state.draft, catalog, refresh));
  const probe = state.draft.probe;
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
    refresh();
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
    rentalAccounts(platform) {
      return listOf(rentals?.accounts).map(normaliseAccount).filter(account => account.platform === platform);
    },
    allAccounts() {
      return listOf(rentals?.accounts).map(normaliseAccount);
    },
    hfTokens() {
      return listOf(rentals?.hf_tokens).map(normaliseHfToken).filter((token) => token.id);
    },
    rowFor(providerId) { return rows.get(String(providerId)) ?? null; },
    pendingLifecycle: new Set(),
    lastOutcome: Object.create(null),
    lastAction: Object.create(null),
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
        ? dataTable(['Priority', 'Account', 'Credentials', 'Quota', 'Actions'], accounts.map((acc) => accountRow(view, ctx, acc)))
        : emptyState('No accounts yet. Add one to rent against.'),
      h('div', { class: 'gpu-actions' },
        button('Add account', () => addAccountFlow(view, ctx), { className: 'btn btn-primary' }),
        button('Create Colab notebook', () => createNotebook(dialogRoot(), 'Colab', catalog)),
        accounts.some(({ platform }) => platform === 'colab') ? button('View Colab GPUs', viewColabGpus) : null));
    mount.replaceChildren(
      section('Deployments',
        depRows.length
          ? dataTable(['Model', 'Endpoint', 'Accounts', 'State', 'Monthly cap', 'Actions'], depRows)
          : emptyState('No deployments yet. Add a model to deploy one.'),
        modalCliBanner(rentals, view, ctx),
        h('div', { class: 'gpu-actions' },
          button('Add model', () => setupModelDialog(view, ctx), { className: 'btn btn-primary' }),
          button('Kaggle serving runs', () => showKaggleServes(dialogRoot())))),
      accountsSection,
      section('HF tokens',
        tokens.length
          ? dataTable(['Token', 'Fingerprint', 'Note'], tokens.map((t) => tokenRow(t)))
          : emptyState('No HF tokens recorded.'),
        h('div', { class: 'gpu-actions' },
          button('Add HF token', () => addHfTokenFlow(view, ctx), { className: 'btn btn-primary' }),
          h('a', { href: 'https://huggingface.co/settings/tokens', target: '_blank', rel: 'noopener noreferrer' },
            'Create a token on Hugging Face'))));
    const accountsBody = accountsSection.querySelector('tbody');
    if (accountsBody) attachPriorityDrag(view, accountsBody, accounts);
  }
  paint();
}

function modalCliBanner(rentals, view, ctx) {
  const cli = objectOf(rentals?.modal_cli);
  if (!cli || cli.installed !== false) return null;
  const status = h('div', { role: 'status' });
  const installBtn = button('Accept', async () => {
    installBtn.disabled = true;
    status.replaceChildren(h('span', { class: 'hint' }, 'Installing the Modal CLI…'));
    try {
      const reply = await applyCall({ action: 'install-modal-cli' });
      if (!reply?.installed) throw new Error(asString(reply?.message) || 'The Modal CLI installer did not report success.');
      ctx.toast.success('Modal CLI installed.');
      await view.refresh();
    } catch (err) {
      installBtn.disabled = false;
      status.replaceChildren(errorBlock(err));
    }
  }, { className: 'btn btn-primary' });
  return h('div', { class: 'gpu-signin-note-text gpu-cli-banner', role: 'group', 'aria-label': 'Modal CLI needed' },
    h('strong', null, 'Modal cli needed'),
    h('span', { class: 'hint' }, 'The Modal CLI is not installed on the conductor host. Deploying, stopping, restarting, or reading logs uses the Modal CLI. Accept to download and install it automatically into the conductor config directory.'),
    h('div', { class: 'gpu-actions' }, installBtn),
    status);
}

async function addHfTokenFlow(view, ctx) {
  const done = contentDialog(dialogRoot(), 'Add HF token', (body, close) => {
    const idInput = h('input', { class: 'input mono', 'data-field': 'hf_token_id', placeholder: 'hub-main' });
    const labelInput = h('input', { class: 'input', 'data-field': 'hf_token_label', placeholder: 'Main account' });
    const secretInput = h('input', {
      class: 'input mono', type: 'password', autocomplete: 'new-password',
      'data-field': 'hf_token_secret', placeholder: 'hf_…',
    });
    const noteInput = h('input', { class: 'input', 'data-field': 'hf_token_note', placeholder: 'optional' });
    const status = h('div', { role: 'status' });
    const saveButton = button('Save token', async () => {
      saveButton.disabled = true;
      try {
        const id = idInput.value.trim();
        const secret = secretInput.value.trim();
        if (!id) throw new Error('Give the token an id, so deployments can select it later.');
        if (!secret) throw new Error('Paste the Hugging Face token value.');
        const token = { id, label: labelInput.value.trim() || id, secret };
        const note = noteInput.value.trim();
        if (note) token.note = note;
        await applyCall({ action: 'create-hf-token', token });
        secretInput.value = '';
        ctx.toast.success('HF token saved.');
        close();
      } catch (err) {
        status.replaceChildren(errorBlock(err));
      } finally {
        saveButton.disabled = false;
      }
    }, { className: 'btn btn-primary' });
    const cancelBtn = button('Cancel', () => close());
    body.append(
      h('div', { class: 'stack' },
        field('Token ID', idInput, { hint: 'A short slug recorded in the vault; later deployments select the token by this id. Reusing an id replaces its stored value.' }),
        field('Label', labelInput, { hint: 'Optional display name for this list.' }),
        field('Token', secretInput, { hint: 'Written to the vault and never shown again. Create one at https://huggingface.co/settings/tokens.' }),
        h('p', { class: 'hint' },
          h('a', { href: 'https://huggingface.co/settings/tokens', target: '_blank', rel: 'noopener noreferrer' },
            'Open Hugging Face token settings')),
        field('Note', noteInput),
        status,
        h('div', { class: 'dialog-actions' }, cancelBtn, saveButton)));
    idInput.focus();
  });
  await done;
  await view.refresh();
}

function tokenRow(t) {
  return h('tr', null,
    h('td', null, mono(t.id)),
    h('td', null, t.fingerprint ? mono(t.fingerprint) : h('span', { class: 'hint' }, '—')),
    h('td', null, dashes(t.note)));
}
