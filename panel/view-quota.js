import { api } from './api.js';
import { h, emptyState, errorBlock, icon, storedIdList, storeIdList, toggle } from './dom.js';
import {
  QUOTA_STATUS_CRITICAL_AT_OR_BELOW, QUOTA_STATUS_HEALTHY_ABOVE,
  formatLocalTime, formatQuotaAge, formatQuotaUsage, formatPercent, formatResetInLabel,
  mergeQuotaRecord, moveStep, probeSourceLabel, quotaAccountVisible, quotaFamilyLabel,
  quotaStatusLevel, quotaWindows, worstQuotaStatus,
} from './format.js';

const DEFAULT_DISPLAY = Object.freeze({ mode: 'percentage', chunks: 20, reset_on_load: false });
const QUOTA_PROVIDER_ORDER_KEY = 'manarouter.quota.provider-order';
const QUOTA_ACCOUNT_ORDER_KEY = 'manarouter.quota.account-order';

function readStoredOrderMap(key) {
  try {
    const value = JSON.parse(localStorage.getItem(key) ?? '{}');
    if (!value || typeof value !== 'object' || Array.isArray(value)) return {};
    const out = {};
    for (const [provider, ids] of Object.entries(value)) {
      if (Array.isArray(ids)) out[provider] = ids.filter((id) => typeof id === 'string' && id);
    }
    return out;
  } catch {
    return {};
  }
}

function windowDisplayLabel(window, fallback = 'Window') {
  const base = window?.window_label
    || (window?.key && window?.display_name)
    || quotaFamilyLabel(window?.family)
    || window?.display_name
    || fallback;
  return window?.pooled ? `${base} · pool ${window.pooled}` : base;
}

function sortByStoredRank(items, getId, storedIds, fallbackRank) {
  const storedRank = new Map(storedIds.map((id, index) => [id, index]));
  return items.sort((a, b) => {
    const ar = storedRank.get(getId(a));
    const br = storedRank.get(getId(b));
    if (ar !== undefined || br !== undefined) {
      if (ar === undefined) return 1;
      if (br === undefined) return -1;
      return ar - br;
    }
    return fallbackRank(a) - fallbackRank(b);
  });
}

export async function renderQuota(mount, ctx) {
  let providers = [];
  let display = { ...DEFAULT_DISPLAY };
  let quotaError = null;
  let configError = null;
  let usage = null;
  let usageError = null;
  let records = new Map();
  let refreshAllBusy = false;
  let savingRefreshOnLoad = false;
  const busyAccounts = new Set();
  const configFieldAvailable = { value: false };
  const localErrors = new Map();
  let providerOrder = storedIdList(QUOTA_PROVIDER_ORDER_KEY);
  let accountOrder = readStoredOrderMap(QUOTA_ACCOUNT_ORDER_KEY);
  let dragAccount = null;
  let dragProviderId = null;

  mount.replaceChildren(h('div', { class: 'card' }, 'Loading provider quota…'));
  const [providerResult, configResult, quotaResult, usageResult] = await Promise.allSettled([
    ctx.loadProviders(),
    api.get('/api/config'),
    api.get('/api/quota'),
    api.get('/api/usage?limit=20'),
  ]);

  if (usageResult.status === 'fulfilled') usage = usageResult.value ?? null;
  else usageError = `Could not load request usage: ${usageResult.reason?.message || 'request failed'}`;

  if (providerResult.status === 'fulfilled') providers = providerResult.value ?? [];
  else quotaError = `Could not load accounts: ${providerResult.reason?.message || 'request failed'}`;

  if (configResult.status === 'fulfilled') {
    const config = configResult.value?.config ?? configResult.value;
    const saved = config?.quota?.display;
    if (saved && Object.hasOwn(saved, 'reset_on_load')) {
      configFieldAvailable.value = true;
      display = {
        mode: saved.mode === 'percentage' ? 'percentage' : 'chunks',
        chunks: finitePositiveInteger(saved.chunks, DEFAULT_DISPLAY.chunks),
        reset_on_load: saved.reset_on_load === true,
      };
    }
  } else {
    configError = configResult.reason?.message || 'Could not read panel configuration.';
  }

  if (quotaResult.status === 'fulfilled') {
    records = recordsFrom(quotaResult.value);
  } else {
    quotaError = [quotaError, `Could not load cached provider quota: ${quotaResult.reason?.message || 'request failed'}`]
      .filter(Boolean).join(' ');
  }

  let accountRows = buildAccountRows(providers, records);
  render();

  if (display.reset_on_load) await refreshAll();

  function render() {
    if (!mount.isConnected) return;
    const toolbar = h('div', { class: 'toolbar' },
      h('button', {
        class: 'btn btn-primary',
        type: 'button',
        disabled: refreshAllBusy || busyAccounts.size > 0,
        onclick: refreshAll,
      }, refreshAllBusy ? 'Refreshing…' : 'Refresh all'));

    if (configFieldAvailable.value) {
      toolbar.append(toggle('Refresh on entering Quota', {
        checked: display.reset_on_load,
        disabled: savingRefreshOnLoad || refreshAllBusy || busyAccounts.size > 0,
        hint: 'Off by default. When enabled, opening this page contacts each provider account.',
        onChange: (event) => saveRefreshOnLoad(event.currentTarget.checked),
      }).row);
    }

    const children = [toolbar];
    if (quotaError) children.push(errorBlock({ message: quotaError }));
    if (configError) children.push(errorBlock({ message: `Quota display settings unavailable: ${configError}` }));
    if (!configError && !configFieldAvailable.value) {
      children.push(h('p', { class: 'hint' },
        'Refresh-on-load is unavailable: the config API did not return quota.display.reset_on_load.'));
    }

    children.push(h('p', { class: 'quota-legend' },
      h('span', { class: 'quota-legend-dot quota-level-ok', 'aria-hidden': 'true' }),
      ` above ${QUOTA_STATUS_HEALTHY_ABOVE}% left `,
      h('span', { class: 'quota-legend-dot quota-level-alert', 'aria-hidden': 'true' }),
      ` ${QUOTA_STATUS_HEALTHY_ABOVE}% or less `,
      h('span', { class: 'quota-legend-dot quota-level-critical', 'aria-hidden': 'true' }),
      ` ${QUOTA_STATUS_CRITICAL_AT_OR_BELOW}% or less`));

    if (!accountRows.length) {
      children.push(emptyState('No provider reports a quota.',
        'Add an account, or check a provider whose upstream exposes its remaining allowance.'));
    } else {
      const groups = groupAccountRows(accountRows);
      accountRows = groups.flatMap((group) => group.rows);
      children.push(renderGlance(groups));
      for (const group of groups) children.push(renderProviderGroup(group));
    }
    children.push(renderUsage());
    mount.replaceChildren(...children);
  }

  function renderUsage() {
    const card = h('section', { class: 'card' }, h('h2', {}, 'Recent request usage'));
    if (usageError) {
      card.append(errorBlock({ message: usageError }));
      return card;
    }
    const rows = Array.isArray(usage?.rows) ? usage.rows : [];
    if (!rows.length) {
      card.append(h('p', { class: 'hint' },
        'No request usage recorded yet. A request that carries a client key is recorded once it settles.'));
      return card;
    }
    const body = h('tbody', {}, ...rows.map((row) => h('tr', {},
      h('td', { class: 'mono' }, formatLocalTime(row?.occurred_at)),
      h('td', { class: 'mono' }, row?.client_key_id ?? '(unknown)'),
      h('td', { class: 'num' }, formatTokens(row?.prompt_tokens)),
      h('td', { class: 'num' }, formatTokens(row?.completion_tokens)),
      h('td', { class: 'num' }, formatTokens(row?.cached_tokens)),
      h('td', { class: 'num' }, formatTokens(row?.cache_write_tokens)),
      h('td', { class: 'num' }, formatRate(row?.tokens_per_second)),
      h('td', {}, row?.estimated ? 'estimated by the router' : 'reported by the provider'))));

    const table = h('table', { class: 'tbl' },
      h('thead', {}, h('tr', {},
        ...['When', 'Key', 'Prompt', 'Completion', 'Cached', 'Cache write', 'tokens/s', 'Source']
          .map((label) => h('th', { scope: 'col' }, label)))),
      body);
    card.append(h('div', { class: 'table-scroll' }, table));

    const totals = usage?.totals ?? {};
    const parts = [
      `${totals.requests ?? rows.length} request(s)`,
      `${formatTokens(totals.prompt_tokens)} prompt tokens`,
      `${formatTokens(totals.completion_tokens)} completion tokens`,
      totals.cached_tokens ? `${formatTokens(totals.cached_tokens)} from cache` : null,
      totals.cache_write_tokens ? `${formatTokens(totals.cache_write_tokens)} written to cache` : null,
      totals.estimated_requests ? `${totals.estimated_requests} estimated` : null,
      totals.gpu_requests ? `${totals.gpu_requests} self-hosted request(s)` : null,
      totals.gpu_seconds != null ? `${formatSeconds(totals.gpu_seconds)} GPU time` : null,
      totals.gpu_cost_usd != null ? `$${totals.gpu_cost_usd.toFixed(2)} self-hosted cost` : null,
    ].filter(Boolean);
    card.append(h('p', { class: 'hint' }, parts.join(', ')));
    return card;
  }

  function accountLabel(row) {
    const record = records.get(row.key);
    const { account } = row;
    return account.label || account.identity || record?.label || account.id || record?.account || 'Account';
  }

  function renderGlance(groups) {
    const card = h('section', { class: 'card' }, h('h2', {}, 'At a glance'));
    const list = h('div', { class: 'quota-glance' });
    const summary = summarizeGlance(groups, records, display);
    let chips = 0;
    for (const { provider, plans } of summary) {
      list.append(h('div', { class: 'quota-glance-provider' },
        h('span', { class: 'mono' }, provider.id),
        provider.label && provider.label !== provider.id ? h('span', { class: 'hint' }, provider.label) : null));
      for (const planEntry of plans) {
        const index = accountRows.indexOf(planEntry.firstRow);
        const countText = `${planEntry.accountCount} ${planEntry.accountCount === 1 ? 'account' : 'accounts'}`;
        const rowChips = h('div', { class: 'quota-glance-chips' });
        for (const win of planEntry.windows) {
          const level = quotaStatusLevel(win.avgRemaining);
          const reset = formatResetInLabel(win.soonestResetAt);
          const rangeText = win.count > 1
            ? `${formatPercent(win.avgRemaining)} avg left across ${win.count} accounts (${formatPercent(win.minRemaining)}–${formatPercent(win.maxRemaining)})`
            : `${formatPercent(win.avgRemaining)} left`;
          rowChips.append(h('button', {
            class: `quota-chip quota-level-${level}`,
            type: 'button',
            title: `${win.label}: ${rangeText} · ${reset}`,
            onclick: () => document.getElementById(accountCardId(index))?.scrollIntoView({ block: 'start' }),
          }, `${win.label} ${formatPercent(win.avgRemaining)}`, h('span', { class: 'quota-chip-reset' }, reset)));
          chips += 1;
        }
        list.append(h('div', { class: 'quota-glance-account' },
          h('div', { class: 'quota-glance-name', title: `${provider.id} · ${planEntry.planLabel} (${countText})` },
            h('span', { class: 'quota-glance-plan' }, planEntry.planLabel),
            h('span', { class: 'quota-glance-count' }, countText)),
          rowChips));
      }
    }
    if (!chips) {
      card.append(h('p', { class: 'hint' }, 'No cached quota windows yet. Refresh an account to fetch its allowance.'));
      return card;
    }
    card.append(list, h('p', { class: 'hint' },
      'Average remaining share per service and plan across accounts, coloured by the scale above. Select a chip to jump to the first account in that plan.'));
    return card;
  }

  function renderProviderGroup(group) {
    const { provider, rows } = group;
    const named = Boolean(provider.label) && provider.label !== provider.id;
    const head = h('div', {
      class: 'quota-provider-head',
      draggable: 'true',
      title: 'Drag to move this provider block',
      'data-quota-provider': provider.id,
    },
      h('span', { class: 'icon-btn quota-grip', 'aria-hidden': 'true' }, icon('grip')),
      h('h2', { class: 'quota-provider-label', title: provider.id }, named ? provider.label : provider.id),
      named ? h('span', { class: 'quota-provider-id' }, provider.id) : null,
      h('span', { class: 'quota-provider-count' }, `${rows.length} account${rows.length === 1 ? '' : 's'}`));

    const cards = h('div', { class: 'quota-cards' }, ...rows.map((row) => renderAccount(row)));
    const section = h('section', {
      class: 'quota-provider',
      'data-quota-provider': provider.id,
      'aria-label': `${provider.id} quota`,
    }, head, cards);

    head.addEventListener('dragstart', (e) => {
      if (e.target.closest('button, a, input, select, textarea')) { e.preventDefault(); return; }
      dragProviderId = provider.id;
      dragAccount = null;
      if (e.dataTransfer) {
        e.dataTransfer.effectAllowed = 'move';
        try { e.dataTransfer.setData('text/plain', provider.id); } catch {}
      }
      section.classList.add('dragging');
    });
    head.addEventListener('dragend', clearDragMarks);
    section.addEventListener('dragover', (e) => {
      if (!dragProviderId || dragProviderId === provider.id) return;
      e.preventDefault();
      if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
      section.classList.add('drag-over');
    });
    section.addEventListener('dragleave', (e) => {
      if (!section.contains(e.relatedTarget)) section.classList.remove('drag-over');
    });
    section.addEventListener('drop', (e) => {
      if (!dragProviderId || dragProviderId === provider.id) return;
      e.preventDefault();
      e.stopPropagation();
      const source = dragProviderId;
      clearDragMarks();
      reorderProviderBlock(source, provider.id);
    });
    return section;
  }

  function clearDragMarks() {
    dragAccount = null;
    dragProviderId = null;
    mount.querySelectorAll('.dragging, .drag-over')
      .forEach((node) => node.classList.remove('dragging', 'drag-over'));
  }

  function renderAccount(row) {
    const { provider, key } = row;
    const index = accountRows.indexOf(row);
    const record = records.get(key);
    const label = accountLabel(row);
    const windows = quotaWindows(record?.windows);
    const worst = worstQuotaStatus(windows.map((window) => {
      const usage = formatQuotaUsage(window, display);
      return usage.kind === 'percentage' || usage.kind === 'chunks'
        ? quotaStatusLevel(usage.remainingPercent) : 'unknown';
    }));
    const card = h('section', {
      class: `card quota-account quota-level-${worst}`,
      id: accountCardId(index),
      draggable: 'true',
      'data-quota-account': row.account.id ?? '',
      'aria-label': `${provider.id} · ${label}`,
    });
    const grip = h('span', {
      class: 'icon-btn quota-grip', 'aria-hidden': 'true',
      title: `Drag to reorder this quota inside ${provider.id}`,
    }, icon('grip'));
    const header = h('div', { class: 'toolbar quota-account-head' },
      h('div', { class: 'quota-account-title' }, grip, h('h2', { title: `${provider.id} · ${label}` }, label)),
      renderInlineAccountPlan(row, record),
      h('button', {
        class: 'btn',
        type: 'button',
        disabled: refreshAllBusy || busyAccounts.has(key),
        onclick: () => refreshOne(row),
      }, busyAccounts.has(key) ? 'Refreshing…' : 'Refresh'));
    card.append(header);

    card.addEventListener('dragstart', (e) => {
      if (e.target.closest('button, a, input, select, textarea')) { e.preventDefault(); return; }
      e.stopPropagation();
      dragAccount = row;
      dragProviderId = null;
      if (e.dataTransfer) {
        e.dataTransfer.effectAllowed = 'move';
        try { e.dataTransfer.setData('text/plain', `${provider.id}/${row.account.id}`); } catch {}
      }
      card.classList.add('dragging');
    });
    card.addEventListener('dragend', clearDragMarks);
    card.addEventListener('dragover', (e) => {
      if (!dragAccount || dragAccount.provider.id !== provider.id || dragAccount.key === key) return;
      e.preventDefault();
      e.stopPropagation();
      if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
      card.classList.add('drag-over');
    });
    card.addEventListener('dragleave', (e) => {
      if (!card.contains(e.relatedTarget)) card.classList.remove('drag-over');
    });
    card.addEventListener('drop', (e) => {
      if (!dragAccount || dragAccount.provider.id !== provider.id || dragAccount.key === key) return;
      e.preventDefault();
      e.stopPropagation();
      const source = dragAccount;
      clearDragMarks();
      reorderAccountRow(source, row);
    });

    const provenance = probeSourceLabel(record?.source);
    card.append(h('p', { class: 'hint' }, provenance
      ? `${formatQuotaAge(record?.fetched_at)} · ${provenance}`
      : formatQuotaAge(record?.fetched_at)));

    const error = localErrors.get(key) || record?.error;
    if (error) card.append(errorBlock({ message: errorMessage(error) }));

    for (const window of windows) {
      card.append(renderWindow(windowDisplayLabel(window, 'Window'), window));
    }
    return card;
  }

  function renderInlineAccountPlan(row, record) {
    const { provider, account } = row;
    const plans = Array.isArray(provider?.model_plans)
      ? provider.model_plans.filter((entry) => entry && typeof entry.id === 'string' && entry.id.trim())
      : [];
    const currentModelPlan = typeof account.model_plan === 'string' ? account.model_plan.trim() : '';
    if (plans.length > 0 || currentModelPlan) {
      const options = [
        h('option', { value: '' }, 'No plan'),
        ...plans.map((entry) => h('option', { value: entry.id }, entry.label ? `${entry.label} (${entry.id})` : entry.id)),
      ];
      if (currentModelPlan && !plans.some((entry) => entry.id === currentModelPlan)) {
        options.push(h('option', { value: currentModelPlan }, currentModelPlan));
      }
      const select = h('select', {
        class: 'input quota-plan-select',
        'aria-label': `Plan for ${accountLabel(row)}`,
        title: 'Assign this account to a provider plan',
      }, ...options);
      select.value = currentModelPlan;
      select.addEventListener('change', async () => {
        const previous = currentModelPlan;
        const next = select.value || null;
        select.disabled = true;
        try {
          await api.put(
            `/api/providers/${encodeURIComponent(provider.id)}/accounts/${encodeURIComponent(account.id)}`,
            { ...account, model_plan: next },
          );
          account.model_plan = next;
          if (record) record.model_plan = next;
          ctx.toast.success(next ? `Plan set to ${next}.` : 'Plan cleared.');
          render();
        } catch (err) {
          select.value = previous;
          select.disabled = false;
          ctx.toast.error('Could not update account plan', err);
        }
      });
      return select;
    }
    const detectedPlan = (typeof record?.plan === 'string' && record.plan.trim())
      || (typeof account.billing_plan === 'string' && account.billing_plan.trim())
      || '';
    if (!detectedPlan) return null;
    return h('span', { class: 'quota-plan-badge', title: `Plan: ${detectedPlan}` }, detectedPlan);
  }

  function renderWindow(label, window) {
    const usage = formatQuotaUsage(window, display);
    const level = usage.kind === 'percentage' || usage.kind === 'chunks'
      ? quotaStatusLevel(usage.remainingPercent) : 'unknown';
    const info = h('div', { class: 'quota-window-usage' });
    if (usage.kind === 'unlimited') {
      info.append(h('span', { class: 'chunks-na' }, 'Unlimited'));
    } else {
      const meter = usage.kind === 'percentage'
        ? percentageBar(usage)
        : chunkMeter(usage);
      info.append(meter, h('span', { class: 'quota-readout' },
        h('strong', { class: 'quota-pct' }, `${formatPercent(usage.remainingPercent)} left`),
        h('span', { class: 'quota-used' }, `${formatPercent(usage.usedPercent)} used`)));
    }
    info.append(h('span', { class: 'quota-reset-in' }, formatResetInLabel(window?.reset_at)));
    return h('div', { class: `quota-window quota-level-${level}` },
      h('strong', { class: 'quota-window-name' }, label),
      info);
  }

  function percentageBar(usage) {
    const fill = h('span', { class: 'quota-bar-fill', 'aria-hidden': 'true' });
    fill.style.width = `${Math.min(100, Math.max(0, usage.remainingPercent))}%`;
    return h('div', {
      class: 'quota-bar',
      role: 'img',
      'aria-label': `${formatPercent(usage.remainingPercent)} left, ${formatPercent(usage.usedPercent)} used`,
    }, fill);
  }

  function chunkMeter(usage) {
    const cells = [];
    for (let index = 0; index < usage.total; index += 1) {
      const cls = index < usage.remaining ? ' on' : (usage.half && index === usage.remaining ? ' half' : '');
      cells.push(h('span', { class: `chunk${cls}` }));
    }
    return h('div', {
      class: 'chunks',
      role: 'img',
      'aria-label': `${formatPercent(usage.remainingPercent)} left, ${formatPercent(usage.usedPercent)} used`,
    }, ...cells);
  }

  async function refreshOne(row) {
    const { provider, account, key } = row;
    if (refreshAllBusy || busyAccounts.has(key)) return;
    busyAccounts.add(key);
    localErrors.delete(key);
    render();
    try {
      const data = await api.post(`/api/providers/${encodeURIComponent(provider.id)}/accounts/${encodeURIComponent(account.id)}/quota/refresh`);
      mergeRecords(recordsFrom(data), key);
      accountRows = buildAccountRows(providers, records);
      if (!records.get(key)?.error) localErrors.delete(key);
    } catch (err) {
      localErrors.set(key, err?.message || 'Quota refresh failed.');
    } finally {
      busyAccounts.delete(key);
      render();
    }
  }

  async function refreshAll() {
    if (refreshAllBusy || busyAccounts.size > 0) return;
    refreshAllBusy = true;
    for (const key of records.keys()) localErrors.delete(key);
    render();
    try {
      const data = await api.post('/api/quota/refresh');
      mergeRecords(recordsFrom(data));
      accountRows = buildAccountRows(providers, records);
      quotaError = null;
    } catch (err) {
      quotaError = `Refresh all failed: ${err?.message || 'request failed'}`;
    } finally {
      refreshAllBusy = false;
      render();
    }
  }

  function mergeRecords(incoming, onlyKey = null) {
    for (const [key, next] of incoming) {
      if (onlyKey && key !== onlyKey) continue;
      records.set(key, mergeQuotaRecord(records.get(key), next));
      if (next.error) localErrors.set(key, errorMessage(next.error));
      else localErrors.delete(key);
    }
  }

  function groupAccountRows(rows) {
    const groups = new Map();
    for (const row of rows) {
      const id = row.provider.id;
      if (!groups.has(id)) groups.set(id, { provider: row.provider, rows: [] });
      groups.get(id).rows.push(row);
    }

    const configRank = new Map(providers.map((provider, index) => [provider.id, index]));
    const ordered = sortByStoredRank(
      [...groups.values()],
      (group) => group.provider.id,
      providerOrder,
      (group) => configRank.get(group.provider.id) ?? Number.MAX_SAFE_INTEGER,
    );

    for (const group of ordered) {
      const originalRank = new Map(group.rows.map((row, index) => [row.key, index]));
      sortByStoredRank(
        group.rows,
        (row) => row.account.id,
        accountOrder[group.provider.id] ?? [],
        (row) => originalRank.get(row.key) ?? 0,
      );
    }
    return ordered;
  }

  function reorderProviderBlock(sourceId, targetId) {
    if (sourceId === targetId) return;
    const groups = groupAccountRows(accountRows);
    const from = groups.findIndex((group) => group.provider.id === sourceId);
    const to = groups.findIndex((group) => group.provider.id === targetId);
    if (from < 0 || to < 0) return;
    const next = moveStep(groups, from, to);
    providerOrder = next.map((group) => group.provider.id);
    if (!storeIdList(QUOTA_PROVIDER_ORDER_KEY, providerOrder)) {
      ctx.toast.warning('This browser could not save the quota provider order.');
    }
    accountRows = next.flatMap((group) => group.rows);
    render();
  }

  function reorderAccountRow(source, target) {
    if (source.provider.id !== target.provider.id || source.key === target.key) return;
    const groups = groupAccountRows(accountRows);
    const group = groups.find((candidate) => candidate.provider.id === source.provider.id);
    if (!group) return;
    const from = group.rows.findIndex((candidate) => candidate.key === source.key);
    const to = group.rows.findIndex((candidate) => candidate.key === target.key);
    if (from < 0 || to < 0) return;
    group.rows = moveStep(group.rows, from, to);
    accountOrder = { ...accountOrder, [source.provider.id]: group.rows.map((row) => row.account.id) };
    if (!storeIdList(QUOTA_ACCOUNT_ORDER_KEY, accountOrder)) {
      ctx.toast.warning(`This browser could not save the quota order inside ${source.provider.id}.`);
    }
    accountRows = groups.flatMap((candidate) => candidate.rows);
    render();
  }

  async function saveRefreshOnLoad(enabled) {
    if (savingRefreshOnLoad || !configFieldAvailable.value) return;
    savingRefreshOnLoad = true;
    const previous = display.reset_on_load;
    display.reset_on_load = Boolean(enabled);
    render();
    try {
      const saved = await api.put('/api/config/quota/display', { reset_on_load: display.reset_on_load });
      display.reset_on_load = saved.reset_on_load === true;
      configError = null;
    } catch (err) {
      display.reset_on_load = previous;
      configError = `Could not save refresh-on-load setting: ${err?.message || 'request failed'}`;
    } finally {
      savingRefreshOnLoad = false;
    }
    render();
  }
}

function accountCardId(index) {
  return `quota-account-${index}`;
}

function formatTokens(value) {
  return value == null ? '—' : String(value);
}

function formatRate(value) {
  if (value == null || !Number.isFinite(Number(value))) return '—';
  return Number(value).toFixed(1);
}

function formatSeconds(seconds) {
  const value = Number(seconds);
  if (!Number.isFinite(value)) return '—';
  if (value >= 3600) return `${(value / 3600).toFixed(2)}h`;
  if (value >= 60) return `${(value / 60).toFixed(1)}m`;
  return `${value.toFixed(1)}s`;
}

function recordsFrom(data) {
  const entries = Array.isArray(data) ? data
    : Array.isArray(data?.accounts) ? data.accounts
      : Array.isArray(data?.results) ? data.results
        : data?.account != null && (Array.isArray(data?.windows) || data?.error) ? [data]
          : [];
  const result = new Map();
  for (const entry of entries) {
    if (!entry || typeof entry !== 'object') continue;
    if (!Array.isArray(entry.windows) && entry.error == null && !Object.hasOwn(entry, 'fetched_at')) continue;
    const provider = typeof entry.provider === 'string' ? entry.provider : entry.provider?.id;
    const account = typeof entry.account === 'string' ? entry.account : entry.account?.id;
    if (!provider || !account) continue;
    result.set(recordKey(provider, account), { ...entry, provider, account });
  }
  return result;
}

function buildAccountRows(providers, records) {
  const rows = [];
  const byProvider = new Map(providers.map((provider) => [provider.id, provider]));
  for (const [key, record] of records) {
    if (!quotaAccountVisible(record)) continue;
    const provider = byProvider.get(record.provider) ?? { id: record.provider || '(unknown provider)' };
    const account = (provider.accounts ?? []).find((candidate) => candidate.id === record.account)
      ?? { id: record.account, label: record.label || record.account };
    rows.push({ provider, account, key });
  }
  return rows;
}

function recordKey(provider, account) {
  return `${provider}\u0000${account}`;
}

function errorMessage(error) {
  if (typeof error === 'string') return error;
  return error?.message || error?.error?.message || 'Quota refresh failed for this account.';
}

function finitePositiveInteger(value, fallback) {
  const number = Number(value);
  return Number.isFinite(number) && number > 0 ? Math.min(200, Math.floor(number)) : fallback;
}

export function summarizeGlance(groups, records, display = DEFAULT_DISPLAY) {
  const out = [];
  for (const group of groups) {
    const provider = group.provider;
    const planLabels = new Map();
    if (Array.isArray(provider?.model_plans)) {
      for (const entry of provider.model_plans) {
        if (entry && typeof entry.id === 'string' && entry.id.trim()) {
          planLabels.set(entry.id.trim(), (entry.label && String(entry.label).trim()) || entry.id.trim());
        }
      }
    }
    const byPlan = new Map();
    for (const row of group.rows) {
      const record = records.get(row.key);
      const windows = quotaWindows(record?.windows)
        .map((window) => ({ window, usage: formatQuotaUsage(window, display) }))
        .filter(({ usage }) => usage.kind === 'percentage' || usage.kind === 'chunks');
      if (!windows.length) continue;

      const modelPlan = trimmed(row.account?.model_plan) || trimmed(record?.model_plan);
      const reportedPlan = trimmed(record?.plan);
      const billingPlan = trimmed(row.account?.billing_plan) || trimmed(record?.billing_plan);

      const planKey = modelPlan || reportedPlan || billingPlan || 'default';
      const planLabel = (modelPlan && planLabels.get(modelPlan))
        || modelPlan || reportedPlan || billingPlan || 'default';

      if (!byPlan.has(planKey)) {
        byPlan.set(planKey, { planKey, planLabel, accountCount: 0, firstRow: row, windowMap: new Map() });
      }
      const bucket = byPlan.get(planKey);
      bucket.accountCount += 1;

      for (const { window, usage } of windows) {
        const label = windowDisplayLabel(window, 'window');
        const baseKey = window?.key || window?.window_label || window?.family || label;
        const winId = window?.pooled ? `${window?.key || window?.family || label}::${window.pooled}` : baseKey;
        if (!bucket.windowMap.has(winId)) {
          bucket.windowMap.set(winId, {
            id: winId,
            label,
            sum: 0,
            count: 0,
            minRemaining: usage.remainingPercent,
            maxRemaining: usage.remainingPercent,
            soonestResetAt: null,
            soonestResetMs: Number.POSITIVE_INFINITY,
          });
        }
        const agg = bucket.windowMap.get(winId);
        agg.sum += usage.remainingPercent;
        agg.count += 1;
        if (usage.remainingPercent < agg.minRemaining) agg.minRemaining = usage.remainingPercent;
        if (usage.remainingPercent > agg.maxRemaining) agg.maxRemaining = usage.remainingPercent;
        const resetMs = parseResetMillis(window?.reset_at);
        if (resetMs !== null && resetMs < agg.soonestResetMs) {
          agg.soonestResetMs = resetMs;
          agg.soonestResetAt = window.reset_at;
        }
      }
    }

    const plans = [...byPlan.values()].map((bucket) => ({
      planKey: bucket.planKey,
      planLabel: bucket.planLabel,
      accountCount: bucket.accountCount,
      firstRow: bucket.firstRow,
      windows: [...bucket.windowMap.values()].map((agg) => ({
        id: agg.id,
        label: agg.label,
        avgRemaining: agg.count > 0 ? agg.sum / agg.count : 0,
        minRemaining: agg.minRemaining,
        maxRemaining: agg.maxRemaining,
        count: agg.count,
        soonestResetAt: agg.soonestResetAt,
      })),
    }));
    if (plans.length) out.push({ provider, plans });
  }
  return out;
}

function trimmed(value) {
  return typeof value === 'string' ? value.trim() : '';
}

function parseResetMillis(value) {
  if (value == null || value === '') return null;
  if (typeof value === 'number' && Number.isFinite(value)) {
    return value > 1e12 ? value : value * 1000;
  }
  const parsed = Date.parse(String(value));
  return Number.isNaN(parsed) ? null : parsed;
}
