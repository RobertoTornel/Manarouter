import { api } from './api.js';
import {
  h, icon, chip, field, toggle, emptyState, errorBlock, applyFieldErrors, clearFieldErrors,
  storedIdList, storeIdList,
} from './dom.js';
import {
  extractList, formatAge, stepLabel, moveStep, remapParticipants, remapIndex,
  parseWinnerFail, buildWinnerFail, toggleParticipant,
  stepModel, stepProvider, modelLevels, providerLevels, probeTarget,
  stepAccountSelection, describeAccountSelection, selectorNames,
} from './format.js';
import { comboActivityIndex, comboRoutePreview } from './combo-live.js';
import { createPoller } from './poll.js';
import { createSearchSelect } from './search-select.js';

const checked = new Map();

const COMBO_SORT_KEY = 'manarouter.combos.sort';
const COMBO_PINS_KEY = 'manarouter.combos.pins';
const COMBO_ORDER_KEY = 'manarouter.combos.order';
const COMBO_SORTS = new Set(['manual', 'name', 'steps', 'recent']);
const COMBO_SORT_OPTIONS = [
  ['manual', 'Manual'],
  ['name', 'Name'],
  ['steps', 'Most steps'],
  ['recent', 'Recently used'],
];

function storedComboSort() {
  try {
    const value = localStorage.getItem(COMBO_SORT_KEY);
    return COMBO_SORTS.has(value) ? value : 'manual';
  } catch {
    return 'manual';
  }
}

const STRATEGIES = [
  ['priority', 'priority', 'Always start at step 1; on failure fall to step 2, and so on. Deterministic and sticky: the cheapest in upstream spend, and it keeps upstream prompt caches warm because the same model sees the conversation every turn.'],
  ['round-robin', 'round-robin', 'Each call starts at the next step (n mod len) and falls forward in priority order from there, wrapping. Rotation chooses the starting point only — after a failure the request still degrades down your order. The common use is rotating across accounts of one provider, whose per-account rate limits are independent.'],
  ['reset-aware-priority', 'reset-aware-priority', 'Priority order with one modification: any step with no available account is demoted below all healthy steps — demoted, not removed. It returns to the front automatically when its earliest known quota reset passes. Your order is preserved within each group.'],
];

const WINNER_METRICS = [
  ['first-response-byte', 'first response byte (TTFB)', 'Race is decided at the first byte of the winning response. The relay cancels local loser work, but providers may continue generating or billing after disconnect. For non-streaming upstreams the first body byte is the complete response, so hedging can cost a full completion per loser.'],
  ['first-complete-token', 'first complete token', 'Race is decided at the first fully decoded token. Fairer to providers that stream immediately and then think, but every loser pays one token.'],
];

const FAIL_MODES = [
  ['pick-highest-passed', 'use highest-priority that passed', 'Implemented. Do not re-dispatch: answer with the highest-priority participant that already passed the eligibility gate in the first competition. Zero added latency; the right mode when a fast, safe answer matters more than spending more upstream requests on recovery.'],
  ['rerun-excluding', 're-run excluding failed models', 'Implemented. Re-run the whole competition over the remaining participants, excluding every model that already failed, up to max_rounds. Costs extra upstream requests on recovery; max_rounds bounds it so one systemic outage cannot turn one request into unbounded spend.'],
  ['pick-highest-passed-different-provider', 'highest passed, different provider', 'Implemented. Answer with the highest-priority participant that passed, but only if it comes from a different provider than the one that died. Survives a whole-provider outage or quota reset that a same-provider fallback cannot.'],
  ['stable-fallback', 'jump to stable step', 'Implemented. On winner failure, skip the race and go straight to the chosen stable step — the operator-trusted model kept available for exactly this case.'],
];

export async function renderCombos(mount, ctx, selectedId) {
  let combos = [];
  let providers = [];
  let pinned = new Set(storedIdList(COMBO_PINS_KEY));
  let manualOrder = storedIdList(COMBO_ORDER_KEY);
  let sortMode = storedComboSort();
  let activityEntries = [];
  let activityByCombo = new Map();
  let draggedId = null;
  let dragSuppressed = false;
  const tileParts = new Map();

  const listEl = h('ul', { class: 'combo-list' });
  const newBtn = h('button', { class: 'btn btn-primary', type: 'button' }, 'New combo');
  const count = h('span', { class: 'count' });
  const sortSel = h('select', { class: 'input combo-sort', 'aria-label': 'Sort combos' },
    ...COMBO_SORT_OPTIONS.map(([value, label]) => h('option', { value }, label)));
  sortSel.value = sortMode;
  const formSlot = h('div');
  const left = h('div', { class: 'card combo-list-card' },
    h('div', { class: 'combo-list-head' },
      h('div', { class: 'combo-list-title' }, h('h2', {}, 'Combos'), count),
      h('label', { class: 'combo-sort-field' }, h('span', {}, 'Sort'), sortSel)),
    listEl);
  const right = h('div', { class: 'card combo-detail-card' });
  let activeEditor = null;
  let closingEditor = false;
  mount.replaceChildren(
    h('div', { class: 'toolbar' }, newBtn, h('span', { class: 'spacer' })),
    formSlot,
    h('div', { class: 'combo-layout' }, left, right),
  );

  newBtn.addEventListener('click', () => { void startNewEditor(); });
  sortSel.addEventListener('change', () => switchSort(sortSel.value));

  try {
    combos = extractList(await api.get('/api/combos'), 'combos');
  } catch (err) {
    right.replaceChildren(errorBlock(err));
    return;
  }
  try { providers = await ctx.loadProviders(); } catch {}
  seedComboPreferences();
  try { setActivity(extractList(await api.get('/api/activity'), 'entries')); } catch { setActivity([]); }

  if (selectedId && selectedId !== '_new') {
    const selected = combos.find((c) => c.id === selectedId)
      ?? combos.find((c) => c.name === selectedId)
      ?? combos.find((c) => c.label === selectedId);
    selectedId = selected?.id ?? selectedId;
  }
  if (!selectedId && combos.length) selectedId = orderedCombos()[0]?.id ?? null;
  newBtn.style.visibility = selectedId && selectedId !== '_new' ? '' : 'hidden';

  renderList();
  count.textContent = `${combos.length} combo${combos.length === 1 ? '' : 's'}`;

  if (selectedId === '_new') {
    renderEditor(null, formSlot);
    right.classList.add('is-empty');
    right.replaceChildren(h('div', { class: 'combo-empty combo-empty-new' },
      h('p', { class: 'combo-empty-kicker' }, 'New combo'),
      h('h2', {}, 'Build a route on the right'),
      h('p', {}, 'Give it a name, then add model steps in the order a request should try them.'),
      h('button', { class: 'btn', type: 'button', onclick: () => { void startNewEditor(); } }, 'New combo')));
  } else if (selectedId) {
    const found = combos.find((c) => c.id === selectedId);
    if (found) renderSummary(right, found);
    else {
      right.classList.add('is-empty');
      right.replaceChildren(emptyState('Combo not found.', 'It may have been deleted.'));
    }
  } else {
    renderEmptyDetail();
  }

  let activitySeq = 0;
  const activityPoller = createPoller({
    intervalMs: 5000,
    tick: async () => {
      if (!mount.isConnected) { activityPoller.stop(); return; }
      const seq = ++activitySeq;
      try {
        const payload = await api.get('/api/activity');
        if (!mount.isConnected) { activityPoller.stop(); return; }
        if (seq !== activitySeq) return;
        setActivity(extractList(payload, 'entries'));
      } catch {}
    },
  });
  activityPoller.start();

  function seedComboPreferences() {
    const ids = new Set(combos.map((c) => c.id));
    pinned = new Set([...pinned].filter((id) => ids.has(id)));
    const next = [];
    const seen = new Set();
    for (const id of manualOrder) {
      if (ids.has(id) && !seen.has(id)) { seen.add(id); next.push(id); }
    }
    for (const combo of combos) {
      if (!seen.has(combo.id)) { seen.add(combo.id); next.push(combo.id); }
    }
    manualOrder = next;
    storeIdList(COMBO_PINS_KEY, [...pinned]);
    storeIdList(COMBO_ORDER_KEY, manualOrder);
  }

  function setActivity(entries) {
    activityEntries = entries;
    activityByCombo = comboActivityIndex(combos, entries);
    for (const [id, parts] of tileParts) {
      const combo = combos.find((c) => c.id === id);
      if (combo) paintTileState(parts, combo);
    }
  }

  function comboConfiguredRoute(combo) {
    const steps = Array.isArray(combo.steps) ? combo.steps : [];
    return steps[0] ? stepLabel(steps[0]) : 'No steps yet';
  }

  function paintTileState(parts, combo) {
    const state = activityByCombo.get(combo.id);
    parts.state.classList.toggle('is-live', Boolean(state?.live));
    parts.state.replaceChildren(
      h('span', { class: 'combo-live-dot', 'aria-hidden': 'true' }),
      document.createTextNode(state?.live ? 'live' : 'idle'));
    parts.state.title = state?.live
      ? 'A request is running through this combo now.'
      : state?.last
        ? `Last used ${formatAge(state.last)}.`
        : 'No request recorded in this session.';
    const configuredRoute = comboConfiguredRoute(combo);
    const preview = comboRoutePreview(combo, state ? { live: state.live, step: state.step } : null);
    parts.route.textContent = preview.source === 'serving' ? preview.route : configuredRoute;
    parts.route.title = preview.live ? preview.title : configuredRoute;
  }

  function orderedCombos() {
    const manualPos = new Map(manualOrder.map((id, index) => [id, index]));
    const configPos = new Map(combos.map((combo, index) => [combo.id, index]));
    const base = (combo) => (manualPos.has(combo.id) ? manualPos.get(combo.id) : combos.length + configPos.get(combo.id));
    const list = combos.slice();
    if (sortMode === 'name') {
      list.sort((a, b) => (a.name || a.id).localeCompare(b.name || b.id, undefined, { sensitivity: 'base' }) || base(a) - base(b));
    } else if (sortMode === 'steps') {
      list.sort((a, b) => (b.steps?.length ?? 0) - (a.steps?.length ?? 0) || base(a) - base(b));
    } else if (sortMode === 'recent') {
      list.sort((a, b) => (activityByCombo.get(b.id)?.last ?? 0) - (activityByCombo.get(a.id)?.last ?? 0) || base(a) - base(b));
    } else {
      list.sort((a, b) => base(a) - base(b));
    }
    return [
      ...list.filter((combo) => pinned.has(combo.id)),
      ...list.filter((combo) => !pinned.has(combo.id)),
    ];
  }

  function comboHref(id) {
    return `#/combos/${encodeURIComponent(id)}`;
  }

  function focusTile(id, selector = '.tile-main') {
    for (const li of listEl.children) {
      if (li.dataset.comboId === id) { li.querySelector(selector)?.focus({ preventScroll: true }); return; }
    }
  }

  function renderList() {
    const canReorder = sortMode === 'manual';
    listEl.classList.toggle('is-manual', canReorder);
    listEl.replaceChildren();
    tileParts.clear();
    for (const c of orderedCombos()) {
      const steps = Array.isArray(c.steps) ? c.steps : [];
      const selected = c.id === selectedId;
      const isPinned = pinned.has(c.id);
      const state = h('span', { class: 'tile-state' });
      const route = h('div', { class: 'tile-route mono' });
      const parts = { state, route };
      tileParts.set(c.id, parts);
      paintTileState(parts, c);

      const pinBtn = h('button', {
        class: `pin-btn${isPinned ? ' pinned' : ''}`,
        type: 'button',
        'aria-pressed': isPinned ? 'true' : 'false',
        'aria-label': (isPinned ? 'Unpin ' : 'Pin ') + (c.name || c.id),
        title: isPinned ? 'Unpin' : 'Pin',
      }, icon('pin'));
      pinBtn.addEventListener('click', (event) => {
        event.stopPropagation();
        togglePin(c.id);
      });

      const grip = h('span', {
        class: `combo-grip${canReorder ? '' : ' is-disabled'}`,
        title: canReorder ? 'Drag to reorder (Alt+↑/↓)' : 'Switch to Manual to reorder',
        'aria-hidden': 'true',
      }, icon('grip'));

      const anchor = h('a', {
        class: 'tile-main',
        href: comboHref(c.id),
        'aria-current': selected ? 'page' : null,
        'aria-label': `${c.name || c.id}, ${steps.length} step${steps.length === 1 ? '' : 's'}, ${c.enabled === false ? 'disabled' : 'enabled'}`,
      },
        h('div', { class: 'tile-top' },
          h('span', { class: 'tile-name' }, c.name || c.id),
          c.enabled === false ? chip('off') : null),
        route,
        h('div', { class: 'tile-meta' },
          h('span', { class: 'tile-count' }, `${steps.length} step${steps.length === 1 ? '' : 's'}`),
          state));

      const li = h('li', {
        class: `combo-tile${selected ? ' is-selected' : ''}${isPinned ? ' is-pinned' : ''}`,
        'data-combo-id': c.id,
        draggable: canReorder ? 'true' : 'false',
      }, grip, anchor, pinBtn);

      li.addEventListener('click', (event) => {
        if (dragSuppressed) {
          event.preventDefault();
          event.stopPropagation();
          return;
        }
        if (event.target.closest('button, a')) return;
        ctx.navigate(comboHref(c.id));
      });
      li.addEventListener('keydown', (event) => {
        if (!canReorder) return;
        if (!event.altKey || (event.key !== 'ArrowUp' && event.key !== 'ArrowDown')) return;
        const list = orderedCombos();
        const index = list.findIndex((combo) => combo.id === c.id);
        const target = list[index + (event.key === 'ArrowUp' ? -1 : 1)];
        if (!target) return;
        event.preventDefault();
        reorderCombo(c.id, target.id, event.key === 'ArrowUp' ? 'before' : 'after');
        focusTile(c.id);
      });

      li.addEventListener('dragstart', (event) => {
        if (!canReorder) { event.preventDefault(); return; }
        if (event.target.closest('button, a')) { event.preventDefault(); return; }
        draggedId = c.id;
        dragSuppressed = true;
        if (event.dataTransfer) {
          event.dataTransfer.effectAllowed = 'move';
          try { event.dataTransfer.setData('text/plain', c.id); } catch {}
        }
        document.body?.classList.add('combo-dragging');
        li.classList.add('dragging');
      });
      li.addEventListener('dragend', endDrag);
      li.addEventListener('dragover', (event) => {
        if (!canReorder || !draggedId || draggedId === c.id) return;
        if (pinned.has(draggedId) !== isPinned) return;
        event.preventDefault();
        if (event.dataTransfer) event.dataTransfer.dropEffect = 'move';
        const rect = li.getBoundingClientRect();
        const after = event.clientY > rect.top + rect.height / 2;
        for (const row of listEl.children) row.classList.remove('drag-over', 'drag-after');
        li.classList.add('drag-over');
        li.classList.toggle('drag-after', after);
      });
      li.addEventListener('dragleave', () => li.classList.remove('drag-over', 'drag-after'));
      li.addEventListener('drop', (event) => {
        event.preventDefault();
        const source = draggedId;
        const position = li.classList.contains('drag-after') ? 'after' : 'before';
        endDrag();
        if (source) reorderCombo(source, c.id, position);
      });

      listEl.append(li);
    }
  }

  function endDrag() {
    draggedId = null;
    document.body?.classList.remove('combo-dragging');
    for (const row of listEl.children) row.classList.remove('dragging', 'drag-over', 'drag-after');
    setTimeout(() => { dragSuppressed = false; }, 0);
  }

  function reorderCombo(sourceId, targetId, position) {
    if (sourceId === targetId || sortMode !== 'manual') return false;
    if (pinned.has(sourceId) !== pinned.has(targetId)) return false;
    const known = combos.map((combo) => combo.id);
    const order = manualOrder.filter((id) => known.includes(id));
    for (const id of known) if (!order.includes(id)) order.push(id);
    const from = order.indexOf(sourceId);
    if (from < 0) return false;
    order.splice(from, 1);
    let to = order.indexOf(targetId);
    if (to < 0) return false;
    if (position === 'after') to += 1;
    order.splice(to, 0, sourceId);
    manualOrder = order;
    if (!storeIdList(COMBO_ORDER_KEY, manualOrder)) {
      ctx.toast.warning('This browser could not save the combo order.');
    }
    renderList();
    return true;
  }

  function switchSort(mode) {
    if (!COMBO_SORTS.has(mode) || mode === sortMode) return;
    sortMode = mode;
    try { localStorage.setItem(COMBO_SORT_KEY, sortMode); } catch {}
    renderList();
  }

  function togglePin(id) {
    if (pinned.has(id)) pinned.delete(id);
    else pinned.add(id);
    if (!storeIdList(COMBO_PINS_KEY, [...pinned])) {
      ctx.toast.warning('This browser could not save pinned combos.');
    }
    renderList();
    focusTile(id, '.pin-btn');
  }

  function renderEmptyDetail() {
    right.classList.add('is-empty');
    const recent = recentCombos();
    const newButton = h('button', { class: 'btn btn-primary', type: 'button' }, 'New combo');
    newButton.addEventListener('click', () => { void startNewEditor(); });
    if (!combos.length) {
      right.replaceChildren(h('div', { class: 'combo-empty' },
        h('p', { class: 'combo-empty-kicker' }, 'Combos'),
        h('h2', {}, 'No combos yet'),
        h('p', {}, 'A combo is a named model. Clients call it like any model, and it resolves to an ordered list of steps.'),
        newButton));
      return;
    }
    right.replaceChildren(h('div', { class: 'combo-empty' },
      h('p', { class: 'combo-empty-kicker' }, 'Combo detail'),
      h('h2', {}, 'Select a combo'),
      h('p', {}, 'Open a route to inspect its steps, live health, and order.'),
      recent.length
        ? h('div', { class: 'combo-recent' },
          h('h3', { class: 'section-label' }, 'Recently used'),
          h('ul', {}, ...recent.map((combo) => h('li', {},
            h('a', { href: comboHref(combo.id) },
              h('span', { class: 'combo-recent-name' }, combo.name || combo.id),
              h('span', { class: 'combo-recent-route mono' }, combo.steps?.[0] ? stepLabel(combo.steps[0]) : 'no steps'))))))
        : h('p', { class: 'combo-empty-note' }, 'No recent activity yet.'),
      newButton));
  }

  function recentCombos() {
    const seen = new Set();
    const result = [];
    const entries = [...activityEntries].sort((a, b) => (Number(b?.started_at) || 0) - (Number(a?.started_at) || 0));
    for (const entry of entries) {
      if (!entry || typeof entry.combo !== 'string') continue;
      const combo = combos.find((c) => c.name === entry.combo || c.id === entry.combo);
      if (!combo || seen.has(combo.id)) continue;
      seen.add(combo.id);
      result.push(combo);
      if (result.length === 3) break;
    }
    return result;
  }

  function closeDrawer() {
    activeEditor?.discard();
    mount.querySelector('.drawer')?.remove();
    activeEditor = null;
  }

  async function confirmDiscardEditor(message) {
    const editor = activeEditor;
    if (!editor?.isDirty()) return true;
    if (closingEditor) return false;
    closingEditor = true;
    try {
      return await ctx.confirm({
        title: 'Leave without saving?',
        message,
        confirmLabel: 'Discard changes',
        cancelLabel: 'Keep editing',
        danger: true,
      });
    } finally {
      closingEditor = false;
    }
  }

  async function requestCloseDrawer() {
    if (!(await confirmDiscardEditor(
      'This combo has unsaved changes. Closing the editor will discard them.'))) return;
    closeDrawer();
  }

  async function startNewEditor() {
    if (!(await confirmDiscardEditor(
      'This combo has unsaved changes. Starting a new combo will discard them.'))) return;
    closeDrawer();
    renderEditor(null, formSlot);
  }

  function drawerShell(title) {
    closeDrawer();
    const head = h('div', { class: 'drawer-head' },
      h('h2', {}, title),
      h('span', { class: 'spacer' }));
    const body = h('div', { class: 'drawer-body' });
    const drawer = h('div', { class: 'drawer', role: 'region', 'aria-label': 'Combo detail' }, head, body);
    drawer.addEventListener('keydown', (e) => {
      if (e.key === 'Escape') { e.preventDefault(); void requestCloseDrawer(); }
    });
    mount.append(drawer);
    return { drawer, head, body };
  }

  async function openEditorDrawer(saved, options = {}) {
    if (!(await confirmDiscardEditor(
      'This combo has unsaved changes. Opening another combo will discard them.'))) return;
    const copy = options.copy === true && saved;
    const title = copy
      ? `Duplicate combo ${saved.name || saved.id}`
      : saved ? `Edit combo ${saved.name || saved.id}` : 'New combo';
    const { drawer, head, body } = drawerShell(title);
    head.append(h('button', {
      class: 'icon-btn', type: 'button', 'aria-label': 'Close combo editor',
      onclick: () => { void requestCloseDrawer(); },
    }, icon('x')));
    renderEditor(saved, body, options);
    if (!body.contains(document.activeElement)) {
      drawer.tabIndex = -1;
      drawer.focus({ preventScroll: true });
    }
  }

  function duplicateComboName(base) {
    const root = `${base || 'combo'}-copy`;
    let name = root;
    let suffix = 2;
    while (combos.some((combo) => combo.name === name)) name = `${root}-${suffix++}`;
    return name;
  }

  function renderSummary(target, combo) {
    target.classList.remove('is-empty');
    const steps = Array.isArray(combo.steps) ? combo.steps : [];
    const firstEnabled = steps.findIndex((step) => step.enabled !== false);
    const statusSlots = new Map();
    const editBtn = h('button', { class: 'btn btn-primary', type: 'button' }, 'Edit combo');
    editBtn.addEventListener('click', () => { void openEditorDrawer(combo); });
    const duplicateBtn = h('button', { class: 'btn', type: 'button' }, 'Duplicate');
    duplicateBtn.addEventListener('click', () => { void openEditorDrawer(combo, { copy: true }); });

    const stepItems = steps.map((step, i) => {
      const statusSlot = h('span', { class: 'combo-step-status' });
      statusSlots.set(i, statusSlot);
      const off = step.enabled === false;
      let role;
      let condition;
      if (off) {
        role = 'disabled';
        condition = 'skipped when this combo compiles';
      } else if (i === firstEnabled) {
        role = combo.strategy === 'reset-aware-priority' ? 'primary · reset-aware' : 'primary';
        condition = 'first enabled step';
      } else if (i < firstEnabled || firstEnabled < 0) {
        role = 'fallback';
        condition = 'used when earlier steps are unavailable';
      } else {
        role = combo.strategy === 'reset-aware-priority' ? 'fallback · reset-aware' : 'fallback';
        condition = combo.strategy === 'reset-aware-priority'
          ? 'skips while its accounts cool down'
          : 'tried when earlier steps fail';
      }
      const extras = [];
      if (step.combo) extras.push(`expands ${step.combo}`);
      if (step.level) extras.push(`runs at ${step.level}`);
      if (step.weight) extras.push(`weight ${step.weight}`);
      if (combo.hedge?.enabled && (combo.hedge.participants ?? []).includes(i)) extras.push('hedge participant');
      return h('li', { class: `combo-step${off ? ' is-off' : ''}` },
        h('span', { class: 'combo-step-num mono', 'aria-hidden': 'true' }, String(i + 1)),
        h('div', { class: 'combo-step-body' },
          h('div', { class: 'combo-step-route' },
            h('span', { class: 'combo-step-ref mono' }, stepLabel(step)),
            !step.combo && step.level
              ? chip(`at ${step.level}`, 'chip-neutral', 'reasoning level this step runs at')
              : null,
            step.combo ? chip('nested combo', 'chip-neutral', `this step expands the steps of ${step.combo}`) : null,
            statusSlot),
          h('div', { class: 'combo-step-sub' },
            h('span', { class: 'combo-role' }, role),
            h('span', { class: 'combo-condition' }, extras.length ? `${condition} · ${extras.join(' · ')}` : condition))));
    });

    const header = h('header', { class: 'combo-detail-head' },
      h('div', { class: 'combo-detail-identity' },
        h('p', { class: 'combo-kicker' }, strategyKicker(combo)),
        h('h2', { class: 'combo-detail-name' }, combo.label || combo.name || combo.id)),
      h('div', { class: 'combo-detail-side' },
        h('div', { class: 'combo-badges' },
          chip(`${steps.length} step${steps.length === 1 ? '' : 's'}`),
          combo.enabled === false ? chip('disabled') : chip('enabled', 'chip-green'),
          combo.hedge?.enabled ? chip('hedged', 'chip-pink', 'hedged race enabled') : null),
        h('div', { class: 'combo-detail-actions' }, duplicateBtn, editBtn)));

    const healthSection = h('section', { class: 'combo-health' });
    target.replaceChildren(
      header,
      h('p', { class: 'combo-purpose' }, comboPurpose(combo)),
      h('section', { class: 'combo-steps-section' },
        h('h3', { class: 'section-label' }, 'Steps · priority order'),
        steps.length
          ? h('ol', { class: 'combo-steps' }, ...stepItems)
          : h('p', { class: 'hint' }, 'This combo has no steps yet, so it cannot route a request.')),
      healthSection);
    renderHealth(healthSection, combo, statusSlots);
  }

  function strategyKicker(combo) {
    const strategy = combo.strategy ?? 'priority';
    if (strategy === 'reset-aware-priority') return 'Combo · reset-aware priority';
    if (strategy === 'round-robin') return 'Combo · round-robin';
    return 'Combo · priority route';
  }

  function comboPurpose(combo) {
    const steps = Array.isArray(combo.steps) ? combo.steps : [];
    const enabled = steps.filter((step) => step.enabled !== false);
    const first = enabled[0] ?? steps[0];
    const enabledCount = enabled.length;
    if (!steps.length) return 'No steps yet. Add a model step or a nested combo before clients can call this name.';
    if (combo.enabled === false) {
      return `Disabled. Clients calling “${combo.name || combo.id}” cannot route through it until the combo is enabled.`;
    }
    if (combo.hedge?.enabled) {
      const participants = Array.isArray(combo.hedge.participants) ? combo.hedge.participants.length : enabledCount;
      const windowMs = Number(combo.hedge.window_ms) || 0;
      return `Hedged race across ${participants || enabledCount} step${(participants || enabledCount) === 1 ? '' : 's'} with a ${windowMs} ms window. The highest-priority participant that answers inside the window wins.`;
    }
    if ((combo.strategy ?? 'priority') === 'round-robin') {
      return `Round-robin route across ${enabledCount} enabled step${enabledCount === 1 ? '' : 's'}. Each call starts at the next step and falls forward through the order from there.`;
    }
    if (combo.strategy === 'reset-aware-priority') {
      return `Reset-aware priority across ${enabledCount} enabled step${enabledCount === 1 ? '' : 's'}, starting with ${first ? stepLabel(first) : '—'}. A step whose accounts are all cooling down drops below usable steps and returns when its quota resets.`;
    }
    return `Priority route across ${enabledCount} enabled step${enabledCount === 1 ? '' : 's'}, starting with ${first ? stepLabel(first) : '—'}. Each later step is a fallback when the ones above it fail.`;
  }

  function statusChip(status) {
    if (!status) return chip('not checked', 'chip-neutral', 'never probed in this session');
    if (status.state === 'checking') return chip('checking…', 'chip-neutral');
    if (status.state === 'ok') return chip(`ok · ${status.ms} ms`, 'chip-green', 'the model answered');
    return chip(`failed · ${status.code ?? status.status}`, 'chip-pink', status.message ?? 'the model did not answer');
  }

  function renderHealth(section, combo, statusSlots) {
    const steps = Array.isArray(combo.steps) ? combo.steps : [];
    const checkable = steps.flatMap((step, index) => {
      const target = step.enabled === false ? null : probeTarget(step);
      return target ? [{ step, index, target }] : [];
    });
    const summary = h('p', { class: 'hint combo-health-summary' });
    const run = h('button', { class: 'btn btn-sm', type: 'button' }, 'Check steps');

    const paint = () => {
      const results = checked.get(combo.id) ?? new Map();
      const answered = checkable.filter(({ index }) => results.get(index)?.state === 'ok');
      const failed = checkable.filter(({ index }) => results.get(index)?.state === 'failed');
      for (const [index, slot] of statusSlots) {
        const step = steps[index];
        if (!step || step.combo || step.enabled === false) {
          slot.replaceChildren();
          continue;
        }
        const status = results.get(index);
        slot.replaceChildren(...(status ? [statusChip(status)] : []));
        slot.title = status?.message ?? '';
      }
      if (!checkable.length) {
        summary.textContent = 'No enabled model steps to check; a step that routes to another combo is checked in that combo.';
      } else if (!results.size) {
        summary.textContent = 'Sends one trivial completion per enabled model step, in order. Nothing runs until you ask.';
      } else if (answered.length) {
        summary.textContent = `${answered.length} of ${checkable.length} answering${failed.length ? `, ${failed.length} failing` : ''}.`;
      } else {
        summary.textContent = `Nothing answered${failed.length ? `: ${failed.map(({ index }) => `step ${index + 1}`).join(', ')}` : ''}.`;
      }
    };

    run.addEventListener('click', async () => {
      if (run.disabled) return;
      run.disabled = true;
      run.textContent = 'Checking…';
      const results = new Map();
      checked.set(combo.id, results);
      try {
        for (const { index, target } of checkable) {
          results.set(index, { state: 'checking' });
          paint();
          const started = performance.now();
          try {
            const answer = await api.post('/api/models/test', {
              provider: target.provider,
              model: target.model,
              prompt: 'Reply with the single word OK.',
            }, { skipAuthRedirect: true });
            results.set(index, {
              state: 'ok',
              ms: Math.round(performance.now() - started),
              answer: answer?.response ?? null,
            });
          } catch (err) {
            results.set(index, {
              state: 'failed',
              status: err?.status ?? 'error',
              code: err?.code ?? 'failed',
              message: err?.message ?? 'the request failed',
            });
          }
          paint();
        }
      } finally {
        run.disabled = false;
        run.textContent = 'Check steps';
      }
    });

    paint();
    section.replaceChildren(
      h('div', { class: 'combo-health-head' },
        h('div', {},
          h('h3', { class: 'section-label' }, 'Live health'),
          summary),
        run));
  }

  function renderEditor(saved, target = right, options = {}) {
    const copy = options.copy === true && saved;
    const isNew = saved === null || Boolean(copy);
    const draft = isNew
      ? (copy ? JSON.parse(JSON.stringify(saved)) : newDraft())
      : JSON.parse(JSON.stringify(saved));
    if (copy) {
      delete draft.id;
      draft.name = duplicateComboName(saved.name || saved.id);
    }
    draft.hedge = {
      enabled: draft.hedge?.enabled ?? false,
      participants: draft.hedge?.participants ?? [],
      count: draft.hedge?.count ?? 3,
      window_ms: draft.hedge?.window_ms ?? 800,
      winner_metric: draft.hedge?.winner_metric ?? 'first-response-byte',
      on_winner_fail: draft.hedge?.on_winner_fail ?? buildWinnerFail('pick-highest-passed'),
      cancel_losers: draft.hedge?.cancel_losers ?? true,
      loser_grace_ms: draft.hedge?.loser_grace_ms ?? 0,
    };
    draft.wf = parseWinnerFail(draft.hedge.on_winner_fail);
    let dirty = false;
    let guard = null;

    function markDirty() {
      if (dirty) return;
      dirty = true;
      guard = () => ctx.confirm({
        title: 'Leave without saving?',
        message: 'This combo has unsaved changes. Leaving will discard them.',
        confirmLabel: 'Leave and discard',
        cancelLabel: 'Stay on this page',
        danger: true,
      });
      ctx.leaveGuard = guard;
    }
    function clearDirty() {
      dirty = false;
      if (guard && ctx.leaveGuard === guard) ctx.leaveGuard = null;
      guard = null;
    }
    activeEditor = { isDirty: () => dirty, discard: clearDirty };

    const title = h('h2', { style: 'text-transform:none;letter-spacing:0;font-size:14px;' },
      copy ? 'Copy details' : isNew ? 'New combo' : `Editing ${saved.name || saved.id}`);
    const nameIn = h('input', { class: 'input mono', type: 'text', 'data-field': 'name', value: draft.name ?? '', placeholder: 'callable model name, e.g. Brains' });
    const labelIn = h('input', { class: 'input', type: 'text', 'data-field': 'label', value: draft.label ?? '' });

    const stratSel = h('select', { class: 'input', 'data-field': 'strategy' });
    for (const [v, lbl] of STRATEGIES) stratSel.append(h('option', { value: v, selected: (draft.strategy ?? 'priority') === v }, lbl));
    const stratHint = h('p', { class: 'hint' });
    stratSel.addEventListener('change', () => { updateStrategyHint(); markDirty(); });

    const stepsOl = h('ol', { class: 'steps' });
    const stepCallout = h('div', { class: 'callout' },
      h('strong', {}, 'This order is your priority order. '),
      'The panel and the router never sort, re-weight or second-guess it: step 1 is tried first, ',
      'and in a hedged race the winner is the highest-priority participant that replied within the window. ',
      'Reorder by dragging a row — the number on the left is the rank.');

    function currentProviders(override) {
      return override !== undefined ? override : (ctx.state.providers ?? providers ?? []);
    }
    function providerChoices(list = currentProviders()) {
      return list.map((p) => ({
        value: p.id,
        label: p.id,
        hint: p.label && p.label !== p.id ? p.label : undefined,
      }));
    }
    function modelChoices(providerId, list = currentProviders()) {
      const provider = list.find((p) => p.id === providerId);
      return (provider?.models ?? []).map((m) => ({
        value: m.id,
        label: m.id,
        hint: m.label && m.label !== m.id ? m.label : undefined,
      }));
    }
    function comboChoices() {
      return combos
        .filter((c) => c.id !== draft.id && c.name !== draft.name)
        .map((c) => ({
          value: c.name || c.id,
          label: c.name || c.id,
          hint: c.name && c.name !== c.id ? c.id : undefined,
        }));
    }

    function stepPickerControls({
      kind = 'model',
      provider = '',
      model = '',
      combo = '',
      note = '',
      kindClass = 'input',
      labels,
      onProviderChange = null,
      onKindChange = null,
      onProvidersLoaded = null,
    }) {
      const kindSel = h('select', { class: kindClass, 'aria-label': labels.kind },
        h('option', { value: 'model', selected: kind !== 'combo' }, 'model'),
        h('option', { value: 'combo', selected: kind === 'combo' }, 'combo'));
      const provSel = createSearchSelect({
        ariaLabel: labels.provider,
        placeholder: 'provider…',
        value: provider,
        emptyText: 'no provider matches',
        onChoose: () => { syncModels(); onProviderChange?.(); },
      });
      const modelSel = createSearchSelect({
        ariaLabel: labels.model,
        placeholder: 'model id',
        value: model,
        emptyText: 'no model matches',
      });
      const comboSel = createSearchSelect({
        ariaLabel: labels.combo,
        placeholder: 'combo name…',
        value: combo,
        emptyText: 'no combo matches',
      });
      const noteIn = h('input', {
        class: 'input', type: 'text', value: note,
        placeholder: 'note (optional)', 'aria-label': labels.note,
      });

      function syncModels(list) {
        modelSel.setOptions(modelChoices(provSel.value(), list));
      }
      function syncKind() {
        const toCombo = kindSel.value === 'combo';
        provSel.el.hidden = toCombo;
        modelSel.el.hidden = toCombo;
        comboSel.el.hidden = !toCombo;
        onKindChange?.(toCombo);
      }

      kindSel.addEventListener('change', syncKind);
      provSel.setOptions(providerChoices());
      comboSel.setOptions(comboChoices());
      syncModels();
      syncKind();

      ctx.loadProviders().then((next) => {
        providers = next ?? providers;
        provSel.setOptions(providerChoices(next));
        comboSel.setOptions(comboChoices());
        syncModels(next);
        onProvidersLoaded?.();
      }).catch(() => {});

      return { kindSel, provSel, modelSel, comboSel, noteIn, syncModels, syncKind };
    }

    const addPicker = stepPickerControls({
      kindClass: 'input add-kind',
      labels: {
        kind: 'What this step routes to',
        provider: 'Provider for new step',
        model: 'Model for new step',
        combo: 'Combo this step routes to',
        note: 'Note for new step (optional)',
      },
    });
    const addBtn = h('button', { class: 'btn', type: 'button' }, 'Add step');
    const addRow = h('div', { class: 'add-step-row' },
      addPicker.kindSel, addPicker.provSel.el, addPicker.modelSel.el, addPicker.comboSel.el, addPicker.noteIn, addBtn);

    addBtn.addEventListener('click', () => {
      const note = addPicker.noteIn.value.trim() || undefined;
      if (addPicker.kindSel.value === 'combo') {
        const combo = addPicker.comboSel.value();
        if (!combo) { ctx.toast.warning('pick a combo for the step'); return; }
        if (combo === draft.name || combo === draft.id) {
          ctx.toast.warning('a combo cannot route to itself');
          return;
        }
        draft.steps.push({ combo, enabled: true, note });
        addPicker.comboSel.setValue('');
        addPicker.noteIn.value = '';
      } else {
        const provider = addPicker.provSel.value();
        const model = addPicker.modelSel.value();
        const problems = [];
        if (!provider) problems.push('pick a provider for the step');
        else if (!currentProviders().some((p) => p.id === provider)) problems.push('pick a provider from the list');
        if (!model) problems.push('enter a model id for the step');
        if (problems.length) { ctx.toast.warning(problems.join(' — ')); return; }
        draft.steps.push({ provider, model, enabled: true, note });
        addPicker.modelSel.setValue('');
        addPicker.noteIn.value = '';
      }
      renderSteps(); renderStableSelect(); renderParticipantSummary();
      markDirty();
    });

    const hedgeToggle = toggle('Enable the hedged race for this combo', { checked: Boolean(draft.hedge?.enabled) });
    const hedgeOn = hedgeToggle.input;
    const stickyWindowInput = h('input', { class: 'input', type: 'number', min: '0', max: '604800', value: draft.sticky_success_window_secs ?? 1800 });
    stickyWindowInput.addEventListener('input', () => markDirty());
    const stickyWindowBox = field('Sticky success window (seconds)', stickyWindowInput, { hint: 'Priority and reset-aware combos. Default 1800s (30 minutes). Combo-wide across callers; inactivity refreshes after a successful response. Set 0 to disable.' });
    const hedgeCount = h('input', { class: 'input', type: 'number', min: '2', max: '255', 'data-field': 'count', value: draft.hedge?.count ?? 3 });
    hedgeCount.addEventListener('input', () => markDirty());
    const hedgeWindow = h('input', { class: 'input', type: 'number', min: '0', 'data-field': 'window_ms', value: draft.hedge?.window_ms ?? 800 });
    hedgeWindow.addEventListener('input', () => markDirty());
    const metricSel = h('select', { class: 'input', 'data-field': 'winner_metric' });
    for (const [v, lbl] of WINNER_METRICS) metricSel.append(h('option', { value: v, selected: (draft.hedge?.winner_metric ?? 'first-response-byte') === v }, lbl));
    const metricHint = h('p', { class: 'hint' });
    metricSel.addEventListener('change', () => { updateMetricHint(); markDirty(); });

    const failSel = h('select', { class: 'input', 'data-field': 'on_winner_fail' });
    for (const [v, lbl] of FAIL_MODES) failSel.append(h('option', { value: v, selected: draft.wf.mode === v }, lbl));
    const failHint = h('p', { class: 'hint' });
    const maxRounds = h('input', { class: 'input', type: 'number', min: '1', max: '255', 'data-field': 'max_rounds', value: draft.wf.maxRounds ?? 2 });
    maxRounds.addEventListener('input', () => markDirty());
    const stableSel = h('select', { class: 'input', 'data-field': 'step' });
    const maxRoundsField = field('Max rounds', maxRounds, { hint: 'Bound for re-run excluding.' });
    const stableField = field('Stable step', stableSel, { hint: 'The on-fail model; need not be a race participant.' });
    failSel.addEventListener('change', () => { draft.wf.mode = failSel.value; renderFailExtras(); updateFailHint(); markDirty(); });
    stableSel.addEventListener('change', () => { draft.wf.step = Number(stableSel.value); markDirty(); });
    const cancelLosersToggle = toggle('Cancel losing requests once the winner is chosen', { checked: draft.hedge?.cancel_losers ?? true });
    const cancelLosers = cancelLosersToggle.input;
    cancelLosers.addEventListener('change', () => markDirty());
    const loserGrace = h('input', { class: 'input', type: 'number', min: '0', 'data-field': 'loser_grace_ms', value: draft.hedge?.loser_grace_ms ?? 0 });
    loserGrace.addEventListener('input', () => markDirty());
    const participantSummary = h('p', { class: 'hint' });

    function renderStableSelect() {
      stableSel.replaceChildren();
      draft.steps.forEach((s, i) => stableSel.append(h('option', { value: String(i), selected: draft.wf.step === i }, `#${i + 1} ${stepLabel(s)}`)));
      stableSel.value = String(draft.wf.step ?? 0);
    }
    function renderFailExtras() {
      maxRoundsField.style.display = draft.wf.mode === 'rerun-excluding' ? '' : 'none';
      stableField.style.display = draft.wf.mode === 'stable-fallback' ? '' : 'none';
    }
    function renderParticipantSummary() {
      const n = (draft.hedge?.participants ?? []).length;
      participantSummary.textContent = n
        ? `${n} step${n === 1 ? '' : 's'} ticked as race participants. Untick all to race the first “count” enabled steps instead.`
        : 'No explicit participants: the first “count” enabled steps enter the race.';
    }

    const hedgeBox = h('fieldset', { class: 'hedge' },
      h('legend', {}, 'Hedged race and sticky success'),
      stickyWindowBox,
      hedgeToggle.row,
      h('p', { class: 'hint', style: 'margin-bottom:8px;' },
        'The window is an eligibility gate, not a stopwatch race: the winner is the highest-priority participant that produced a valid reply within the window. A lower-priority model answering faster does not win; if nobody answers in time, nothing is re-spent.'),
      h('div', { class: 'grid-fields' },
        field('Count', hedgeCount, { hint: 'Participants when none are ticked per-step.' }),
        field('Window (ms)', hedgeWindow, { hint: 'How long higher-priority steps are protected.' })),
      field('Winner metric', metricSel, { hint: null }),
      metricHint,
      field('On winner fail', failSel),
      failHint,
      h('div', { class: 'grid-fields' }, maxRoundsField, stableField),
      cancelLosersToggle.row,
      h('div', { class: 'grid-fields' },
        field('Loser grace (ms)', loserGrace, { hint: '0 = cancel immediately.' })),
      participantSummary,
    );
    hedgeOn.addEventListener('change', () => { hedgeBox.style.opacity = hedgeOn.checked ? '1' : '0.55'; stickyWindowBox.style.opacity = hedgeOn.checked ? '1' : '0.55'; markDirty(); });
    hedgeBox.style.opacity = hedgeOn.checked ? '1' : '0.55';
    renderStableSelect(); renderFailExtras(); renderParticipantSummary();
    updateStrategyHint(); updateMetricHint(); updateFailHint();

    const midSel = h('select', { class: 'input', 'data-field': 'midstream_policy' },
      h('option', { value: 'restart', selected: (draft.midstream_policy ?? 'restart') === 'restart' }, 'restart'),
      h('option', { value: 'terminate', selected: draft.midstream_policy === 'terminate' }, 'terminate'));
    midSel.addEventListener('change', () => markDirty());
    const maxRetries = h('input', { class: 'input', type: 'number', min: '0', 'data-field': 'max_retries', value: draft.max_retries ?? 1 });
    maxRetries.addEventListener('input', () => markDirty());
    const retryDelay = h('input', { class: 'input', type: 'number', min: '0', 'data-field': 'retry_delay_ms', value: draft.retry_delay_ms ?? 0 });
    retryDelay.addEventListener('input', () => markDirty());
    const systemMessage = h('textarea', { class: 'input', rows: '3', 'data-field': 'system_message', placeholder: 'Prepend a system message to every request (optional)' });
    systemMessage.value = draft.system_message ?? '';
    systemMessage.addEventListener('input', () => markDirty());
    const affinityToggle = toggle('Merge identical consecutive messages when translating between dialects', { checked: Boolean(draft.affinity) });
    const affinity = affinityToggle.input;
    affinity.addEventListener('change', () => markDirty());
    const comboEnabledToggle = toggle('Combo enabled', { checked: draft.enabled ?? true });
    const comboEnabled = comboEnabledToggle.input;
    comboEnabled.addEventListener('change', () => markDirty());

    const saveBtn = h('button', { class: 'btn btn-primary', type: 'button' }, isNew ? 'Create combo' : 'Save combo');
    const delBtn = h('button', { class: 'btn btn-danger', type: 'button', disabled: isNew }, 'Delete combo');
    const revertBtn = h('button', { class: 'btn', type: 'button', disabled: isNew }, 'Revert');

    saveBtn.addEventListener('click', async () => {
      clearFieldErrors(editor);
      const problems = [];
      if (!draft.name?.trim()) problems.push({ field: 'name', message: 'the callable name is required — clients will pass it as the model' });
      if (!draft.steps.length) problems.push({ field: 'steps', message: 'a combo needs at least one step' });
      if (draft.steps.some((s) => (s.combo ? !String(s.combo).trim() : (!s.provider || !String(s.model ?? '').trim())))) {
        problems.push({ field: 'steps', message: 'every step needs a provider and a model id, or a combo' });
      }
      if (draft.wf.mode === 'stable-fallback' && !(draft.wf.step >= 0 && draft.wf.step < draft.steps.length)) {
        problems.push({ field: 'step', message: 'the stable step must point at one of this combo\u2019s steps' });
      }
      if (problems.length) { applyFieldErrors(editor, { message: 'Fix these before saving.', details: problems }); return; }

      saveBtn.disabled = true;
      saveBtn.textContent = 'Saving…';
      const payload = {
        ...draft,
        name: draft.name.trim(),
        sticky_success_window_secs: stickyWindowInput.value.trim() === '' ? 1800 : (Number(stickyWindowInput.value) || 0),
        steps: draft.steps.map((s) => {
          const step = { ...s, note: s.note || undefined };
          if (step.combo) {
            delete step.provider;
            delete step.model;
            delete step.level;
            delete step.accounts;
          }
          return step;
        }),
        hedge: {
          enabled: hedgeOn.checked,
          participants: draft.hedge.participants ?? [],
          count: Number(hedgeCount.value) || 3,
          window_ms: Number(hedgeWindow.value) || 0,
          winner_metric: metricSel.value,
          on_winner_fail: buildWinnerFail(draft.wf.mode, { maxRounds: Number(maxRounds.value), step: Number(stableSel.value) }),
          cancel_losers: cancelLosers.checked,
          loser_grace_ms: Number(loserGrace.value) || 0,
        },
        strategy: stratSel.value,
        midstream_policy: midSel.value,
        max_retries: Number(maxRetries.value) || 0,
        system_message: systemMessage.value.trim() || undefined,
        retry_delay_ms: Number(retryDelay.value) || 0,
        affinity: affinity.checked,
        enabled: comboEnabled.checked,
      };
      delete payload.wf;

      let created;
      try {
        if (isNew) created = await api.post('/api/combos', payload);
        else await api.put(`/api/combos/${encodeURIComponent(saved.id)}`, payload);
      } catch (err) {
        applyFieldErrors(editor, err);
        if (!err.details?.length) ctx.toast.error('Could not save the combo', err);
        saveBtn.disabled = false;
        saveBtn.textContent = isNew ? 'Create combo' : 'Save combo';
        return;
      }

      ctx.toast.success(`Combo ${payload.name} ${isNew ? 'created' : 'saved'}.`);
      clearDirty();
      closeDrawer();
      try {
        await refreshCombos();
        if (!isNew) {
          const found = combos.find((combo) => combo.id === selectedId);
          if (found) renderSummary(right, found);
        }
        ctx.navigate(isNew ? `#/combos/${encodeURIComponent(created?.id ?? payload.name)}` : '#/combos');
      } catch {
        ctx.toast.warning('Combo saved. Refresh the list to see the update.');
      }
    });

    delBtn.addEventListener('click', async () => {
      const ok = await ctx.confirm({
        title: `Delete combo “${saved.name || saved.id}”?`,
        message: 'Clients calling this model name will get “model not found”.',
        confirmLabel: 'Delete combo',
      });
      if (!ok) return;
      try {
        await api.del(`/api/combos/${encodeURIComponent(saved.id)}`);
      } catch (err) {
        ctx.toast.error('Delete failed', err);
        return;
      }
      ctx.toast.success('Combo deleted.');
      clearDirty();
      closeDrawer();
      try {
        await refreshCombos();
        if (selectedId === saved.id) selectedId = combos[0]?.id ?? null;
        if (selectedId) {
          const found = combos.find((c) => c.id === selectedId);
          if (found) renderSummary(right, found);
        } else {
          renderEmptyDetail();
        }
        ctx.navigate('#/combos');
      } catch {
        ctx.toast.warning('Combo deleted. Refresh the list to see the update.');
      }
    });

    revertBtn.addEventListener('click', () => { clearDirty(); renderEditor(saved, target); });

    async function refreshCombos() {
      combos = extractList(await api.get('/api/combos'), 'combos');
      renderList();
      count.textContent = `${combos.length} combo${combos.length === 1 ? '' : 's'}`;
    }

    const editor = h('form', { class: 'combo-editor', onsubmit: (e) => e.preventDefault() },
      title,
      isNew ? null : h('p', { class: 'hint mono', style: 'margin-top:-4px;' }, `id: ${saved.id}`),
      h('div', { class: 'grid-fields' },
        field('Name — the model clients call', nameIn, { hint: 'A combo is a named model: there is no special endpoint or syntax.' }),
        field('Label (display only)', labelIn)),
      field('Strategy', stratSel),
      stratHint,
      h('fieldset', { class: 'plain' },
        h('legend', {}, 'Steps — priority order, never sorted'),
        stepCallout,
        stepsOl,
        addRow),
      hedgeBox,
      h('fieldset', { class: 'plain' },
        h('legend', {}, 'Delivery'),
        field('Midstream policy', midSel, { hint: 'restart: if the winner disconnects mid-stream, restart the request from the beginning at an SSE event boundary (the client sees a restart marker). terminate: end the request. Both refuse to splice mid tool_calls.' }),
        h('div', { class: 'grid-fields' },
          field('Max retries', maxRetries, { hint: 'Retries of a failing step before falling to the next one.' }),
          field('Retry delay (ms)', retryDelay)),
        field('System message', systemMessage, { hint: 'Prepended to every request on this combo, ahead of anything the client already sent. Left empty, nothing is added.' }),
        affinityToggle.row,
        comboEnabledToggle.row),
      h('div', { class: 'dialog-actions' }, isNew ? null : revertBtn, isNew ? null : delBtn, saveBtn),
    );

    nameIn.addEventListener('input', () => { draft.name = nameIn.value; markDirty(); });
    labelIn.addEventListener('input', () => { draft.label = labelIn.value; markDirty(); });

    target.replaceChildren(editor);
    renderSteps();
    if (isNew) nameIn.focus();

    function renderSteps() {
      stepsOl.replaceChildren();
      if (!draft.steps.length) {
        stepsOl.append(h('li', {}, emptyState('No steps yet.', 'Add the first step below — it becomes priority #1.')));
        return;
      }
      draft.steps.forEach((step, i) => {
        const pos = h('span', { class: 'step-pos' }, String(i + 1));
        const ref = h('span', { class: 'step-ref mono' }, stepLabel(step));

        const selectionPool = stepProvider(step, providers)?.accounts;
        const pool = Array.isArray(selectionPool) ? selectionPool : [];
        const selection = stepAccountSelection(step.accounts, pool);
        const accountsChip = selection.all ? null : chip(
          `${selection.selected.length} of ${pool.length} accounts`,
          selection.missing.length ? 'chip-red' : 'chip-neutral',
          `${describeAccountSelection(step.accounts, pool)}; edit the step to change it`,
        );

        const race = h('input', {
          type: 'checkbox', 'aria-label': `Step ${i + 1} races (hedged participant)`,
        });
        race.checked = (draft.hedge.participants ?? []).includes(i);
        race.addEventListener('change', () => {
          draft.hedge.participants = toggleParticipant(draft.hedge.participants, i);
          renderParticipantSummary();
          markDirty();
        });

        const on = h('input', { type: 'checkbox', 'aria-label': `Step ${i + 1} enabled` });
        on.checked = step.enabled !== false;
        on.addEventListener('change', () => { draft.steps[i].enabled = on.checked; markDirty(); });

        let levelSelect = null;
        if (!step.combo) {
          const stepMeta = stepModel(step, providers);
          const stepProviderEntry = stepProvider(step, providers);
          const offered = modelLevels(stepMeta, stepProviderEntry);
          const ceiling = offered[offered.length - 1];
          const sendable = providerLevels(stepProviderEntry, stepMeta);
          const levelOptions = [h('option', { value: '' }, 'model default')];
          for (const level of sendable) {
            levelOptions.push(h('option', {
              value: level,
              selected: step.level === level,
            }, offered.includes(level) ? level : `${level} → ${ceiling ?? 'no reasoning'}`));
          }
          if (step.level && !sendable.includes(step.level)) {
            levelOptions.push(h('option', {
              value: step.level, selected: true,
            }, `${step.level} → unsendable on this provider`));
          }
          levelSelect = h('select', {
            class: 'input step-level',
            'aria-label': `Reasoning level for step ${i + 1}`,
            title: 'Reasoning level this step runs at',
          }, ...levelOptions);
          levelSelect.addEventListener('change', () => {
            if (levelSelect.value) draft.steps[i].level = levelSelect.value;
            else delete draft.steps[i].level;
            markDirty();
          });
        }

        const edit = h('button', { class: 'icon-btn', type: 'button', 'aria-label': `Edit step ${i + 1}` }, icon('pencil'));
        edit.addEventListener('click', () => renderStepEdit(i));

        const del = h('button', { class: 'icon-btn danger', type: 'button', 'aria-label': `Remove step ${i + 1}` }, icon('x'));
        del.addEventListener('click', () => {
          draft.steps.splice(i, 1);
          draft.hedge.participants = (draft.hedge.participants ?? [])
            .filter((p) => p !== i).map((p) => (p > i ? p - 1 : p));
          if (draft.wf.step === i) draft.wf.step = 0;
          else if (draft.wf.step > i) draft.wf.step -= 1;
          renderSteps(); renderStableSelect(); renderParticipantSummary();
          markDirty();
        });

        const li = h('li', { class: 'step-row', draggable: 'true', 'data-idx': String(i), tabindex: '-1' },
          pos,
          h('span', { class: 'icon-btn', 'aria-hidden': 'true', title: 'Drag to reorder' }, icon('grip')),
          ref,
          accountsChip,
          levelSelect,
          h('label', { class: 'step-flag' }, race, 'race'),
          h('label', { class: 'step-flag' }, on, 'on'),
          edit, del);

        li.addEventListener('dragstart', (e) => {
          e.dataTransfer.setData('text/plain', String(i));
          e.dataTransfer.effectAllowed = 'move';
          li.classList.add('dragging');
        });
        li.addEventListener('dragend', () => li.classList.remove('dragging'));
        li.addEventListener('dragover', (e) => { e.preventDefault(); li.classList.add('drag-over'); });
        li.addEventListener('dragleave', () => li.classList.remove('drag-over'));
        li.addEventListener('drop', (e) => {
          e.preventDefault();
          li.classList.remove('drag-over');
          const raw = e.dataTransfer.getData('text/plain');
          if (!/^\d+$/.test(raw)) return;
          const from = Number(raw);
          if (Number.isInteger(from)) doMove(from, i);
        });

        stepsOl.append(li);
      });
    }

    function renderStepEdit(i) {
      const li = stepsOl.querySelector(`li[data-idx="${i}"]`);
      if (!li) return;
      const step = draft.steps[i];
      let chosen = Array.isArray(step.accounts)
        ? step.accounts.map((sel) => String(sel ?? '').trim()).filter(Boolean)
        : [];
      const accountsBox = h('div', { class: 'step-accounts' });

      const picker = stepPickerControls({
        kind: step.combo ? 'combo' : 'model',
        provider: step.provider ?? '',
        model: step.model ?? '',
        combo: step.combo ?? '',
        note: step.note ?? '',
        labels: {
          kind: `What step ${i + 1} routes to`,
          provider: `Provider for step ${i + 1}`,
          model: `Model for step ${i + 1}`,
          combo: `Combo for step ${i + 1}`,
          note: `Note for step ${i + 1}`,
        },
        onProviderChange: () => {
          const pool = providerAccounts();
          chosen = chosen.filter((sel) => pool.some((account) => selectorNames(sel, account)));
          drawAccounts();
        },
        onKindChange: (toCombo) => { accountsBox.hidden = toCombo; },
        onProvidersLoaded: () => drawAccounts(),
      });

      function providerAccounts() {
        const provider = currentProviders().find((entry) => entry.id === picker.provSel.value());
        return Array.isArray(provider?.accounts) ? provider.accounts : [];
      }

      function drawAccounts() {
        const pool = providerAccounts();
        const selection = stepAccountSelection(chosen, pool);
        const rows = pool.map((account) => {
          const box = h('input', {
            type: 'checkbox',
            'aria-label': `Use account ${account.label || account.identity || account.id} in step ${i + 1}`,
          });
          box.checked = chosen.some((sel) => selectorNames(sel, account));
          box.addEventListener('change', () => {
            if (box.checked) {
              if (!chosen.some((sel) => selectorNames(sel, account))) chosen = [...chosen, String(account.id ?? '')];
            } else {
              chosen = chosen.filter((sel) => !selectorNames(sel, account));
            }
            drawAccounts();
          });
          const owner = account.owner;
          return h('label', { class: 'checkbox-row' },
            box,
            h('span', {}, account.label || account.identity || account.id),
            h('span', { class: 'hint mono' }, account.id ?? ''),
            owner ? chip(owner, 'chip-neutral') : null);
        });
        const clear = h('button', { class: 'btn btn-sm', type: 'button' }, 'Use every account');
        clear.disabled = chosen.length === 0;
        clear.addEventListener('click', () => { chosen = []; drawAccounts(); });

        accountsBox.replaceChildren(
          h('div', { class: 'step-accounts-head' },
            h('strong', {}, 'Accounts this step may use'),
            chip(selection.all ? 'every account' : `${selection.selected.length} of ${pool.length}`, 'chip-neutral'),
            clear),
          ...(pool.length
            ? rows
            : [h('p', { class: 'hint' }, 'This provider has no accounts yet, so the step has nothing to choose between.')]),
          h('p', { class: 'hint' }, selection.all
            ? 'Nothing ticked means every account, including any added later.'
            : 'Only the ticked accounts may serve this step; an account added later is not included.'),
          ...(selection.missing.length
            ? [h('p', { class: 'form-errors' },
              `No account of this provider matches ${selection.missing.map((name) => JSON.stringify(name)).join(', ')}.`)]
            : []),
        );
        accountsBox.hidden = picker.kindSel.value === 'combo';
      }

      drawAccounts();
      const done = h('button', { class: 'btn btn-sm btn-primary', type: 'button' }, 'Done');
      done.addEventListener('click', () => {
        const note = picker.noteIn.value.trim() || undefined;
        if (picker.kindSel.value === 'combo') {
          const combo = picker.comboSel.value();
          if (!combo) { ctx.toast.warning('pick a combo for the step'); return; }
          if (combo === draft.name || combo === draft.id) {
            ctx.toast.warning('a combo cannot route to itself');
            return;
          }
          draft.steps[i] = { combo, enabled: step.enabled !== false, note };
        } else {
          const provider = picker.provSel.value();
          const model = picker.modelSel.value();
          if (!provider) { ctx.toast.warning('pick a provider for the step'); return; }
          if (!model) { ctx.toast.warning('enter a model id for the step'); return; }
          const next = { ...step, provider, model, note };
          delete next.combo;
          if (chosen.length) next.accounts = [...chosen];
          else delete next.accounts;
          draft.steps[i] = next;
        }
        renderSteps(); renderStableSelect();
        markDirty();
      });
      li.replaceChildren(h('div', { class: 'step-edit-wrap' },
        h('div', { class: 'step-edit' },
          h('span', { class: 'step-pos' }, String(i + 1)),
          picker.kindSel, picker.provSel.el, picker.modelSel.el, picker.comboSel.el, picker.noteIn, done),
        accountsBox));
      (picker.kindSel.value === 'combo' ? picker.comboSel : picker.modelSel).input.focus();
    }

    function doMove(from, to) {
      if (!Number.isInteger(from) || from < 0 || from >= draft.steps.length) return;
      if (to < 0 || to >= draft.steps.length || from === to) return;
      draft.steps = moveStep(draft.steps, from, to);
      draft.hedge.participants = remapParticipants(draft.hedge.participants, from, to);
      draft.wf.step = remapIndex(draft.wf.step, from, to);
      renderSteps(); renderStableSelect(); renderParticipantSummary();
      stepsOl.querySelector(`li[data-idx="${to}"]`)?.focus();
      markDirty();
    }

    function updateStrategyHint() { stratHint.textContent = STRATEGIES.find(([v]) => v === stratSel.value)?.[2] ?? ''; }
    function updateMetricHint() { metricHint.textContent = WINNER_METRICS.find(([v]) => v === metricSel.value)?.[2] ?? ''; }
    function updateFailHint() { failHint.textContent = FAIL_MODES.find(([v]) => v === draft.wf.mode)?.[2] ?? ''; }
  }

  function newDraft() {
    return {
      name: '',
      label: '',
      steps: [],
      strategy: 'priority',
      hedge: {
        enabled: false,
        participants: [],
        count: 3,
        window_ms: 800,
        winner_metric: 'first-response-byte',
        on_winner_fail: buildWinnerFail('pick-highest-passed'),
        cancel_losers: true,
        loser_grace_ms: 0,
      },
      midstream_policy: 'restart',
      max_retries: 1,
      retry_delay_ms: 0,
      system_message: null,
      affinity: true,
      enabled: true,
    };
  }
}
