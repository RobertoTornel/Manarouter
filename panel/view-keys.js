// view-keys.js — client keys: list, allow-list editing, and the create flow that shows the
// plaintext exactly once (POST /api/keys returns { key: "mr-...", ... } and never again).

import { api } from './api.js';
import {
  h, chip, field, toggle, emptyState, errorBlock, applyFieldErrors, clearFieldErrors,
} from './dom.js';
import { profileSelect } from './view-accounts.js';
import { extractList, linesToList, listToLines, formatCompact } from './format.js';

export async function renderKeys(mount, ctx) {
  let keys = [];
  let profiles = [];
  let editingId = null; // null = closed, 'new' = creating, id string = editing

  const tableWrap = h('div', { class: 'table-scroll' });
  const formSlot = h('div');
  const count = h('span', { class: 'count' });
  const newBtn = h('button', { class: 'btn btn-primary', type: 'button' }, 'New key');

  mount.replaceChildren(
    h('div', { class: 'keys-view' },
      h('div', { class: 'keys-head' },
        h('h2', { class: 'keys-head-title' }, 'Client keys'),
        count,
        h('span', { class: 'spacer' }),
        newBtn),
      formSlot,
      tableWrap),
  );

  newBtn.addEventListener('click', () => { editingId = 'new'; renderForm(null); });

  await reload();

  async function reload() {
    try {
      const response = await api.get('/api/keys');
      keys = extractList(response, 'keys', 'client_keys');
      profiles = response.profiles ?? [];
    } catch (err) {
      tableWrap.replaceChildren(errorBlock(err));
      return;
    }
    count.textContent = `${keys.length} key${keys.length === 1 ? '' : 's'}`;
    // reload() also runs after rotating or deleting any row, so never rebuild an open form:
    // that would silently discard caps the operator has typed. Close only a form whose key is gone.
    if (editingId && editingId !== 'new' && !keys.some((k) => k.id === editingId)) {
      editingId = null;
    }
    if (!editingId) formSlot.replaceChildren();
    renderTable();
  }

  function renderTable() {
    if (!keys.length) {
      tableWrap.replaceChildren(emptyState('No client keys.',
        'Client keys authenticate requests to the relay. Create one to hand to a client.'));
      return;
    }
    const tbody = h('tbody');
    for (const k of keys) {
      const editBtn = h('button', { class: 'btn btn-sm btn-ghost', type: 'button' }, 'Edit');
      editBtn.addEventListener('click', () => { editingId = k.id; renderForm(k); tableWrap.scrollIntoView({ block: 'nearest' }); });
      const rotateBtn = h('button', { class: 'btn btn-sm btn-ghost', type: 'button' }, 'Rotate');
      rotateBtn.addEventListener('click', () => rotateKey(k));
      const delBtn = h('button', { class: 'btn btn-sm btn-ghost btn-quiet-danger', type: 'button' }, 'Delete');
      delBtn.addEventListener('click', () => deleteKey(k));
      // An empty allow-list means "no restriction", which is a fact about the key — not a missing
      // value. A bare em dash read as "unknown" and repeated down the table as visual noise.
      const allowCell = (list) => {
        const summary = allowSummary(list);
        return summary ? h('td', { class: 'mono keys-allow' }, summary) : h('td', { class: 'cell-dim' }, 'all');
      };
      tbody.append(h('tr', {},
        h('td', { class: 'keys-label' }, k.label ?? ''),
        h('td', { class: 'mono keys-prefix' }, k.prefix ?? '(prefix unavailable)'),
        h('td', {}, k.enabled === false ? chip('disabled', 'chip-neutral') : chip('enabled', 'chip-green')),
        h('td', {}, profiles?.find((profile) => profile.tag === k.owner)?.label || k.owner || '—'),
        allowCell(k.allow_models),
        allowCell(k.allow_routes),
        allowCell(k.allow_combos),
        h('td', { class: 'num keys-req' }, k.limit_requests ? formatCompact(k.limit_requests) : '∞'),
        h('td', { class: 'keys-caps-cell' }, rollingCaps(k.limits)),
        h('td', { class: 'actions keys-actions' }, editBtn, rotateBtn, delBtn)));
    }
    tableWrap.replaceChildren(
      h('p', { class: 'hint keys-lede' },
        'Edit a key to change its rate limits or rolling caps. Per-key request usage is recorded on the Quota page.'),
      h('table', { class: 'tbl' },
        h('thead', {}, h('tr', {},
          h('th', { scope: 'col' }, 'Label'),
          h('th', { scope: 'col' }, 'Prefix'),
          h('th', { scope: 'col' }, 'State'),
          h('th', { scope: 'col' }, 'Account'),
          h('th', { scope: 'col' }, 'Allowed models'),
          h('th', { scope: 'col' }, 'Allowed routes'),
          h('th', { scope: 'col' }, 'Allowed combos'),
          h('th', { scope: 'col' }, 'Req limit'),
          h('th', { scope: 'col' }, 'Limits'),
          h('th', { scope: 'col' }, ''))),
        tbody));
  }

  function allowSummary(list) {
    if (!list || !list.length) return null;
    if (list.length <= 2) return list.join(' ');
    return `${list.slice(0, 2).join(' ')} +${list.length - 2}`;
  }

  function rollingCaps(limits) {
    const rateParts = [
      ['rps', '/s'],
      ['rpm', '/m'],
      ['rpd', '/d'],
      ['rpw', '/w'],
    ]
      .filter(([key]) => Number(limits?.[key]) > 0)
      .map(([key, suffix]) => `${formatCompact(Number(limits[key]))}${suffix}`);
    const windows = [
      ['5h', limits?.session_5h],
      ['1w', limits?.weekly_1w],
      ['30d', limits?.monthly_30d],
    ];
    const hasRolling = windows.some(([, cap]) => cap && (Number(cap.tokens) > 0 || Number(cap.requests) > 0));
    if (!rateParts.length && !hasRolling) return h('span', { class: 'keys-caps-none' }, 'uncapped');
    const rows = [];
    if (rateParts.length) {
      rows.push(h('div', { class: 'keys-caps-row' },
        h('span', { class: 'keys-caps-w' }, limits?.per_ip ? 'ip' : 'rate'),
        h('span', { class: 'keys-caps-v' },
          h('span', { class: 'keys-caps-n' }, rateParts.join(' · ')),
          limits?.per_ip ? ' per IP' : '')));
    }
    if (hasRolling) {
      for (const [name, cap] of windows) {
        if (!cap || (Number(cap.tokens) <= 0 && Number(cap.requests) <= 0)) continue;
        rows.push(h('div', { class: 'keys-caps-row' },
          h('span', { class: 'keys-caps-w' }, name),
          h('span', { class: 'keys-caps-v' },
            h('span', { class: 'keys-caps-n' }, capValue(cap.tokens)), ' tok · ',
            h('span', { class: 'keys-caps-n' }, capValue(cap.requests)), ' req')));
      }
    }
    return h('div', { class: 'keys-caps' }, ...rows);
  }

  function capValue(value) {
    const n = Number(value);
    return Number.isFinite(n) && n > 0 ? formatCompact(n) : '∞';
  }

  function capValuePayload(form, windowKey) {
    const tokens = form.querySelector(`[data-field="limits.${windowKey}.tokens"]`);
    const requests = form.querySelector(`[data-field="limits.${windowKey}.requests"]`);
    const tokenCount = parseCap(tokens);
    const requestCount = parseCap(requests);
    return tokenCount === null || requestCount === null
      ? null
      : { tokens: tokenCount, requests: requestCount };
  }

  function parseCap(input) {
    const value = input?.value.trim() ?? '';
    const n = Number(value);
    if (!/^\d+$/.test(value) || !Number.isSafeInteger(n)) {
      input?.setAttribute('aria-invalid', 'true');
      return null;
    }
    input.removeAttribute('aria-invalid');
    return n;
  }

  function rateLimitInputs(limits = {}) {
    const rates = [
      ['rps', 'Requests / second (RPS)'],
      ['rpm', 'Requests / minute (RPM)'],
      ['rpd', 'Requests / day (RPD)'],
      ['rpw', 'Requests / week (RPW)'],
    ];
    return rates.map(([key, label]) => field(`${label} (0 = unlimited)`, h('input', {
      class: 'input', type: 'number', min: '0', step: '1', inputmode: 'numeric',
      'data-field': `limits.${key}`, value: limits?.[key] ?? 0,
    })));
  }

  function capInputs(limits = {}) {
    const windows = [
      ['session_5h', '5h'],
      ['weekly_1w', '1w'],
      ['monthly_30d', '30d'],
    ];
    return windows.flatMap(([key, label]) => {
      const cap = limits?.[key] ?? {};
      return [
        field(`${label} token cap (0 = uncapped)`, h('input', {
          class: 'input', type: 'number', min: '0', step: '1', inputmode: 'numeric',
          'data-field': `limits.${key}.tokens`, value: cap.tokens ?? 0,
        })),
        field(`${label} request cap (0 = uncapped)`, h('input', {
          class: 'input', type: 'number', min: '0', step: '1', inputmode: 'numeric',
          'data-field': `limits.${key}.requests`, value: cap.requests ?? 0,
        })),
      ];
    });
  }

  // ------------------------------------------------------------------ form

  function renderForm(k) {
    const isEdit = Boolean(k);
    const label = h('input', { class: 'input', type: 'text', 'data-field': 'label', value: k?.label ?? '' });
    const owner = profiles && profileSelect(profiles, k?.owner);
    const models = h('textarea', { class: 'input', 'data-field': 'allow_models', rows: '4', 'aria-label': 'Allowed models, one per line' });
    models.value = listToLines(k?.allow_models);
    const routes = h('textarea', { class: 'input', 'data-field': 'allow_routes', rows: '3', 'aria-label': 'Allowed routes, one per line' });
    routes.value = listToLines(k?.allow_routes);
    const combos = h('textarea', { class: 'input', 'data-field': 'allow_combos', rows: '2', 'aria-label': 'Allowed combos, one per line' });
    combos.value = listToLines(k?.allow_combos);
    const limit = h('input', { class: 'input', type: 'number', min: '0', 'data-field': 'limit_requests', value: k?.limit_requests ?? 0 });
    const perIp = toggle('Enforce rate limits per IP', {
      checked: k?.limits?.per_ip ?? false,
      hint: 'Each client IP gets its own RPS/RPM/RPD/RPW bucket. Ideal for shared community keys behind Tailscale Funnel.',
    });
    const note = h('input', { class: 'input', type: 'text', 'data-field': 'note', value: k?.note ?? '' });
    const enabled = toggle('Key enabled', { checked: k?.enabled ?? true });

    const save = h('button', { class: 'btn btn-primary', type: 'submit' }, isEdit ? 'Save key' : 'Create key');
    const cancel = h('button', { class: 'btn', type: 'button' }, 'Cancel');
    cancel.addEventListener('click', () => { editingId = null; formSlot.replaceChildren(); });

    const form = h('form', { novalidate: true },
      isEdit ? null : h('p', { class: 'hint' },
        'The full key is shown exactly once, right after it is created. Only a hash and a short prefix are stored server-side.'),
      h('div', { class: 'grid-fields' },
        field('Label', label),
        field('Request limit (0 = unlimited)', limit)),
      h('fieldset', { class: 'card' },
        h('legend', {}, 'Rate limits'),
        h('p', { class: 'hint' }, 'Sliding-window request limits enforced in memory. Enter 0 for unlimited.'),
        h('div', { class: 'grid-fields' },
          ...rateLimitInputs(k?.limits)),
        perIp.row),
      h('fieldset', { class: 'card' },
        h('legend', {}, 'Rolling caps'),
        h('p', { class: 'hint' }, 'Enter 0 for uncapped. Token caps apply to prompt + completion tokens over rolling windows.'),
        h('div', { class: 'grid-fields' },
          ...capInputs(k?.limits))),
      field('Allowed models (one per line, empty = all models)', models, { hint: 'Empty list means no restriction.' }),
      field('Allowed routes (one per line, empty = all routes)', routes),
      field('Allowed combos (one per line, empty = all combos)', combos, { hint: 'Combo names or ids. A combo-scoped key can only call those combos, and sees only their models in the model list.' }),
      owner ? field('Account owner', owner, { hint: 'Optional attribution for this client key.' }) : null,
      field('Note', note),
      enabled.row,
      h('div', { class: 'dialog-actions' }, cancel, save));

    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      clearFieldErrors(form);
      save.disabled = true;
      const rps = parseCap(form.querySelector('[data-field="limits.rps"]'));
      const rpm = parseCap(form.querySelector('[data-field="limits.rpm"]'));
      const rpd = parseCap(form.querySelector('[data-field="limits.rpd"]'));
      const rpw = parseCap(form.querySelector('[data-field="limits.rpw"]'));
      const limits = {
        session_5h: capValuePayload(form, 'session_5h'),
        weekly_1w: capValuePayload(form, 'weekly_1w'),
        monthly_30d: capValuePayload(form, 'monthly_30d'),
        rps,
        rpm,
        rpd,
        rpw,
        per_ip: perIp.input.checked,
      };
      if (rps === null || rpm === null || rpd === null || rpw === null
        || limits.session_5h === null || limits.weekly_1w === null || limits.monthly_30d === null) {
        ctx.toast.warning('Enter whole-number limits of 0 or greater.');
        save.disabled = false;
        return;
      }
      const payload = {
        label: label.value || 'unnamed key',
        ...(owner ? { owner: owner.value || null } : {}),
        allow_models: linesToList(models.value),
        allow_routes: linesToList(routes.value),
        allow_combos: linesToList(combos.value),
        limit_requests: Number(limit.value) || 0,
        note: note.value || null,
        enabled: enabled.input.checked,
        limits,
      };
      try {
        if (isEdit) {
          await api.put(`/api/keys/${encodeURIComponent(k.id)}`, payload);
          ctx.toast.success('Key saved.');
          editingId = null;
          await reload();
        } else {
          // The response carries the plaintext exactly once — hand it to the reveal dialog
          // immediately; it is never stored in panel state.
          const created = await api.post('/api/keys', payload);
          editingId = null;
          formSlot.replaceChildren();
          if (created && typeof created.key === 'string' && created.key) {
            await ctx.secretKey({ key: created.key, label: `Client key ${created.label ?? ''}`.trim() });
          } else {
            ctx.toast.warning('Key created, but the response did not include the plaintext — check the server log.');
          }
          await reload();
        }
      } catch (err) {
        applyFieldErrors(form, err);
        if (!err.details?.length) ctx.toast.error('Could not save the key', err);
        save.disabled = false;
      }
    });

    formSlot.replaceChildren(h('div', { class: 'card' }, h('h2', {}, isEdit ? `Edit key ${k.id}` : 'New client key'), form));
    label.focus();
  }

  async function rotateKey(k) {
    const ok = await ctx.confirm({
      title: `Rotate key “${k.label || k.id}”?`,
      message: 'The current key will stop working immediately. Save the replacement shown once after rotation.',
      confirmLabel: 'Rotate key',
    });
    if (!ok) return;
    try {
      const result = await api.post(`/api/keys/${encodeURIComponent(k.id)}/rotate`, {});
      if (typeof result.key === 'string') {
        await ctx.secretKey({ key: result.key, label: `Replacement key — ${k.label || k.id}` });
      } else {
        ctx.toast.warning('Key rotated, but the response did not include the replacement plaintext.');
      }
      await reload();
    } catch (err) {
      ctx.toast.error('Key rotation failed', err);
    }
  }

  async function deleteKey(k) {
    const ok = await ctx.confirm({
      title: `Delete key “${k.label || k.id}”?`,
      message: 'Every client authenticating with this key will stop working immediately.',
      confirmLabel: 'Delete key',
    });
    if (!ok) return;
    try {
      await api.del(`/api/keys/${encodeURIComponent(k.id)}`);
      ctx.toast.success('Key deleted.');
      if (editingId === k.id) editingId = null;
      await reload();
    } catch (err) {
      ctx.toast.error('Delete failed', err);
    }
  }
}
