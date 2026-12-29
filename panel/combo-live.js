import { api as defaultApi } from './api.js';
import { createPoller } from './poll.js';

export function comboAgeLabel(startedAt, now = Date.now()) {
  if (startedAt === null || startedAt === undefined || startedAt === '') return 'unknown age';
  const t = Number(startedAt);
  if (!Number.isFinite(t)) return 'unknown age';
  const secs = Math.max(0, Math.round((now - t) / 1000));
  if (secs < 1) return 'just now';
  if (secs < 60) return `${secs}s ago`;
  if (secs < 3600) return `${Math.floor(secs / 60)}m ago`;
  if (secs < 86400) return `${Math.floor(secs / 3600)}h ago`;
  return `${Math.floor(secs / 86400)}d ago`;
}

export function comboActivityView(payload, { now = Date.now(), unreachable = false } = {}) {
  if (unreachable) {
    return {
      state: 'unreachable',
      combo: '',
      step: '',
      route: '',
      status: 'control plane unreachable',
      title: 'The panel could not ask the relay for combo activity.',
    };
  }

  const entries = Array.isArray(payload?.entries) ? payload.entries.filter(usable) : [];
  if (entries.length === 0) {
    return {
      state: 'empty',
      combo: '',
      step: '',
      route: '',
      status: 'no combo activity yet',
      title: 'No combo request has been served since the relay started.',
    };
  }

  const live = entries.find((entry) => entry.finished_at == null && entry.outcome == null) ?? null;
  const shown = live ?? entries[0];
  const route = shown.step;
  return {
    state: live ? 'live' : 'recent',
    combo: shown.combo,
    step: shown.step,
    route,
    status: live ? 'live' : comboAgeLabel(shown.started_at, now),
    title: live
      ? `Serving ${shown.combo}: ${route}`
      : `Last combo decision: ${shown.combo}: ${route}`,
  };
}

function reportable(entry) {
  if (!entry || typeof entry.combo !== 'string' || !entry.combo) return false;
  if (typeof entry.step === 'string' && entry.step) return true;
  return entry.finished_at == null && entry.outcome == null;
}

export function recentCombos(payload, { now = Date.now(), windowMs = 5 * 60_000 } = {}) {
  const entries = Array.isArray(payload?.entries) ? payload.entries.filter(reportable) : [];
  const seen = new Map();
  for (const entry of entries) {
    const startedAt = Number(entry.started_at);
    if (!Number.isFinite(startedAt)) continue;
    const live = entry.finished_at == null && entry.outcome == null;
    if (!live && startedAt > now + 60_000) continue;
    if (!live && now - startedAt > windowMs) continue;
    const current = seen.get(entry.combo);
    if (!current) {
      seen.set(entry.combo, {
        combo: entry.combo,
        step: entry.step,
        count: 1,
        lastStartedAt: startedAt,
        live,
        liveStartedAt: live ? startedAt : null,
        stepStartedAt: startedAt,
      });
      continue;
    }
    current.count += 1;
    if (startedAt > current.lastStartedAt) current.lastStartedAt = startedAt;
    if (live) {
      current.live = true;
      if (current.liveStartedAt === null || startedAt > current.liveStartedAt) {
        current.liveStartedAt = startedAt;
        current.step = entry.step;
      }
    } else if (current.liveStartedAt === null && startedAt > current.stepStartedAt) {
      current.step = entry.step;
      current.stepStartedAt = startedAt;
    }
  }
  const rows = [...seen.values()];
  for (const row of rows) {
    delete row.liveStartedAt;
    delete row.stepStartedAt;
  }
  return rows.sort((a, b) =>
    (Number(b.live) - Number(a.live))
    || (b.lastStartedAt - a.lastStartedAt)
    || a.combo.localeCompare(b.combo));
}

export function comboActivityIndex(combos, entries) {
  const list = Array.isArray(combos) ? combos : [];
  const index = new Map();
  for (const entry of Array.isArray(entries) ? entries : []) {
    if (!entry || typeof entry.combo !== 'string') continue;
    const combo = list.find((c) => c && (c.name === entry.combo || c.id === entry.combo));
    if (!combo) continue;
    const current = index.get(combo.id)
      ?? { live: false, last: 0, step: undefined, liveStartedAt: null };
    const started = Number(entry.started_at);
    if (entry.finished_at == null && entry.outcome == null) {
      current.live = true;
      if (current.liveStartedAt === null || !Number.isFinite(current.liveStartedAt)
        || (Number.isFinite(started) && started > current.liveStartedAt)) {
        current.liveStartedAt = started;
        current.step = entry.step;
      }
    }
    if (Number.isFinite(started)) current.last = Math.max(current.last, started);
    index.set(combo.id, current);
  }
  for (const state of index.values()) delete state.liveStartedAt;
  return index;
}

const NO_STEPS = 'no steps configured';

function configuredStepRoute(step) {
  const provider = typeof step?.provider === 'string' ? step.provider.trim() : '';
  const model = typeof step?.model === 'string' ? step.model.trim() : '';
  return provider && model ? `${provider}/${model}` : '';
}

export function comboRoutePreview(combo, recent = null) {
  const steps = Array.isArray(combo?.steps) ? combo.steps : [];
  const firstStep = steps.find((step) => step?.enabled) ?? steps[0];
  const configuredRoute = configuredStepRoute(firstStep);
  const servedRoute = typeof recent?.step === 'string' ? recent.step.trim() : '';
  const serving = Boolean(servedRoute);
  const live = Boolean(recent?.live);
  const route = serving ? servedRoute : (configuredRoute || NO_STEPS);
  const title = serving
    ? (live ? `Serving now: ${route}` : `Served recently: ${route}`)
    : (live ? 'Serving now: step not reported' : `Starts at: ${route}`);
  return {
    route,
    live,
    source: serving ? 'serving' : 'starts-at',
    title,
  };
}

function usable(entry) {
  return Boolean(
    entry
    && typeof entry.combo === 'string' && entry.combo
    && typeof entry.step === 'string' && entry.step,
  );
}

export function startComboLive({
  api = defaultApi,
  doc = document,
  win = window,
  intervalMs = 1500,
  now = () => Date.now(),
} = {}) {
  const mount = doc.getElementById('combo-live');
  const announcer = doc.getElementById('combo-live-announce');
  let announced = null;
  const empty = doc.createElement('span');
  empty.className = 'combo-live-empty';
  const link = doc.createElement('a');
  link.className = 'combo-live-link';
  const head = doc.createElement('div');
  head.className = 'combo-live-head';
  const combo = doc.createElement('span');
  combo.className = 'combo-live-combo';
  const status = doc.createElement('span');
  status.className = 'sr-only';
  const route = doc.createElement('div');
  route.className = 'combo-live-route';
  head.append(combo, status);
  link.append(head, route);

  function announce(view) {
    if (!announcer) return;
    const text = view.state === 'live'
      ? `${view.combo}: ${view.route} is live`
      : view.state === 'recent'
        ? `last combo decision ${view.combo}: ${view.route}`
        : view.status;
    if (text === announced) return;
    announced = text;
    announcer.textContent = text;
  }

  function paint(view) {
    if (!mount) return;
    announce(view);
    mount.dataset.state = view.state;
    if (view.state === 'empty' || view.state === 'unreachable') {
      if (empty.textContent !== view.status) empty.textContent = view.status;
      empty.title = view.title;
      if (mount.children[0] !== empty) mount.replaceChildren(empty);
      return;
    }
    if (combo.textContent !== view.combo) {
      combo.textContent = view.combo;
      combo.title = view.combo;
      link.href = `#/combos/${encodeURIComponent(view.combo)}`;
    }
    link.title = view.title;
    link.setAttribute('aria-label', view.state === 'live'
      ? `${view.combo}, live at ${view.route}. Open combo.`
      : `${view.combo}, last step ${view.route}, ${view.status}. Open combo.`);
    if (status.textContent !== view.status) status.textContent = view.status;
    if (route.textContent !== view.route) route.textContent = view.route;
    route.title = `${view.combo}: ${view.route}`;
    if (mount.children[0] !== link) mount.replaceChildren(link);
  }

  async function tick() {
    try {
      paint(comboActivityView(await api.get('/api/activity'), { now: now() }));
    } catch {
      paint(comboActivityView(null, { unreachable: true }));
    }
  }

  const poller = createPoller({ tick, intervalMs, doc, win });

  return {
    start() { if (mount) poller.start(); },
    stop: poller.stop,
    get running() { return poller.running; },
    paint,
  };
}
