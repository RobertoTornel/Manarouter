import { api } from './api.js';
import { h, chip, spinner } from './dom.js';
import { formatUptime, formatAge, truncateMiddle, relayProbeUrl, extractList } from './format.js';
import { comboRoutePreview, recentCombos } from './combo-live.js';
import { buildConfigFixes, loadConfigProblems } from './config-fixes.js';

function kvRow(label, attrs, ...content) {
  return h('div', { class: 'kv-row' }, h('dt', {}, label), h('dd', attrs, ...content));
}

export async function renderOverview(mount, ctx) {
  const root = h('div', { class: 'overview-root' });
  mount.replaceChildren(root);

  const statGrid = h('div', { class: 'stat-grid stat-grid-resources' });
  const relayCard = h('section', { class: 'card overview-infra-card', 'aria-label': 'Relay' });
  const conductorCard = h('section', { class: 'card overview-infra-card', 'aria-label': 'Control plane' });
  const coreGrid = h('div', { class: 'overview-core-grid' }, relayCard, conductorCard);
  const fixesSlot = h('div', { class: 'config-fixes-slot' });

  async function refreshConfigFixes() {
    const state = await loadConfigProblems();
    if (!mount.isConnected) return;
    const block = buildConfigFixes(state, {
      reload: () => refreshConfigFixes(),
      onEditRaw: () => { window.location.hash = '#/settings'; },
    });
    fixesSlot.replaceChildren(...(block ? [block] : []));
  }

  const combosCount = h('span', { class: 'count', 'data-combos-count': '' }, 'Loading…');
  const combosGrid = h('div', { class: 'overview-combos-grid' });
  const combosCard = h('section', { class: 'card overview-combos-card', 'aria-label': 'Combos' },
    h('div', { class: 'overview-section-head' },
      h('div', { class: 'overview-section-title' }, h('h2', {}, 'Combos'), combosCount)),
    combosGrid);

  const activityCount = h('span', { class: 'count', 'data-activity-count': '' }, 'Loading…');
  const activityTableWrap = h('div', { class: 'table-scroll overview-activity-scroll' });
  const activityCard = h('section', { class: 'card overview-activity-card', 'aria-label': 'Recent requests' },
    h('div', { class: 'overview-section-head' },
      h('div', { class: 'overview-section-title' }, h('h2', {}, 'Recent requests'), activityCount)),
    activityTableWrap);

  root.append(fixesSlot, coreGrid, statGrid, combosCard, activityCard);

  let cachedProviders = [];
  let cachedCombos = [];
  let cachedActivity = [];
  let relayState = { status: 'probing', url: '', ms: null, err: null };

  function statBox(label, value, sub, route) {
    return h('button', {
      class: 'stat overview-stat-btn',
      type: 'button',
      title: `View ${label} (${value})`,
      onclick: () => ctx.navigate(route),
    },
      h('div', { class: 'k' }, label),
      h('div', { class: 'v mono' }, value),
      h('div', { class: 's' }, sub));
  }

  function renderStats(health) {
    if (!health) {
      statGrid.replaceChildren(h('div', { class: 'stat' },
        h('div', { class: 'k' }, 'CONTROL PLANE'),
        h('div', { class: 'v' }, 'UNREACHABLE'),
        h('div', { class: 's' }, 'Process socket not responding')));
      return;
    }

    const counts = health.counts ?? {};
    const totalAccounts = counts.accounts
      ?? cachedProviders.reduce((acc, p) => acc + (p.accounts?.length ?? 0), 0);
    const totalModels = cachedProviders.reduce((acc, p) => {
      if (Array.isArray(p.models)) return acc + p.models.length;
      if (typeof p.model_count === 'number') return acc + p.model_count;
      return acc;
    }, 0);

    statGrid.replaceChildren(
      statBox('PROVIDERS', String(counts.providers ?? cachedProviders.length ?? 0), 'configured upstreams', '#/providers'),
      statBox('ACCOUNTS', String(totalAccounts), 'credentials in vault', '#/providers'),
      statBox('MODELS', totalModels > 0 ? totalModels.toLocaleString() : '—', 'catalogue models', '#/models'),
      statBox('COMBOS', String(counts.combos ?? cachedCombos.length ?? 0), 'routing presets', '#/combos'),
      statBox('CLIENT KEYS', String(counts.keys ?? '—'), 'caller credentials', '#/keys'),
      statBox('ALIASES', String(counts.aliases ?? '—'), 'model rewrites', '#/aliases'),
    );
  }

  function renderConductor(health) {
    const configError = health?.config_error ?? null;
    const isDegraded = Boolean(configError);
    const isHealthy = Boolean(health) && !isDegraded;
    const headRow = h('div', { class: 'infra-head' },
      h('div', { class: 'infra-title-wrap' },
        h('span', { class: `dot ${isHealthy ? 'dot-green' : isDegraded ? 'dot-amber' : 'dot-red'}`, 'aria-hidden': 'true' }),
        h('h2', {}, 'Control plane')),
      isHealthy
        ? chip('Healthy', 'chip-green')
        : isDegraded
          ? chip('Configuration error', 'chip-amber')
          : chip('Unreachable', 'chip-red'));

    const ctrlPort = ctx.state.ports?.control?.port ?? 20901;
    const ctrlHost = ctx.state.ports?.control?.host ?? '0.0.0.0';
    const digest = health?.snapshot?.digest;
    const snapshotAge = digest ? formatAge(health.snapshot?.built_at) : null;

    const dl = h('dl', { class: 'kv infra-kv' },
      kvRow('SOCKET', { class: 'mono' }, `${ctrlHost}:${ctrlPort}`),
      kvRow('VERSION', { class: 'mono' }, `v${String(health?.version ?? '?')}`),
      kvRow('UPTIME', { class: 'mono', 'data-live': 'uptime' }, health ? formatUptime(health.uptime_secs) : '—'),
      kvRow('SNAPSHOT', { class: 'mono', title: digest ? `digest ${digest}` : '' },
        digest ? truncateMiddle(digest, 10, 8) : 'none',
        snapshotAge ? h('span', { class: 'kv-note' }, `built ${snapshotAge}`) : null),
      kvRow('CONSOLE AUTH', {},
        health?.password_set
          ? chip('PASSWORD PROTECTED', 'chip-green')
          : chip('No password', 'chip-amber')));

    conductorCard.replaceChildren(
      headRow,
      dl,
      isDegraded
        ? h('div', { class: 'form-errors', role: 'alert' },
            h('strong', {}, 'Configuration error — panel started degraded. '),
            h('span', {}, configError),
            h('div', { class: 'kv-note' }, health?.hint ?? 'Fix config.json, then restart the control plane.'))
        : null,
    );
  }

  function renderRelay() {
    const isUp = relayState.status === 'up';
    const isProbing = relayState.status === 'probing';
    const relayPort = ctx.state.ports?.relay?.port ?? 20900;
    const relayHost = ctx.state.ports?.relay?.host ?? '0.0.0.0';

    const headRow = h('div', { class: 'infra-head' },
      h('div', { class: 'infra-title-wrap' },
        h('span', { class: `dot ${isUp ? 'dot-green' : isProbing ? 'dot-idle' : 'dot-red'}`, 'aria-hidden': 'true' }),
        h('h2', {}, 'Relay')),
      isUp
        ? chip('Online', 'chip-green')
        : isProbing
          ? chip('Checking…', 'chip-neutral')
          : chip('Unreachable', 'chip-red'));

    const probeBtn = h('button', {
      class: 'btn btn-sm',
      type: 'button',
      disabled: isProbing,
      onclick: () => void probeRelay(),
    }, isProbing ? spinner() : null, isProbing ? ' Probing…' : 'Probe Socket');

    const statusNote = isUp
      ? h('span', { class: 'kv-ok mono' }, `Socket answered in ${relayState.ms ?? '<5'} ms`)
      : isProbing
        ? h('span', { class: 'kv-note mono' }, 'Testing socket…')
        : h('span', { class: 'kv-err mono' }, 'No response on loopback');

    const dl = h('dl', { class: 'kv infra-kv' },
      kvRow('LISTEN SOCKET', { class: 'mono' }, `${relayHost}:${relayPort}`),
      kvRow('INTERFACES', { class: 'mono' }, 'OpenAI (/v1) + Anthropic (/v1/messages)'),
      kvRow('PROBE STATUS', {}, statusNote, h('span', { class: 'kv-actions' }, probeBtn)),
      kvRow('PROBE TARGET', { class: 'mono kv-url' }, relayState.url || `http://127.0.0.1:${relayPort}/healthz`),
      kvRow('FAILOVER POLICY', {}, chip('AUTOMATIC RESET-AWARE', 'chip-neutral')));

    relayCard.replaceChildren(headRow, dl);
  }

  function renderCombos() {
    const recents = recentCombos({ entries: cachedActivity }, { now: Date.now() });
    const recentsMap = new Map(recents.map((r) => [r.combo, r]));
    combosCount.textContent = `${cachedCombos.length} total · ${recents.length} active in 5 min`;

    if (!cachedCombos.length) {
      combosGrid.replaceChildren(h('div', { class: 'overview-empty' }, 'No routing combos configured.'));
      return;
    }

    combosGrid.replaceChildren(...cachedCombos.map((c) => {
      const recent = recentsMap.get(c.name);
      const preview = comboRoutePreview(c, recent);
      const isLive = preview.live;
      const isActive = Boolean(recent);
      const stepCount = c.steps?.length ?? 0;
      const strategyName = c.strategy === 'reset-aware-priority' ? 'RESET-AWARE' : (c.strategy ?? 'priority').toUpperCase();

      return h('button', {
        class: `overview-combo-tile${isActive ? ' is-active' : ''}`,
        type: 'button',
        title: `Open combo ${c.name}`,
        onclick: () => ctx.navigate(`#/combos/${encodeURIComponent(c.name)}`),
      },
        h('div', { class: 'combo-tile-top' },
          h('div', { class: 'combo-tile-name-wrap' },
            h('span', { class: `dot ${isLive ? 'dot-green' : isActive ? 'dot-idle' : 'dot-neutral'}`, 'aria-hidden': 'true' }),
            h('span', { class: 'combo-tile-name' }, c.name)),
          chip(strategyName, 'chip-neutral')),
        h('div', { class: 'combo-tile-route mono', title: preview.title }, preview.route),
        h('div', { class: 'combo-tile-foot' },
          h('span', { class: 'combo-tile-steps' }, `${stepCount} step${stepCount === 1 ? '' : 's'}`),
          isLive
            ? chip('LIVE NOW', 'chip-pink')
            : isActive
              ? chip(`${recent.count} calls · ${formatAge(recent.lastStartedAt)}`, 'chip-green')
              : chip('Idle', 'chip-neutral')));
    }));
  }

  function renderActivity() {
    activityCount.textContent = `${Math.min(20, cachedActivity.length)} of ${cachedActivity.length}`;

    if (!cachedActivity.length) {
      activityTableWrap.replaceChildren(h('div', { class: 'overview-empty' },
        'No recent request activity recorded in relay ring buffer.'));
      return;
    }

    const now = Date.now();
    const rows = cachedActivity.slice(0, 20).map((item) => {
      const isRunning = item.finished_at == null && item.outcome == null;
      let durationStr = '—';
      if (item.started_at && item.finished_at) {
        const ms = item.finished_at - item.started_at;
        durationStr = ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(2)} s`;
      } else if (isRunning) {
        durationStr = 'running…';
      }

      const outcomeChip = isRunning
        ? chip('IN FLIGHT', 'chip-pink')
        : item.outcome === 'ok'
          ? chip('200 OK', 'chip-green')
          : chip(String(item.outcome ?? 'FAILED').toUpperCase(), 'chip-red');

      return h('tr', {},
        h('td', { class: 'mono cell-dim' }, formatAge(item.started_at, now)),
        h('td', {},
          item.combo === 'direct'
            ? h('span', { class: 'overview-table-combo mono' }, item.combo)
            : h('a', {
                href: `#/combos/${encodeURIComponent(item.combo)}`,
                class: 'overview-table-combo mono',
                title: `View combo ${item.combo}`,
              }, item.combo)),
        h('td', { class: 'mono' }, item.requested || '—'),
        h('td', { class: 'mono cell-highlight', title: item.step }, item.step || '—'),
        h('td', { class: 'num mono' }, durationStr),
        h('td', { class: 'num' }, outcomeChip));
    });

    activityTableWrap.replaceChildren(h('table', { class: 'tbl overview-activity-tbl' },
      h('thead', {}, h('tr', {},
        h('th', { scope: 'col' }, 'TIMESTAMP'),
        h('th', { scope: 'col' }, 'COMBO'),
        h('th', { scope: 'col' }, 'REQUESTED MODEL'),
        h('th', { scope: 'col' }, 'DISPATCHED STEP'),
        h('th', { scope: 'col', class: 'num' }, 'LATENCY'),
        h('th', { scope: 'col', class: 'num' }, 'STATUS'))),
      h('tbody', {}, ...rows)));
  }

  async function probeRelay() {
    const url = relayProbeUrl(
      ctx.state.ports?.relay,
      globalThis.location?.hostname,
      globalThis.location?.protocol,
      globalThis.location?.port,
    );
    relayState = { status: 'probing', url: url || '', ms: null, err: null };
    renderRelay();

    if (!url) {
      relayState = { status: 'down', url: '', ms: null, err: 'No listen address' };
      renderRelay();
      return;
    }

    const start = performance.now();
    const controller = new AbortController();
    const bail = setTimeout(() => controller.abort(), 3000);
    let ok = false;
    try {
      await fetch(url, { mode: 'no-cors', cache: 'no-store', signal: controller.signal });
      ok = true;
    } catch (err) {
      relayState.err = String(err?.message ?? 'Fetch failed');
    } finally {
      clearTimeout(bail);
    }

    if (!mount.isConnected) return;
    relayState = {
      status: ok ? 'up' : 'down',
      url,
      ms: Math.round(performance.now() - start),
      err: ok ? null : relayState.err,
    };
    renderRelay();
  }

  let dataSeq = 0;
  async function refreshData() {
    if (!mount.isConnected) return;
    const seq = ++dataSeq;
    const [providers, combos, activity] = await Promise.all([
      ctx.loadProviders().catch(() => cachedProviders),
      api.get('/api/combos').then((d) => extractList(d, 'combos')).catch(() => cachedCombos),
      api.get('/api/activity').then((d) => extractList(d, 'entries')).catch(() => cachedActivity),
    ]);
    if (seq !== dataSeq || !mount.isConnected) return;
    cachedProviders = providers;
    cachedCombos = combos;
    cachedActivity = activity;
    renderStats(ctx.state.health);
    renderCombos();
    renderActivity();
  }

  await ctx.refreshPorts();
  if (!mount.isConnected) return;
  const onHealth = (health) => {
    renderConductor(health);
    void refreshData();
  };
  if (!ctx.state.health) onHealth(null);
  ctx.onHealth(onHealth);
  void probeRelay();
  await refreshConfigFixes();
}
