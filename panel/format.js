export const INPUT_MODALITIES = ['text', 'image', 'audio', 'video', 'pdf', 'file'];

const DISPLAY_NAME_WORDS = Object.freeze({
  gpt: 'GPT', oss: 'OSS', instruct: 'Instruct', llm: 'LLM', api: 'API', vl: 'VL',
  ai: 'AI', it: 'IT', moe: 'MoE', rag: 'RAG', tts: 'TTS', stt: 'STT', ocr: 'OCR',
  nvidia: 'NVIDIA', openai: 'OpenAI', openrouter: 'OpenRouter', ovh: 'OVH', vllm: 'vLLM',
});

export function deriveDisplayName(id, { aliases = null, stripSlash = true } = {}) {
  const raw = typeof id === 'string' ? id.trim() : '';
  if (!raw) return '';
  if (aliases && Object.hasOwn(aliases, raw.toLowerCase())) return aliases[raw.toLowerCase()];
  const tail = stripSlash ? (raw.slice(raw.lastIndexOf('/') + 1) || raw) : raw;
  const words = tail.split(/[._\s-]+/).filter(Boolean);
  if (!words.length) return '';
  return words.map((word) => {
    const lower = word.toLowerCase();
    if (/^\d+(?:\.\d+)?b$/i.test(word) || /^v\d+$/i.test(word)) return word.toUpperCase();
    return DISPLAY_NAME_WORDS[lower] ?? (lower.charAt(0).toUpperCase() + lower.slice(1));
  }).join(' ');
}

export function formatUptime(secs) {
  if (!Number.isFinite(secs) || secs < 0) return '—';
  const s = Math.floor(secs);
  const d = Math.floor(s / 86400);
  const hh = Math.floor((s % 86400) / 3600);
  const mm = Math.floor((s % 3600) / 60);
  const ss = s % 60;
  const parts = [];
  if (d) parts.push(`${d} d`);
  if (hh) parts.push(`${hh} h`);
  if (mm) parts.push(`${mm} m`);
  if (!d && !hh && (ss || parts.length === 0)) parts.push(`${ss} s`);
  return parts.slice(0, 2).join(' ') || '0 s';
}

export function formatAge(dateish, now = Date.now()) {
  if (dateish === null || dateish === undefined || dateish === '') return 'never';
  const t = typeof dateish === 'number' ? dateish : Date.parse(String(dateish));
  if (!Number.isFinite(t)) return 'unknown';
  const delta = Math.max(0, Math.round((now - t) / 1000));
  if (delta < 45) return 'just now';
  return `${formatUptime(delta)} ago`;
}

export function formatLocalTime(millis, fallback = '—') {
  if (millis == null || millis === '') return fallback;
  const date = new Date(Number(millis));
  return Number.isNaN(date.getTime()) ? fallback : date.toLocaleString();
}

export function formatCompact(n) {
  if (!Number.isFinite(n)) return '—';
  if (n < 1000) return String(n);
  if (n < 999_950) return `${trim1(n / 1000)} k`;
  if (n < 999_950_000) return `${trim1(n / 1_000_000)} M`;
  return `${trim1(n / 1_000_000_000)} G`;
}

function trim1(x) {
  return (Math.round(x * 10) / 10).toString();
}

export function truncateMiddle(s, head = 8, tail = 6) {
  const str = String(s ?? '');
  if (str.length <= head + tail + 1) return str;
  return `${str.slice(0, head)}…${str.slice(-tail)}`;
}

export function extractList(data, ...keys) {
  if (Array.isArray(data)) return data;
  if (data && typeof data === 'object') {
    for (const k of keys) {
      if (Array.isArray(data[k])) return data[k];
    }
  }
  return [];
}

const HEALTH_GREEN = new Set(['healthy', 'ok', 'active', 'up', 'reachable', 'ready', 'running', 'connected']);
const HEALTH_AMBER = new Set(['degraded', 'warning', 'warn', 'rate-limited', 'rate_limited', 'ratelimited', 'cooling', 'cooldown', 'backoff', 'pending', 'starting', 'restarting', 'throttled']);
const HEALTH_RED = new Set(['dead', 'error', 'unhealthy', 'failed', 'down', 'unreachable', 'auth-failed', 'auth_failed']);

export function healthChipClass(value) {
  const v = String(value ?? '').toLowerCase();
  if (HEALTH_GREEN.has(v)) return 'chip-green';
  if (HEALTH_AMBER.has(v)) return 'chip-amber';
  if (HEALTH_RED.has(v)) return 'chip-red';
  return 'chip-neutral';
}

export function accountState(account) {
  if (!account || typeof account !== 'object') return { key: 'unknown', label: 'unknown', cls: 'chip-neutral' };
  const raw = account.state ?? account.status ?? null;
  if (typeof raw === 'string' && raw) {
    return { key: raw, label: raw, cls: healthChipClass(raw) };
  }
  if (account.enabled === false) return { key: 'disabled', label: 'disabled', cls: 'chip-neutral' };
  return { key: 'enabled', label: 'enabled', cls: 'chip-green' };
}

export function deriveProviderHealth(provider) {
  if (!provider || typeof provider !== 'object') return { key: 'unknown', label: 'unknown', cls: 'chip-neutral' };
  const server = provider.health ?? provider.health_state ?? provider.status;
  if (typeof server === 'string' && server) {
    return { key: server, label: server, cls: healthChipClass(server) };
  }
  if (provider.enabled === false) return { key: 'disabled', label: 'disabled', cls: 'chip-neutral' };
  const accounts = Array.isArray(provider.accounts) ? provider.accounts : [];
  if (accounts.length === 0) return { key: 'unconfigured', label: 'no accounts', cls: 'chip-neutral' };
  const enabled = accounts.filter((a) => a && a.enabled !== false);
  if (enabled.length === 0) return { key: 'accounts-disabled', label: 'accounts disabled', cls: 'chip-neutral' };
  const states = enabled.map((a) => accountState(a).key);
  const isBad = (s) => HEALTH_RED.has(s.toLowerCase());
  const isWarn = (s) => HEALTH_AMBER.has(s.toLowerCase());
  if (states.every(isBad)) return { key: 'dead', label: 'dead', cls: 'chip-red' };
  if (states.some(isBad) || states.some(isWarn)) return { key: 'degraded', label: 'degraded', cls: 'chip-amber' };
  return { key: 'healthy', label: 'healthy', cls: 'chip-green' };
}

export function portsDirty(ports) {
  if (!ports || typeof ports !== 'object') return false;
  return ['relay', 'control'].some((k) => {
    const p = ports[k];
    return p && typeof p === 'object' && p.port != null && p.running_port != null && Number(p.port) !== Number(p.running_port);
  });
}

export function describePortChange(ports) {
  if (!ports || typeof ports !== 'object') return [];
  const out = [];
  const rel = ports.relay ?? {};
  const ctl = ports.control ?? {};
  if (rel.port != null && rel.running_port != null && Number(rel.port) !== Number(rel.running_port)) {
    out.push(`relay will listen on ${rel.host ?? '·'}:${rel.port} instead of ${rel.host ?? '·'}:${rel.running_port}`);
  }
  if (ctl.port != null && ctl.running_port != null && Number(ctl.port) !== Number(ctl.running_port)) {
    out.push(`control plane will listen on ${ctl.host ?? '·'}:${ctl.port} instead of ${ctl.host ?? '·'}:${ctl.running_port} — this panel moves with it`);
  }
  return out;
}

export function relayProbeUrl(relay, pageHost, pageProtocol = 'http:', pagePort = '') {
  if (!relay || typeof relay !== 'object') return null;
  const port = relay.running_port ?? relay.port;
  if (port == null || port === '') return null;
  let host = relay.host ?? '';
  const wildcard = host === '' || host === '0.0.0.0' || host === '::' || host === '[::]';
  const loopback = host === '127.0.0.1' || host === 'localhost' || host === '[::1]' || host === '::1';
  const pageIsRemote = typeof pageHost === 'string' && pageHost !== '' &&
    pageHost !== '127.0.0.1' && pageHost !== 'localhost' && pageHost !== '[::1]';
  if (wildcard || (loopback && pageIsRemote)) host = pageIsRemote ? pageHost : '127.0.0.1';
  if (pageProtocol === 'https:' && (wildcard || pageIsRemote)) {
    const served = pagePort == null ? '' : String(pagePort);
    return served === '' || served === '443'
      ? `https://${host}/healthz`
      : `https://${host}:${port}/healthz`;
  }
  if (host.includes(':') && !(host.startsWith('[') && host.endsWith(']'))) host = `[${host}]`;
  return `http://${host}:${port}/healthz`;
}

export function moveStep(arr, from, to) {
  const n = arr.length;
  if (!Number.isInteger(from) || !Number.isInteger(to)) return arr.slice();
  if (from < 0 || to < 0 || from >= n || to >= n || from === to) return arr.slice();
  const out = arr.slice();
  const [item] = out.splice(from, 1);
  out.splice(to, 0, item);
  return out;
}

export function remapIndex(i, from, to) {
  if (!Number.isInteger(i)) return i;
  if (i === from) return to;
  if (from < to && i > from && i <= to) return i - 1;
  if (to < from && i >= to && i < from) return i + 1;
  return i;
}

export function remapParticipants(list, from, to) {
  return [...new Set((list ?? []).map((i) => remapIndex(i, from, to)))].sort((a, b) => a - b);
}

export const REASONING_LEVELS = ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'ultra', 'max'];

function canonicalLevels(list) {
  if (!Array.isArray(list)) return [];
  const present = new Set(list.filter((level) => REASONING_LEVELS.includes(level)));
  return REASONING_LEVELS.filter((level) => present.has(level));
}

export function providerLevels(provider, model = null) {
  const reported = canonicalLevels(
    provider?.dialect_reasoning_levels ?? model?.dialect_reasoning_levels,
  );
  return reported.length ? reported : REASONING_LEVELS;
}

export function declaredLevels(model) {
  return canonicalLevels(model?.reasoning_levels);
}

export function modelLevels(model, provider) {
  if (Array.isArray(model?.effective_reasoning_levels)) {
    return canonicalLevels(model.effective_reasoning_levels);
  }
  const declared = declaredLevels(model);
  return declared.length ? declared : providerLevels(provider, model);
}

export function stepProvider(step, providers) {
  if (!step || typeof step !== 'object') return null;
  const providerId = step.provider ?? step.provider_id;
  if (!providerId) return null;
  return (providers ?? []).find((candidate) => candidate?.id === providerId) ?? null;
}

export function stepModel(step, providers) {
  if (!step || typeof step !== 'object') return null;
  const modelId = step.model ?? step.model_id;
  if (!modelId) return null;
  const provider = stepProvider(step, providers);
  const models = Array.isArray(provider?.models) ? provider.models : [];
  return models.find((candidate) => candidate?.id === modelId) ?? null;
}

export function probeTarget(step) {
  if (!step || typeof step !== 'object' || step.combo) return null;
  const provider = String(step.provider ?? step.provider_id ?? '').trim();
  const model = String(step.model ?? step.model_id ?? '').trim();
  return provider && model ? { provider, model } : null;
}

export function stepLabel(step) {
  if (step == null) return '—';
  if (typeof step === 'string') return step;
  if (typeof step === 'object') {
    if (step.combo) return `→ ${step.combo}`;
    const p = step.provider ?? step.provider_id ?? '';
    const m = step.model ?? step.model_id ?? '';
    return [p, m].filter(Boolean).join('/') || (step.id ?? '—');
  }
  return String(step);
}

export function parseWinnerFail(v) {
  if (typeof v === 'string') {
    return { mode: v, maxRounds: v === 'rerun-excluding' ? 2 : null, step: null };
  }
  if (v && typeof v === 'object') {
    if (typeof v.mode === 'string') {
      const mode = v.mode;
      const maxRounds = mode === 'rerun-excluding' ? Number(v.max_rounds ?? 2) : null;
      const step = mode === 'stable-fallback' ? Number(v.step ?? 0) : null;
      return { mode, maxRounds: Number.isFinite(maxRounds) ? maxRounds : null, step: Number.isFinite(step) ? step : null };
    }
    const mode = Object.keys(v)[0];
    const inner = v[mode];
    if (mode === 'rerun-excluding') return { mode, maxRounds: Number(inner?.max_rounds ?? 2), step: null };
    if (mode === 'stable-fallback') return { mode, maxRounds: null, step: Number(inner?.step ?? 0) };
    return { mode, maxRounds: null, step: null };
  }
  return { mode: 'pick-highest-passed', maxRounds: null, step: null };
}

export function buildWinnerFail(mode, { maxRounds = 2, step = 0 } = {}) {
  const base = { mode };
  if (mode === 'rerun-excluding') base.max_rounds = Math.max(1, Math.floor(Number(maxRounds) || 1));
  if (mode === 'stable-fallback') base.step = Math.max(0, Math.floor(Number(step) || 0));
  return base;
}

export function toggleParticipant(participants, idx) {
  const set = new Set(participants ?? []);
  if (set.has(idx)) set.delete(idx); else set.add(idx);
  return [...set].sort((a, b) => a - b);
}

export function linesToList(text) {
  return String(text ?? '')
    .split('\n')
    .map((l) => l.trim())
    .filter(Boolean);
}

export function listToLines(list) {
  return (list ?? []).join('\n');
}

export function parseTagList(text) {
  const seen = new Set();
  const out = [];
  for (const raw of String(text ?? '').split(/[,\n]/)) {
    const tag = raw.trim();
    if (!tag) continue;
    const key = tag.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(tag);
  }
  return out;
}

export function selectorNames(selector, account) {
  if (!account) return false;
  const trimmed = String(selector ?? '').trim();
  if (!trimmed) return false;
  const bare = trimmed.slice(0, 4).toLowerCase() === 'tag:' ? trimmed.slice(4).trim() : trimmed;
  if (!bare) return false;
  const needle = bare.toLowerCase();
  if (String(account.id ?? '').toLowerCase() === needle) return true;
  return (Array.isArray(account.tags) ? account.tags : [])
    .some((tag) => String(tag ?? '').trim().toLowerCase() === needle);
}

export function stepAccountSelection(selectors, accounts) {
  const list = (Array.isArray(selectors) ? selectors : []).map((s) => String(s ?? '').trim()).filter(Boolean);
  const pool = Array.isArray(accounts) ? accounts : [];
  if (!list.length) return { selected: pool.slice(), missing: [], all: true };
  const selected = pool.filter((account) => list.some((selector) => selectorNames(selector, account)));
  const missing = list.filter((selector) => !pool.some((account) => selectorNames(selector, account)));
  return { selected, missing, all: false };
}

export function describeAccountSelection(selectors, accounts, { max = 3 } = {}) {
  const { selected, missing, all } = stepAccountSelection(selectors, accounts);
  if (all) return 'every account';
  const names = selected.map((a) => a.label || a.identity || a.id);
  const shown = names.slice(0, max).join(', ');
  const more = names.length > max ? ` +${names.length - max}` : '';
  const gaps = missing.length ? ` (unknown: ${missing.join(', ')})` : '';
  return (names.length ? `${shown}${more}` : 'no account') + gaps;
}

export const QUOTA_FAMILIES = ['5h', '5d', '1w', '30d'];

export function chunkFill(fraction, chunks) {
  if (fraction == null || !Number.isFinite(fraction)) return null;
  const total = Math.max(1, Math.floor(Number(chunks) || 1));
  const f = Math.min(1, Math.max(0, fraction));
  if (f <= 0) return { full: 0, half: false };
  const exact = f * total;
  const full = Math.floor(exact);
  const rest = exact - full;
  if (full === 0) return { full: 0, half: true };
  return { full, half: rest >= 0.5 };
}

export function formatPercent(pct) {
  if (pct == null || !Number.isFinite(pct)) return 'N/A';
  return `${pct.toFixed(1)}%`;
}

function resetInSeconds(resetAtMs, now) {
  if (resetAtMs == null || !Number.isFinite(resetAtMs)) return null;
  return Math.round((resetAtMs - now) / 1000);
}

export function formatResetInLabel(resetAtMs, now = Date.now()) {
  const secs = resetInSeconds(resetAtMs, now);
  if (secs == null) return 'Reset time unknown';
  if (secs <= 0) return 'Resets now';
  return `Resets in: ${formatUptime(secs)}`;
}

export function formatQuotaAge(fetchedAt, now = Date.now()) {
  if (fetchedAt === null || fetchedAt === undefined || fetchedAt === '') return 'Never fetched';
  const age = formatAge(fetchedAt, now);
  if (age === 'unknown') return 'Fetch time unknown';
  return `Fetched ${age}`;
}

export function formatQuotaUsage(quota, { mode = 'chunks', chunks = 20 } = {}) {
  if (quota?.fraction_reported !== true) return { kind: 'unavailable' };
  if (quota?.unlimited === true) return { kind: 'unlimited' };

  let percent;
  if (Number.isFinite(quota.remaining_percentage) && quota.total > 0) {
    percent = Math.min(100, Math.max(0, quota.remaining_percentage));
  } else if (Number.isFinite(quota.remaining) && Number.isFinite(quota.total) && quota.total > 0) {
    percent = Math.min(100, Math.max(0, (quota.remaining / quota.total) * 100));
  } else {
    return { kind: 'unavailable' };
  }

  const remainingFraction = percent / 100;
  if (mode === 'percentage') {
    return {
      kind: 'percentage',
      label: formatPercent(percent),
      remainingPercent: percent,
      usedPercent: 100 - percent,
    };
  }

  const total = Math.max(1, Math.floor(Number(chunks) || 1));
  const fill = chunkFill(remainingFraction, total);
  const used = Math.max(0, total - fill.full - (fill.half ? 1 : 0));
  return {
    kind: 'chunks',
    total,
    remaining: fill.full,
    half: fill.half,
    used,
    remainingPercent: percent,
    usedPercent: 100 - percent,
  };
}

export const QUOTA_STATUS_HEALTHY_ABOVE = 50;
export const QUOTA_STATUS_CRITICAL_AT_OR_BELOW = 20;

export function quotaStatusLevel(remainingPercent) {
  const pct = remainingPercent == null ? NaN : Number(remainingPercent);
  if (!Number.isFinite(pct)) return 'unknown';
  if (pct <= QUOTA_STATUS_CRITICAL_AT_OR_BELOW) return 'critical';
  if (pct <= QUOTA_STATUS_HEALTHY_ABOVE) return 'alert';
  return 'ok';
}

export function worstQuotaStatus(levels) {
  let worst = 'unknown';
  for (const level of levels ?? []) {
    if (level === 'critical') return 'critical';
    if (level === 'alert') worst = 'alert';
    else if (level === 'ok' && worst === 'unknown') worst = 'ok';
  }
  return worst;
}

export function quotaFamilyLabel(family) {
  if (typeof family === 'string') return family;
  if (family && typeof family === 'object' && family.other) {
    const secs = family.other.secs;
    return Number.isFinite(secs) ? `other (${secs}s)` : 'other';
  }
  return '';
}

export function quotaWindowLabel(window) {
  return window?.window_label || quotaFamilyLabel(window?.family) || window?.display_name || 'window';
}

export function quotaWindows(windows) {
  const order = new Map(QUOTA_FAMILIES.map((family, index) => [family, index]));
  const unranked = QUOTA_FAMILIES.length;
  return (Array.isArray(windows) ? windows : [])
    .filter((window) => window && typeof window === 'object')
    .map((window, index) => ({ window, index, usage: formatQuotaUsage(window) }))
    .filter(({ usage }) => usage.kind !== 'unavailable')
    .sort((a, b) => {
      const labelA = a.window.window_label || quotaFamilyLabel(a.window.family);
      const labelB = b.window.window_label || quotaFamilyLabel(b.window.family);
      const rankA = order.get(labelA) ?? unranked;
      const rankB = order.get(labelB) ?? unranked;
      return rankA === rankB ? a.index - b.index : rankA - rankB;
    })
    .map(({ window }) => window);
}

export function quotaAccountVisible(record) {
  return quotaWindows(record?.windows).length > 0;
}

export function mergeQuotaRecord(previous, next) {
  if (next?.error && !quotaWindows(next.windows).length && quotaWindows(previous?.windows).length) {
    return {
      ...previous,
      ...next,
      windows: previous.windows,
      fetched_at: next.fetched_at ?? previous.fetched_at,
    };
  }
  return next;
}

const PROBE_SOURCE_RE = /^openai-compatible\s+(\S+?)(\s+\(headers\))?$/;

export const QUOTA_PROBE_DEFAULT_PATHS = [
  '/v1/balance',
  '/api/balance',
  '/api/v1/key',
  '/v1/key',
  '/v1/user/info',
  '/v1/dashboard/billing/subscription',
  '/v1/credits',
  '/v1/quota',
  '/v1/usage',
];

export const QUOTA_PROBE_CHAT_PATH = '/v1/chat/completions';

export function probePathProblem(path) {
  const value = typeof path === 'string' ? path : '';
  if (!value.trim()) return 'is empty';
  if (value.includes('://') || value.startsWith('//')) {
    return 'names a host; a candidate is a path on the provider\'s own base URL, so it must start with a single "/"';
  }
  if (!value.startsWith('/')) return 'must start with "/" — a candidate is a path, not a URL';
  if (value.includes('#')) return 'carries a fragment, which is never sent to a server';
  if (/[\u0000-\u001f\u007f ]/.test(value)) {
    return 'contains a space or control character';
  }
  return null;
}

export function probePathListProblem(paths) {
  const list = Array.isArray(paths) ? paths : [];
  for (let index = 0; index < list.length; index += 1) {
    const problem = probePathProblem(list[index]);
    if (problem) return { index, problem };
  }
  return null;
}

export function probeSourceLabel(source) {
  if (typeof source !== 'string') return '';
  const match = PROBE_SOURCE_RE.exec(source.trim());
  if (!match) return '';
  const path = match[1];
  if (!path.startsWith('/')) return '';
  return match[2] ? `read from ${path} (response headers)` : `read from ${path}`;
}
