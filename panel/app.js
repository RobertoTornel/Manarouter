import { api, ApiError, onUnauthorized } from './api.js';
import { h, clear, errorBlock, spinner } from './dom.js';
import { createPoller } from './poll.js';
import { createToasts } from './toast.js';
import { confirmDialog, promptDialog, secretKeyDialog } from './dialog.js';
import { extractList, portsDirty, describePortChange, formatUptime } from './format.js';

import { renderLogin } from './view-login.js';
import { renderOverview } from './view-overview.js';
import { startComboLive } from './combo-live.js';

const state = {
  session: null,
  health: null,
  ports: null,
  providers: null,
  restarting: false,
};

const toast = createToasts(document.getElementById('toasts'));

let providersSeq = 0;
async function loadProviders(force = false) {
  if (!force && state.providers) return state.providers;
  if (state.providersPromise && !force) return state.providersPromise;
  const seq = ++providersSeq;
  state.providersPromise = api.get('/api/providers')
    .then((data) => {
      const list = extractList(data, 'providers');
      if (seq === providersSeq) state.providers = list;
      return list;
    })
    .finally(() => { if (seq === providersSeq) state.providersPromise = null; });
  return state.providersPromise;
}

const healthSubs = new Set();
function emitHealth() {
  for (const cb of healthSubs) {
    try { cb(state.health); } catch (err) { console.error('health subscriber failed', err); }
  }
}

let healthSeq = 0;
async function refreshHealth() {
  const seq = ++healthSeq;
  const previous = state.health?.snapshot?.digest ?? null;
  let health = null;
  try {
    health = await api.get('/api/health');
  } catch {
    health = null;
  }
  if (seq !== healthSeq) return;
  state.health = health;
  if ((state.health?.snapshot?.digest ?? null) !== previous) state.providers = null;
  updateHealthPill();
  updateSidebarMeta();
  emitHealth();
}

async function refreshPorts() {
  try {
    state.ports = await api.get('/api/ports');
  } catch {
    state.ports = null;
  }
  updateBanner();
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function restartFlow() {
  if (state.restarting) return;
  const ok = await confirmDialog(dialogRoot, {
    title: 'Restart the panel?',
    message: 'The panel service will restart and reconnect automatically.',
    confirmLabel: 'Restart',
    danger: false,
  });
  if (!ok || state.restarting) return;

  state.restarting = true;
  updateHealthPill();
  updateBanner();
  try {
    await api.post('/api/restart');
  } catch (err) {
    if (!(err instanceof ApiError && (err.status === 0 || err.status >= 500))) {
      state.restarting = false;
      updateHealthPill();
      updateBanner();
      toast.error('Restart failed', err);
      return;
    }
  }

  let back = null;
  for (let i = 0; i < 30 && !back; i++) {
    await sleep(1000);
    try { back = await api.get('/api/health'); } catch {}
  }

  state.restarting = false;
  if (back) {
    state.health = back;
    toast.success('Restart complete.');
    await Promise.allSettled([refreshPorts(), loadProviders(true), refreshHealth()]);
    renderRoute();
  } else {
    updateHealthPill();
    updateBanner();
    toast.warning('The control plane has not answered for 30 s. It may still be restarting — check the process log.');
  }
}

async function confirmLeaveGuard() {
  const guard = ctx.leaveGuard;
  if (!guard) return true;
  let leave = false;
  try { leave = Boolean(await guard()); } catch { leave = false; }
  if (!leave) return false;
  if (ctx.leaveGuard === guard) ctx.leaveGuard = null;
  return true;
}

const ctx = {
  state,
  leaveGuard: null,
  toast,
  confirm: (opts) => confirmDialog(dialogRoot, opts),
  prompt: (opts) => promptDialog(dialogRoot, opts),
  secretKey: (opts) => secretKeyDialog(dialogRoot, opts),
  navigate: async (hash) => {
    if (!hash || hash === location.hash) return;
    if (!ctx.leaveGuard) { location.hash = hash; return; }
    if (navigationInFlight) return;
    navigationInFlight = true;
    try {
      if (!(await confirmLeaveGuard())) return;
      location.hash = hash;
    } finally {
      navigationInFlight = false;
    }
  },
  loadProviders,
  refreshPorts,
  refreshHealth,
  restartFlow,
  onHealth: (cb) => {
    healthSubs.add(cb);
    if (state.health) cb(state.health);
    return () => healthSubs.delete(cb);
  },
};

const shell = document.getElementById('shell');
const loginRoot = document.getElementById('login-root');
const mainEl = document.getElementById('main');
const dialogRoot = document.getElementById('dialog-root');
const drawerRoot = document.getElementById('drawer-root');
const bannerSlot = document.getElementById('banner-slot');

const comboLive = startComboLive({ api });

function showLogin(notice = null) {
  poller.stop();
  comboLive.stop();
  ctx.leaveGuard = null;
  shell.hidden = true;
  loginRoot.hidden = false;
  clear(loginRoot);
  if (notice) toast.info(notice);
  renderLogin(loginRoot, {
    toast,
    onSuccess: async () => {
      try {
        state.session = await api.get('/api/session');
      } catch {
        state.session = { authenticated: true, password_required: true };
      }
      await enterApp();
    },
  });
  const first = loginRoot.querySelector('input');
  if (first) first.focus();
}

async function enterApp() {
  loginRoot.hidden = true;
  clear(loginRoot);
  shell.hidden = false;
  if (!location.hash) history.replaceState(null, '', '#/overview');
  renderRoute();
  await Promise.all([refreshHealth(), refreshPorts(), refreshUpdateButton()]);
  poller.start();
  comboLive.start();
}

let cachedUpdateStatus = null;
async function refreshUpdateButton() {
  const btn = document.getElementById('topbar-update');
  if (!btn) return;
  try {
    const st = await api.get('/api/updates/status');
    cachedUpdateStatus = st;
    if (st && st.enabled && st.update_available && st.latest_version) {
      btn.textContent = `Update to ${st.latest_version}`;
      btn.hidden = false;
    } else {
      btn.hidden = true;
    }
  } catch {
    btn.hidden = true;
  }
}

const ROUTES = [
  { id: 'overview', re: /^#\/overview$/, title: 'Overview', render: renderOverview },
  { id: 'providers', re: /^#\/providers$/, title: 'Providers', load: () => import('./view-providers.js').then((view) => view.renderProviders) },
  { id: 'accounts', re: /^#\/accounts$/, title: 'Accounts', load: () => import('./view-accounts.js').then((view) => view.renderAccounts) },
  { id: 'combos', re: /^#\/combos(?:\/(.+))?$/, title: 'Combos', load: () => import('./view-combos.js').then((view) => view.renderCombos) },
  { id: 'keys', re: /^#\/keys$/, title: 'Keys', load: () => import('./view-keys.js').then((view) => view.renderKeys) },
  { id: 'aliases', re: /^#\/aliases$/, title: 'Aliases', load: () => import('./view-aliases.js').then((view) => view.renderAliases) },
  { id: 'models', re: /^#\/models$/, title: 'Models', load: () => import('./view-models.js').then((view) => view.renderModels) },
  { id: 'quota', re: /^#\/quota$/, title: 'Quota', load: () => import('./view-quota.js').then((view) => view.renderQuota) },
  { id: 'settings', re: /^#\/settings$/, title: 'Settings', load: () => import('./view-settings.js').then((view) => view.renderSettings) },
  { id: 'peers', re: /^#\/peers$/, title: 'Peers', load: () => import('./view-peers.js').then((view) => view.renderPeers) },
  { id: 'proxies', re: /^#\/proxies$/, title: 'Proxies', load: () => import('./view-proxies.js').then((view) => view.renderProxies) },
  { id: 'docs', re: /^#\/docs(?:\/(.+))?$/, title: 'Documentation', load: () => import('./view-docs.js').then((view) => view.renderDocs) },
  { id: 'gpu-rentals', re: /^#\/gpu-rentals(?:\/(.+))?$/, title: 'GPU rentals', load: () => import('./view-gpu-rentals.js').then((view) => view.render) },
];

let routeSeq = 0;
let renderedHash = null;
let navigationInFlight = false;
let navigationRequestedAgain = false;

function currentHash() {
  return location.hash || '#/overview';
}

function renderRoute() {
  const gate = !state.session?.authenticated && state.session?.password_required;
  if (gate) { showLogin(); return; }

  const seq = ++routeSeq;
  healthSubs.clear();
  clear(drawerRoot);

  let hash = currentHash();
  let route = ROUTES.find((r) => r.re.test(hash));
  if (!route) {
    hash = '#/overview';
    history.replaceState(null, '', hash);
    route = ROUTES[0];
  }
  renderedHash = hash;
  const m = hash.match(route.re);
  let param = null;
  if (m && m[1]) {
    try { param = decodeURIComponent(m[1]); } catch { param = m[1]; }
  }

  document.title = `Manarouter — ${route.title}`;
  for (const a of navLinks) {
    if (a.dataset.route === route.id) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  }

  const head = h('header', { class: 'page-head' },
    h('h1', { class: 'page-title' }, route.title));
  const view = h('div', { class: 'route-view' },
    h('div', { class: 'toolbar' }, spinner(), h('span', { class: 'count' }, 'Loading…')));
  mainEl.replaceChildren(head, view);
  Promise.resolve(route.load?.() ?? route.render).then((render) => {
    if (seq === routeSeq && !shell.hidden) return render(view, ctx, param);
  }).catch((err) => {
    if (seq !== routeSeq || shell.hidden) return;
    clear(view);
    const box = errorBlock(err);
    const retry = h('button', { class: 'btn', type: 'button' }, 'Retry');
    retry.addEventListener('click', () => renderRoute());
    box.append(h('div', { class: 'dialog-actions' }, retry));
    view.append(box);
  });
}

async function handleHashChange() {
  if (shell.hidden) return;
  if (navigationInFlight) {
    navigationRequestedAgain = true;
    return;
  }
  navigationInFlight = true;
  try {
    do {
      navigationRequestedAgain = false;
      if (currentHash() === renderedHash) continue;
      if (currentHash() === '#/gpu-jobs' || currentHash().startsWith('#/gpu-jobs/')) {
        if (renderedHash) history.replaceState(null, '', renderedHash);
        location.hash = '#/gpu-rentals';
        continue;
      }

      if (ctx.leaveGuard) {
        if (dialogRoot.childElementCount > 0 || !(await confirmLeaveGuard())) {
          if (renderedHash) history.replaceState(null, '', renderedHash);
          navigationRequestedAgain = false;
          continue;
        }
      }
      renderRoute();
    } while (navigationRequestedAgain || currentHash() !== renderedHash);
  } finally {
    navigationInFlight = false;
  }
}

function updateHealthPill() {
  const pill = document.getElementById('topbar-health');
  const dot = pill.querySelector('.dot');
  const text = pill.querySelector('.health-text');
  if (state.restarting) {
    dot.className = 'dot dot-amber';
    text.textContent = 'restarting…';
    pill.setAttribute('aria-label', 'Control plane is restarting');
    return;
  }
  if (!state.health) {
    dot.className = 'dot dot-red';
    text.textContent = 'control plane unreachable';
    pill.setAttribute('aria-label', 'Control plane unreachable — open overview');
    return;
  }
  if (state.health.config_error) {
    dot.className = 'dot dot-amber';
    text.textContent = 'configuration error — open overview';
    pill.setAttribute('aria-label', `Control plane degraded: ${state.health.config_error} — open overview`);
    return;
  }
  dot.className = 'dot dot-green';
  text.textContent = `healthy · up ${formatUptime(state.health.uptime_secs)}`;
  pill.setAttribute('aria-label', `Control plane healthy, version ${state.health.version ?? 'unknown'} — open overview`);
}

function updateSidebarMeta() {
  const el = document.getElementById('sidebar-meta');
  el.replaceChildren(
    state.health
      ? `v${state.health.version ?? '?'}`
      : 'disconnected',
  );
}

function updateBanner() {
  clear(bannerSlot);
  const dirty = portsDirty(state.ports);
  const flagged = Boolean(state.ports?.restart_pending);
  if (!dirty && !flagged) return;

  const changes = describePortChange(state.ports);
  const box = h('div', { class: 'banner', role: 'status' });
  const text = h('div', { class: 'banner-text' });
  text.append(h('strong', {}, 'Pending restart: '));
  text.append(document.createTextNode(
    changes.length ? changes.join('; ') + '. ' : 'Saved port changes are not live yet. ',
  ));
  text.append(document.createTextNode('Restart each affected service to apply its changes.'));
  box.append(text);

  if (state.restarting) {
    box.append(h('span', { class: 'count' }, 'restarting…'));
  } else {
    const btn = h('button', { class: 'btn btn-sm', type: 'button' }, 'Restart panel');
    btn.addEventListener('click', () => restartFlow());
    box.append(btn);
  }
  bannerSlot.append(box);
}

const poller = createPoller({ tick: refreshHealth, intervalMs: 5000 });

onUnauthorized(() => {
  state.session = { authenticated: false, password_required: state.session?.password_required ?? true };
  if (!loginRoot.hidden) return;
  showLogin('Your session has expired — please sign in again.');
});

document.getElementById('topbar-health').addEventListener('click', () => {
  location.hash = '#/overview';
});

document.querySelector('a.skip-link')?.addEventListener('click', (e) => {
  e.preventDefault();
  const main = document.getElementById('main');
  if (main) { main.focus(); main.scrollIntoView({ block: 'start' }); }
});

const updateBtn = document.getElementById('topbar-update');
if (updateBtn) {
  updateBtn.addEventListener('click', async () => {
    const st = cachedUpdateStatus;
    if (!st || !st.update_available) return;
    const notes = st.notes ? `\n\n${st.notes.slice(0, 600)}` : '';
    const ok = await confirmDialog(dialogRoot, {
      title: `Install Manarouter ${st.latest_version}?`,
      message: `Current version: ${st.current_version}\nNew version: ${st.latest_version}${notes}\n\nYour current binaries will be backed up and both services will restart automatically.`,
      confirmLabel: 'Install update',
      danger: false,
    });
    if (!ok) return;
    updateBtn.disabled = true;
    updateBtn.textContent = 'Updating…';
    try {
      await api.post('/api/updates/install', {});
      toast.success(`Updating to ${st.latest_version}. Reconnecting…`);
      setTimeout(() => location.reload(), 4000);
    } catch (err) {
      updateBtn.disabled = false;
      updateBtn.textContent = `Update to ${st.latest_version}`;
      toast.error('Update failed', err);
    }
  });
}

const navToggle = document.getElementById('nav-toggle');
const primaryNav = document.getElementById('primary-nav');
const navLinks = primaryNav.querySelectorAll('a');
function closeMenu(focusTarget) {
  if (navToggle.getAttribute('aria-expanded') !== 'true') return;
  navToggle.setAttribute('aria-expanded', 'false');
  if (navToggle.getClientRects().length) focusTarget.focus();
}
navToggle.addEventListener('click', () => {
  navToggle.setAttribute('aria-expanded', String(navToggle.getAttribute('aria-expanded') !== 'true'));
});
primaryNav.addEventListener('click', (event) => {
  if (event.target.closest('a')) closeMenu(mainEl);
});
navToggle.parentElement.addEventListener('keydown', (event) => {
  if (event.key === 'Escape') closeMenu(navToggle);
});

document.addEventListener('click', (e) => {
  if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
  if (!ctx.leaveGuard || !shell.contains(e.target)) return;
  const a = e.target.closest?.('a[href^="#/"]');
  if (!a || a.target === '_blank' || a.hasAttribute('download')) return;
  e.preventDefault();
  void ctx.navigate(a.getAttribute('href'));
});

window.addEventListener('hashchange', () => { void handleHashChange(); });

window.addEventListener('beforeunload', (e) => {
  if (!ctx.leaveGuard) return;
  e.preventDefault();
  e.returnValue = '';
});

function showBootError(err) {
  poller.stop();
  ctx.leaveGuard = null;
  shell.hidden = false;
  loginRoot.hidden = true;
  clear(mainEl);
  const box = errorBlock(err);
  const retry = h('button', { class: 'btn btn-primary', type: 'button' }, 'Retry');
  retry.addEventListener('click', () => location.reload());
  box.append(h('div', { class: 'dialog-actions' }, retry));
  mainEl.append(box);
}

(async function boot() {
  try {
    state.session = await api.get('/api/session');
    if (state.session.password_required && !state.session.authenticated) showLogin();
    else await enterApp();
  } catch (err) {
    showBootError(err);
  }
})();
