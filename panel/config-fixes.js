import { api } from './api.js';
import { h, chip } from './dom.js';

const APPLYING = 'Applying…';

export async function loadConfigProblems() {
  try {
    const payload = await api.get('/api/config/problems');
    return {
      problems: Array.isArray(payload?.problems) ? payload.problems : [],
      degraded: Boolean(payload?.degraded),
      path: payload?.path ?? null,
      error: null,
    };
  } catch (error) {
    return { error };
  }
}

export async function applyConfigFix(problem) {
  return api.post('/api/config/fix', {
    code: problem.code,
    detail: problem.detail,
    find: problem.find,
    value: problem.value,
  });
}

export function buildConfigFixes(state, ctx) {
  if (state?.error) {
    return h('section', { class: 'card config-fixes', role: 'status' },
      h('h2', {}, 'Configuration check unavailable'),
      h('p', { class: 'hint' }, state.error.message ?? String(state.error)),
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => ctx?.reload?.() }, 'Retry check'));
  }
  const problems = state?.problems ?? [];
  if (problems.length === 0) return null;

  const box = h('section', {
    class: 'card config-fixes',
    role: 'alert',
    'aria-label': 'Configuration problems',
  });

  box.append(h('div', { class: 'config-fixes-head' },
    h('h2', {}, 'Configuration needs attention'),
    state.degraded
      ? chip('PANEL STARTED DEGRADED', 'chip-amber')
      : chip(`${problems.length} PROBLEM${problems.length === 1 ? '' : 'S'}`, 'chip-amber')));

  box.append(h('p', { class: 'hint' },
    state.degraded
      ? 'The control plane started with an empty routing table. Apply a fix below or edit the configuration file.'
      : 'Apply a fix below or edit the configuration file.'));

  if (state.path) {
    box.append(h('p', { class: 'config-fixes-path mono' }, state.path));
  }

  const list = h('ul', { class: 'config-fixes-list' });
  for (const problem of problems) {
    const row = h('li', { class: 'config-fixes-item' });
    row.append(h('div', { class: 'config-fixes-detail' }, problem.detail));

    if (problem.fix && problem.find != null && problem.value != null) {
      const button = h('button', { class: 'btn btn-sm btn-primary', type: 'button' }, 'Apply fix');
      const note = h('span', { class: 'config-fixes-note' }, problem.fix);
      const status = h('span', { class: 'config-fixes-status' });
      button.addEventListener('click', async () => {
        button.disabled = true;
        const label = button.textContent;
        button.textContent = APPLYING;
        status.textContent = '';
        try {
          await applyConfigFix(problem);
          status.textContent = 'Applied.';
          status.className = 'config-fixes-status kv-ok';
          await ctx?.reload?.();
        } catch (err) {
          status.textContent = err?.message ?? String(err);
          status.className = 'config-fixes-status kv-err';
        } finally {
          button.disabled = false;
          button.textContent = label;
        }
      });
      row.append(h('div', { class: 'config-fixes-action' }, button, note, status));
    } else {
      row.append(h('div', { class: 'config-fixes-action' },
        h('span', { class: 'config-fixes-note' },
          'No automatic fix for this one — it needs a hand edit.')));
    }
    list.append(row);
  }
  box.append(list);

  const editRaw = h('button', { class: 'btn btn-sm', type: 'button' }, "I'll fix it myself");
  editRaw.addEventListener('click', () => ctx?.onEditRaw?.());
  box.append(h('div', { class: 'config-fixes-foot' }, editRaw));

  return box;
}
