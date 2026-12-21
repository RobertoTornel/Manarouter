// app.js — panel entry point: session gate, hash router, health polling, the persistent
// restart-pending banner, and the shared context (ctx) handed to every view.
//
// Structure: views live in ./view-*.js, each exporting `render(mount, ctx, param)`. ctx carries
// shared services (toast, confirm dialogs, cached data loaders, the restart flow) so views stay
// free of cross-imports.

import { api, ApiError, onUnauthorized } from './api.js';
import { h, clear, errorBlock, spinner } from './dom.js';
import { createPoller } from './poll.js';
import { createToasts } from './toast.js';
import { confirmDialog, promptDialog, secretKeyDialog } from './dialog.js';
import {
  extractList, portsDirty, describePortChange, truncateMiddle, formatUptime,
} from './format.js';

import { renderLogin } from './view-login.js';
import { renderOverview } from './view-overview.js';
import { startComboLive } from './combo-live.js';

// ---------------------------------------------------------------------------
// Shared state & services
// ---------------------------------------------------------------------------

const state = {
  session: null,      // { authenticated, password_required }
  health: null,       // GET /api/health payload
  ports: null,        // GET /api/ports payload
  providers: null,    // cached GET /api/providers (models view, combo pickers, quota view)
  restarting: false,
};

const toast = createToasts(document.getElementById('toasts'));

// Load-once provider cache with in-flight de-duplication: several views want the same list and
// providers are the heaviest collection the control plane serves.
let providersSeq = 0;
async function loadProviders(force = false) {
  if (!force && state.providers) return state.providers;
  if (state.providersPromise && !force) return state.providersPromise;
  // A forced read supersedes any read still in flight: only the newest may fill the cache, or an
  // older response that lands late would put back the list the forced read was meant to replace.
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

// Live-update subscriptions. renderRoute() clears them before each view change, so a view's
// subscription dies with the view — no manual unsubscription bookkeeping, no leaks.
const healthSubs = new Set();
function emitHealth() {
  for (const cb of healthSubs) {
    // One view's failing callback must not starve the other subscribers or abort the poll tick.
    try { cb(state.health); } catch (err) { console.error('health subscriber failed', err); }
  }
}

let healthSeq = 0;
async function refreshHealth() {
  // Refreshes can overlap (the poll tick, a settings save, a restart): only the newest one may
  // write, or a slow earlier answer would overwrite the state a later one already put on screen.
  const seq = ++healthSeq;
  const previous = state.health?.snapshot?.digest ?? null;
  let health = null;
  try {
    health = await api.get('/api/health');
  } catch {
    health = null; // rendered as "control plane unreachable", never as fake data
  }
  if (seq !== healthSeq) return;
  state.health = health;
  // The control plane rebuilds its routing snapshot on every configuration write, so a new digest
  // means the provider list cached at page load no longer describes this router. Dropping it here
  // is what makes a provider added outside the panel (mr provider add, another tab) reach every
  // later read — the models view, the combo pickers, the quota view — instead of only the next
  // page load.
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

/**
 * Shared restart flow (Settings view + the persistent banner button).
 *
 * WHY network errors are swallowed around POST /api/restart: restarting the control plane can
 * drop the very connection that carried the response — that is expected, not a failure. The
 * panel then polls /api/health until the process answers again (bounded to 30 s) and reports
 * honestly if it never comes back.
 */
async function restartFlow() {
  if (state.restarting) return; // a restart is already in flight — no double submit
  const ok = await confirmDialog(dialogRoot, {
    title: 'Restart the panel?',
    message: 'The panel service will restart and reconnect automatically.',
    confirmLabel: 'Restart',
    danger: false, // disruptive, not destructive — so the confirm button is pink, not red
  });
  if (!ok) return;
  if (state.restarting) return; // a second dialog was confirmed while this one was open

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
    // Connection dropped or 5xx mid-restart: expected, keep waiting below.
  }

  let back = null;
  for (let i = 0; i < 30 && !back; i++) {
    await sleep(1000);
    try { back = await api.get('/api/health'); } catch { /* still coming up */ }
  }

  state.restarting = false;
  if (back) {
    state.health = back;
    toast.success('Restart complete.');
    // A refresh can still fail just after the port reopens; the panel must re-render anyway.
    await Promise.allSettled([refreshPorts(), loadProviders(true), refreshHealth()]);
    renderRoute();
  } else {
    updateHealthPill();
    updateBanner();
    toast.warning('The control plane has not answered for 30 s. It may still be restarting — check the process log.');
  }
}

const ctx = {
  state,
  leaveGuard: null, // a view with unsaved work sets this to an async () => boolean
  toast,
  confirm: (opts) => confirmDialog(dialogRoot, opts),
  prompt: (opts) => promptDialog(dialogRoot, opts),
  secretKey: (opts) => secretKeyDialog(dialogRoot, opts),
  // Programmatic navigation must ask the same unsaved-work guard the hash router asks, but before
  // the URL changes. Letting hashchange prompt after the fact meant a refused navigation had
  // already pushed a history entry, so Stay had to rewrite the URL and Back behaved oddly.
  navigate: async (hash) => {
    if (!hash || hash === location.hash) return;
    const guard = ctx.leaveGuard;
    if (!guard) { location.hash = hash; return; }
    if (navigationInFlight) return;
    navigationInFlight = true;
    try {
      let leave = false;
      try { leave = Boolean(await guard()); } catch { leave = false; }
      if (!leave) return;
      if (ctx.leaveGuard === guard) ctx.leaveGuard = null;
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
    if (state.health) cb(state.health); // immediate replay so late subscribers render once
    return () => healthSubs.delete(cb);
  },
};

// ---------------------------------------------------------------------------
// Login gate
// ---------------------------------------------------------------------------

const shell = document.getElementById('shell');
const loginRoot = document.getElementById('login-root');
const mainEl = document.getElementById('main');
const dialogRoot = document.getElementById('dialog-root');
const drawerRoot = document.getElementById('drawer-root');
const bannerSlot = document.getElementById('banner-slot');

// The sidebar's live combo block. Constructed once and started in enterApp(), so it exists for
// exactly as long as the shell is on screen — the login screen does not poll the relay.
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
  // Normalise the first URL without firing a second navigation. The guard is async and belongs to
  // the hashchange path; boot and explicit retries render directly.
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

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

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
  // The setup flow lives on a sub-path of the same route (`#/gpu-rentals/new/<step>`), so the
  // regex captures the step — the same shape the combos and docs routes use.
  // The GPU lane workbench (Kaggle fine-tune runs, Colab runtimes and jobs, Modal deployment
  // records) lives on this one route; the setup wizard follows it under #/gpu-rentals/new/<step>.
  { id: 'gpu-rentals', re: /^#\/gpu-rentals(?:\/(.+))?$/, title: 'GPU rentals', load: () => import('./view-gpu-rentals.js').then((view) => view.render) }
];

// Bumped on every route render: a stale view's late rejection must not touch the current route.
let routeSeq = 0;
// The hash whose view is actually on screen. A guard may hold a requested hash back until the
// operator answers, so location.hash alone is not a reliable description of the DOM.
let renderedHash = null;
let navigationInFlight = false;
let navigationRequestedAgain = false;

function currentHash() {
  return location.hash || '#/overview';
}

function renderRoute() {
  const gate = !state.session?.authenticated && state.session?.password_required;
  if (gate) { showLogin(); return;}

  const seq = ++routeSeq; // this render owns <main> until the next navigation
  healthSubs.clear(); // previous view's live subscriptions die here
  clear(drawerRoot);  // drawers are per-view UI state

  let hash = currentHash();
  let route = ROUTES.find((r) => r.re.test(hash));
  if (!route) {
    // An unknown hash (stale bookmark, typo) renders the overview. Rewrite the URL to match what
    // is on screen so the sidebar highlights Overview and a reload does not fall back silently again.
    hash = '#/overview';
    history.replaceState(null, '', hash);
    route = ROUTES[0];
  }
  renderedHash = hash;
  const m = hash.match(route.re);
  let param = null;
  if (m && m[1]) {
    // The hash is attacker-controllable (a shared link). A malformed %-escape must fall back to
    // the raw segment; throwing here escapes the router and leaves "Loading..." up forever.
    try { param = decodeURIComponent(m[1]); } catch { param = m[1]; }
  }

  document.title = `Manarouter — ${route.title}`;
  for (const a of navLinks) {
    if (a.dataset.route === route.id) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  }

  // Each route owns a fresh wrapper, not <main> itself. A view that paints after an await (quota
  // refreshes its cards, for example) then replaces children on its own detached wrapper instead
  // of erasing the page the operator has since navigated to. `seq` below still guards errors.
  // The page header is a sibling of the view, not a child: every view starts by clearing its own
  // wrapper, so a header inside it would be erased the moment the view painted.
  const head = h('header', { class: 'page-head' },
    h('h1', { class: 'page-title' }, route.title));
  const view = h('div', { class: 'route-view' },
    h('div', { class: 'toolbar' }, spinner(), h('span', { class: 'count' }, 'Loading…')));
  mainEl.replaceChildren(head, view);
  Promise.resolve(route.load?.() ?? route.render).then((render) => {
    if (seq === routeSeq && !shell.hidden) return render(view, ctx, param);
  }).catch((err) => {
    if (seq !== routeSeq || shell.hidden) return; // a newer route owns <main>; its error screen is not ours to show
    clear(view);
    const box = errorBlock(err);
    const retry = h('button', { class: 'btn', type: 'button' }, 'Retry');
    retry.addEventListener('click', () => renderRoute());
    box.append(h('div', { class: 'dialog-actions' }, retry));
    view.append(box);
  });
}

/**
 * Apply a hash change, asking the current view before discarding unsaved work.
 *
 * The browser changes location.hash before it fires hashchange, so this cannot veto the URL
 * synchronously. It asks asynchronously and, on refusal, puts the rendered hash back with
 * replaceState (which does not fire another hashchange). On acceptance the guard is cleared before
 * rendering so the next page cannot inherit a prompt for a view that is already gone.
 */
async function handleHashChange() {
  if (shell.hidden) return; // login owns the screen
  if (navigationInFlight) {
    navigationRequestedAgain = true; // coalesce rapid clicks/back into one final route
    return;
  }
  navigationInFlight = true;
  try {
    do {
      navigationRequestedAgain = false;
      if (currentHash() === renderedHash) continue;
      // #/gpu-jobs was retired into #/gpu-rentals: rewrite the hash before the guard or the
      // fallback run, so a bookmark or a stale link lands on the merged page, not on Overview.
      if (currentHash() === '#/gpu-jobs' || currentHash().startsWith('#/gpu-jobs/')) {
        if (renderedHash) history.replaceState(null, '', renderedHash);
        location.hash = '#/gpu-rentals';
        continue;
      }

      const guard = ctx.leaveGuard;
      if (guard) {
        // A dialog is already asking something (the combo editor's own close confirmation, for
        // example). Opening the page guard on top would stack two modals and leave a ghost when the
        // first is dismissed. Treat this transition as refused and put the URL back; the operator
        // finishes the question in front of them first.
        if (dialogRoot.childElementCount > 0) {
          if (renderedHash) history.replaceState(null, '', renderedHash);
          navigationRequestedAgain = false;
          continue;
        }
        let leave = false;
        try { leave = Boolean(await guard()); } catch { leave = false; }
        if (!leave) {
          // Stay on the rendered view: restore the URL the DOM actually represents. Any second
          // navigation attempted while the dialog was open is discarded too.
          if (renderedHash) history.replaceState(null, '', renderedHash);
          navigationRequestedAgain = false;
          continue;
        }
        if (ctx.leaveGuard === guard) ctx.leaveGuard = null;
      }
      renderRoute();
    } while (navigationRequestedAgain || currentHash() !== renderedHash);
  } finally {
    navigationInFlight = false;
  }
}

// ---------------------------------------------------------------------------
// Global chrome: health pill, sidebar meta, restart-pending banner
// ---------------------------------------------------------------------------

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
  // The version lives once, on the Overview; the top bar only answers "is the control plane up,
  // and for how long". Repeating the version in three places was noise, not reassurance.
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

/**
 * The restart-pending banner. Amber by design: the saved port change is a warning that the
 * configuration is not live yet, not an error. It is rendered above <main> (outside the view)
 * so it persists across every view until the restart actually happens — there is no dismiss
 * button on purpose.
 */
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

// ---------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------

const poller = createPoller({ tick: refreshHealth, intervalMs: 5000 });

// A 401 from any authenticated call lands here exactly once, centrally (see api.js).
onUnauthorized(() => {
  state.session = { authenticated: false, password_required: state.session?.password_required ?? true };
  // Concurrent 401s (a view fires several requests at once) must not rebuild the sign-in form
  // the user is already typing into.
  if (!loginRoot.hidden) return;
  showLogin('Your session has expired — please sign in again.');
});

// There is no log-out button in the shell any more (see index.html): the panel is a local
// single-operator console. The session still ends server-side, and a 401 from any call lands in
// the handler above and returns to the sign-in screen — that path is unchanged.

document.getElementById('topbar-health').addEventListener('click', () => {
  location.hash = '#/overview';
});

// The skip link focuses <main> in place and leaves the hash alone: a plain `#main` link would
// change the route, and the router would fall back to Overview. Inline scripts cannot do this
// job, because the panel's CSP (script-src 'self') blocks them, so it lives here.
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

// Sidebar and in-page links are plain anchors: the browser would move the URL before any guard
// could run. Intercept them only when a view has unsaved work, and route them through navigate()
// so the prompt happens first and a refusal leaves no stray history entry.
document.addEventListener('click', (e) => {
  if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
  if (!ctx.leaveGuard || !shell.contains(e.target)) return;
  const a = e.target.closest?.('a[href^="#/"]');
  if (!a || a.target === '_blank' || a.hasAttribute('download')) return;
  e.preventDefault();
  void ctx.navigate(a.getAttribute('href'));
});

window.addEventListener('hashchange', () => { void handleHashChange(); });

// One global unload guard, governed by the same flag the router uses. Keeping it here (instead of
// in each view) means a view that is removed, saved, or reverted cannot leave a stale prompt behind.
window.addEventListener('beforeunload', (e) => {
  if (!ctx.leaveGuard) return;
  e.preventDefault();
  e.returnValue = '';
});

function showBootError(err) {
  // Never leave both roots hidden: even an unexpected error during login/app startup must
  // produce a visible, actionable screen rather than a blank dark page.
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
    // Covers both a failed session request and errors later in login/app startup.
    showBootError(err);
  }
})();
