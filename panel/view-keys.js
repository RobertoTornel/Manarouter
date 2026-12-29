import { api } from './api.js';
import {
  h, chip, field, formActions, toggle, emptyState, errorBlock, applyFieldErrors, clearFieldErrors,
} from './dom.js';
import { profileSelect } from './view-accounts.js';
import { extractList, linesToList, listToLines, formatCompact } from './format.js';

const RATE_LIMIT_FIELDS = [
  ['rps', 'Requests / second (RPS)', '/s'],
  ['rpm', 'Requests / minute (RPM)', '/m'],
  ['rpd', 'Requests / day (RPD)', '/d'],
  ['rpw', 'Requests / week (RPW)', '/w'],
];

const ROLLING_CAP_WINDOWS = [
  ['session_5h', '5h'],
  ['weekly_1w', '1w'],
  ['monthly_30d', '30d'],
];

export async function renderKeys(mount, ctx) {
  let keys = [];
  let profiles = [];
  let editingId = null;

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
          ...['Label', 'Prefix', 'State', 'Account', 'Allowed models', 'Allowed routes', 'Allowed combos', 'Req limit', 'Limits', '']
            .map((label) => h('th', { scope: 'col' }, label)))),
        tbody));
  }

  function allowSummary(list) {
    if (!list?.length) return null;
    return list.length <= 2 ? list.join(' ') : `${list.slice(0, 2).join(' ')} +${list.length - 2}`;
  }

  function rollingCaps(limits) {
    const rateParts = RATE_LIMIT_FIELDS
      .filter(([key]) => Number(limits?.[key]) > 0)
      .map(([key, , suffix]) => `${formatCompact(Number(limits[key]))}${suffix}`);
    const activeWindows = ROLLING_CAP_WINDOWS
      .map(([key, label]) => [label, limits?.[key]])
      .filter(([, cap]) => cap && (Number(cap.tokens) > 0 || Number(cap.requests) > 0));
    if (!rateParts.length && !activeWindows.length) return h('span', { class: 'keys-caps-none' }, 'uncapped');
    const rows = [];
    if (rateParts.length) {
      rows.push(h('div', { class: 'keys-caps-row' },
        h('span', { class: 'keys-caps-w' }, limits?.per_ip ? 'ip' : 'rate'),
        h('span', { class: 'keys-caps-v' },
          h('span', { class: 'keys-caps-n' }, rateParts.join(' · ')),
          limits?.per_ip ? ' per IP' : '')));
    }
    for (const [name, cap] of activeWindows) {
      rows.push(h('div', { class: 'keys-caps-row' },
        h('span', { class: 'keys-caps-w' }, name),
        h('span', { class: 'keys-caps-v' },
          h('span', { class: 'keys-caps-n' }, capValue(cap.tokens)), ' tok · ',
          h('span', { class: 'keys-caps-n' }, capValue(cap.requests)), ' req')));
    }
    return h('div', { class: 'keys-caps' }, ...rows);
  }

  function capValue(value) {
    const n = Number(value);
    return Number.isFinite(n) && n > 0 ? formatCompact(n) : '∞';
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

  function numericCapInput(fieldName, value) {
    return h('input', {
      class: 'input', type: 'number', min: '0', step: '1', inputmode: 'numeric',
      'data-field': fieldName, value: value ?? 0,
    });
  }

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

    const rateFields = RATE_LIMIT_FIELDS.map(([key, title]) =>
      field(`${title} (0 = unlimited)`, numericCapInput(`limits.${key}`, k?.limits?.[key])));
    const capFields = ROLLING_CAP_WINDOWS.flatMap(([key, title]) => {
      const cap = k?.limits?.[key] ?? {};
      return [
        field(`${title} token cap (0 = uncapped)`, numericCapInput(`limits.${key}.tokens`, cap.tokens)),
        field(`${title} request cap (0 = uncapped)`, numericCapInput(`limits.${key}.requests`, cap.requests)),
      ];
    });

    const form = h('form', { novalidate: true },
      isEdit ? null : h('p', { class: 'hint' },
        'The full key is shown exactly once, right after it is created. Only a hash and a short prefix are stored server-side.'),
      h('div', { class: 'grid-fields' },
        field('Label', label),
        field('Request limit (0 = unlimited)', limit)),
      h('fieldset', { class: 'card' },
        h('legend', {}, 'Rate limits'),
        h('p', { class: 'hint' }, 'Sliding-window request limits enforced in memory. Enter 0 for unlimited.'),
        h('div', { class: 'grid-fields' }, ...rateFields),
        perIp.row),
      h('fieldset', { class: 'card' },
        h('legend', {}, 'Rolling caps'),
        h('p', { class: 'hint' }, 'Enter 0 for uncapped. Token caps apply to prompt + completion tokens over rolling windows.'),
        h('div', { class: 'grid-fields' }, ...capFields)),
      field('Allowed models (one per line, empty = all models)', models, { hint: 'Empty list means no restriction.' }),
      field('Allowed routes (one per line, empty = all routes)', routes),
      field('Allowed combos (one per line, empty = all combos)', combos, { hint: 'Combo names or ids. A combo-scoped key can only call those combos, and sees only their models in the model list.' }),
      owner ? field('Account owner', owner, { hint: 'Optional attribution for this client key.' }) : null,
      field('Note', note),
      enabled.row,
      formActions(cancel, save));

    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      clearFieldErrors(form);
      save.disabled = true;
      const limits = { per_ip: perIp.input.checked };
      let invalid = false;
      for (const [key] of RATE_LIMIT_FIELDS) {
        const value = parseCap(form.querySelector(`[data-field="limits.${key}"]`));
        if (value === null) invalid = true;
        limits[key] = value;
      }
      for (const [key] of ROLLING_CAP_WINDOWS) {
        const tokens = parseCap(form.querySelector(`[data-field="limits.${key}.tokens"]`));
        const requests = parseCap(form.querySelector(`[data-field="limits.${key}.requests"]`));
        if (tokens === null || requests === null) invalid = true;
        limits[key] = { tokens, requests };
      }
      if (invalid) {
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
