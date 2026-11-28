// config-fixes.js — the degraded-configuration banner and its one-click repairs.
//
// WHY this is a module of its own: the panel can start against a configuration that does not
// parse, and that is the one moment the operator cannot use any other view to recover. The
// control plane deliberately serves the panel anyway (see `degraded_serve` in the conductor),
// so this block is the whole recovery surface: it names the problem, offers the fix the server
// already computed, and offers the way out for anything the server will not touch.
//
// Three rules the rendering follows:
//
//   * The banner is shown only when something is actually wrong. A healthy panel renders
//     nothing here, so the view does not grow a permanent "monitoring" box.
//   * A problem with a `fix` gets a button; a problem without one says so plainly and points
//     at the file. The server refuses to guess, and the panel must not imply otherwise.
//   * "I'll fix it myself" is always available. An automatic repair is a convenience, never a
//     gate: the operator can always open the raw editor and do it by hand.

import { api } from './api.js';
import { h, chip } from './dom.js';

/** What the fix buttons say while a repair is in flight, so the label cannot drift. */
const APPLYING = 'Applying…';

/**
 * Ask the control plane what is wrong and what would fix it.
 *
 * Returns `{ problems, degraded, path }`. A transport failure is returned as a single
 * report-only problem rather than thrown: the banner has to render even when the endpoint
 * it is describing is the thing that is broken.
 */
export async function loadConfigProblems() {
  try {
    const payload = await api('GET', '/api/config/problems');
    return {
      problems: Array.isArray(payload?.problems) ? payload.problems : [],
      degraded: Boolean(payload?.degraded),
      path: payload?.path ?? null,
      error: null,
    };
  } catch (err) {
    return {
      problems: [{
        code: 'unreachable',
        detail: `the control plane did not answer when asked for the configuration problems: ${err?.message ?? err}`,
        fix: null,
        find: null,
        value: null,
      }],
      degraded: true,
      path: null,
      error: err,
    };
  }
}

/**
 * Apply one suggested fix.
 *
 * The body carries the `find`/`value` pair verbatim from the problem the server produced; this
 * does not re-derive them. The server refuses an ambiguous or unparseable repair, and that
 * refusal is surfaced as-is rather than softened.
 */
export async function applyConfigFix(problem) {
  return api('POST', '/api/config/fix', {
    body: {
      code: problem.code,
      detail: problem.detail,
      find: problem.find,
      value: problem.value,
    },
  });
}

/**
 * The degraded-configuration block, or `null` when there is nothing to report.
 *
 * `ctx` supplies `reload` (called after a successful repair so the page re-reads its data) and
 * `onEditRaw` (opens the raw editor for the "I'll fix it myself" path).
 */
export function buildConfigFixes(state, ctx) {
  const problems = state?.problems ?? [];
  if (problems.length === 0) return null;

  const fixable = problems.filter((p) => p.fix && p.find != null && p.value != null);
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
      ? 'The control plane could not load this configuration, so it started anyway with an empty routing table — the panel is the tool for fixing it. Apply a repair below, or edit the file yourself.'
      : 'The running configuration has problems that are worth fixing. Apply a repair below, or edit the file yourself.'));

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
          // Re-read rather than patching this list locally: the server re-parses the file, so
          // what remains is whatever the file actually still has, not what the panel assumed.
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
