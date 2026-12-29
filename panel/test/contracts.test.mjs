import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { request, onUnauthorized } from '../api.js';
import { comboActivityView } from '../combo-live.js';
import { mergeQuotaRecord, moveStep, quotaAccountVisible, remapParticipants, relayProbeUrl, stepAccountSelection } from '../format.js';
import { renderMarkdown } from '../markdown.js';
import { parseRequestOverrides, requestOverridesText } from '../model-overrides.js';
import { createPoller } from '../poll.js';
import {
  AUTH_KINDS,
  CAPABILITIES,
  CAPABILITY_GROUPS,
  DEFAULT_CAPABILITIES,
  DIALECTS,
  DIALECT_BASE_URLS,
  DIALECT_CAPABILITIES,
  DIALECT_OAUTH_PLATFORMS,
  PROVIDER_PRESETS,
  capabilityIds,
  movedAccountOrder,
  orderedAccounts,
  syncCapabilitiesToDialect,
  unsupportedCapabilities,
} from '../view-providers.js';
import { summarizeGlance } from '../view-quota.js';

const panelPath = join(dirname(fileURLToPath(import.meta.url)), '..');
const repoPath = join(panelPath, '..');
const providerCatalogToml = readFileSync(join(repoPath, 'catalog/providers.toml'), 'utf8');
const dialectRust = readFileSync(join(repoPath, 'crates/mr-core/src/dialect.rs'), 'utf8');

function kebabVariant(variant) {
  return variant.replace(/([a-z0-9])([A-Z])/g, '$1-$2').toLowerCase();
}

function rustCapabilityVariants() {
  const start = dialectRust.indexOf('pub enum Capability {');
  assert.notEqual(start, -1, 'pub enum Capability not found in crates/mr-core/src/dialect.rs');
  const end = dialectRust.indexOf('\n}', start);
  assert.notEqual(end, -1, 'unterminated Capability enum in crates/mr-core/src/dialect.rs');
  return [...dialectRust.slice(start, end).matchAll(
    /^\s{4}([A-Z][A-Za-z0-9]*)\s*(?:=\s*\d+)?,/gm,
  )].map((match) => match[1]);
}

const retiredDialectBlock = dialectRust.slice(
  dialectRust.indexOf('pub const RETIRED:'),
  dialectRust.indexOf('];', dialectRust.indexOf('pub const RETIRED:')) + 2,
);
const retiredDialectSpellings = new Set(
  [...retiredDialectBlock.matchAll(/Self::([A-Z][A-Za-z0-9]*)/g)].map((match) => kebabVariant(match[1])),
);
const dialectEnumStart = dialectRust.indexOf('pub enum Dialect {');
const dialectEnumEnd = dialectRust.indexOf('\n}', dialectEnumStart);
const dialectSpellings = new Set(
  [...dialectRust.slice(dialectEnumStart, dialectEnumEnd).matchAll(/^\s{4}([A-Z][A-Za-z0-9]*) = \d+,$/gm)]
    .map((match) => kebabVariant(match[1]))
    .filter((spelling) => !retiredDialectSpellings.has(spelling)),
);

const catalogProviders = providerCatalogToml.split('[[providers]]').slice(1).map((block) => {
  const id = block.match(/^id = "([^"]*)"/m)?.[1];
  const label = block.match(/^label = "([^"]*)"/m)?.[1];
  const dialect = block.match(/^dialect = "([^"]*)"/m)?.[1];
  const baseUrl = block.match(/^base_url = "([^"]*)"/m)?.[1];
  const authBlock = block.match(/^auth = \{([^}]*)\}/m)?.[1] ?? '';
  const authType = authBlock.match(/type = "([^"]*)"/)?.[1];
  const platform = authBlock.match(/platform = "([^"]*)"/)?.[1];
  const authName = authBlock.match(/name = "([^"]*)"/)?.[1] ?? '';
  const authPrefix = authBlock.match(/prefix = "([^"]*)"/)?.[1] ?? '';
  const capabilityLine = block.match(/^capabilities = \[(.*?)\]/m)?.[1] ?? '';
  const capabilities = [...capabilityLine.matchAll(/"([^"]*)"/g)].map((match) => match[1]);
  const routeBlock = block.match(/^\[providers\.route_overrides\]\n([\s\S]*?)(?=\n\[\[|$)/m);
  const routeOverrides = {};
  for (const line of (routeBlock?.[1] ?? '').split('\n')) {
    const route = line.match(/^([a-z][a-z0-9-]*) = "([^"]*)"/);
    if (route) routeOverrides[route[1]] = route[2];
  }
  return { id, label, dialect, baseUrl, authType, platform, authName, authPrefix, capabilities, routeOverrides };
});
const catalogById = new Map(catalogProviders.filter((entry) => entry.id).map((entry) => [entry.id, entry]));
const catalogByLabel = new Map(catalogProviders.filter((entry) => entry.label).map((entry) => [entry.label, entry]));
const offeredAuthKinds = AUTH_KINDS.map(([kind]) => kind);
const allPresets = [...PROVIDER_PRESETS.providers, ...PROVIDER_PRESETS.platforms];

test('a session-expired response returns to login unless the caller owns the flow', async (t) => {
  const prior = globalThis.fetch;
  t.after(() => { globalThis.fetch = prior; onUnauthorized(null); });
  let expired = 0;
  onUnauthorized(() => { expired++; });
  globalThis.fetch = async () => new Response(JSON.stringify({
    error: { code: 'unauthorized', message: 'Session expired', details: ['fixture'] },
  }), { status: 401 });
  await assert.rejects(request('GET', '/api/keys'), (error) => {
    assert.equal(error.status, 401);
    assert.equal(error.code, 'unauthorized');
    assert.deepEqual(error.details, ['fixture']);
    return true;
  });
  await assert.rejects(request('POST', '/api/login', { skipAuthRedirect: true }), { status: 401 });
  assert.equal(expired, 1);
});

test('moving a combo step preserves which models are hedged', () => {
  const steps = ['primary', 'backup', 'last'];
  for (const [from, to] of [[0, 2], [2, 0], [1, 0], [1, 1]]) {
    const reordered = moveStep(steps, from, to);
    const participants = remapParticipants([0, 2], from, to);
    assert.equal(reordered[to], steps[from]);
    assert.deepEqual(participants.map((i) => reordered[i]).sort(), ['last', 'primary']);
    assert.deepEqual(steps, ['primary', 'backup', 'last']);
  }
});

test('a scoped step stays scoped when its account was removed', () => {
  const result = stepAccountSelection(['deleted-operator'], [{ id: 'existing', tags: ['operator'] }]);
  assert.deepEqual(result, { selected: [], missing: ['deleted-operator'], all: false });
});

test('quota refresh distinguishes a provider error from a successful empty measurement', () => {
  const previous = {
    fetched_at: 100,
    windows: [{ family: '5h', fraction_reported: true, remaining_percentage: 0, total: 100 }],
  };
  const failed = { fetched_at: null, windows: [], error: 'Provider unavailable' };
  assert.equal(quotaAccountVisible(failed), false);
  const merged = mergeQuotaRecord(previous, failed);
  assert.equal(quotaAccountVisible(merged), true);
  assert.deepEqual(merged, { ...previous, error: 'Provider unavailable' });
  const empty = { fetched_at: 200, windows: [], error: null };
  assert.deepEqual(mergeQuotaRecord(previous, empty), empty);
});

test('request override editing round-trips nested values and rejects invalid merges', () => {
  const override = { stream: false, reasoning: { effort: 'low' }, priority: 0 };
  assert.deepEqual(parseRequestOverrides(requestOverridesText(override)), { ok: true, value: override });
  assert.deepEqual(parseRequestOverrides('  '), { ok: true, value: null });
  for (const invalid of ['{}', 'null', '[]', '{"stream": null}', '{" ":false}', '{']) {
    assert.equal(parseRequestOverrides(invalid).ok, false, invalid);
  }
});

test('relay probes target the serving address for local and proxied panels', () => {
  const relay = { host: '127.0.0.1', port: 20900, running_port: 20903 };
  for (const [host, protocol, port, expected] of [
    ['127.0.0.1', 'http:', '20904', 'http://127.0.0.1:20903/healthz'],
    ['panel.example.invalid', 'https:', '', 'https://panel.example.invalid/healthz'],
    ['panel.example.invalid', 'https:', '20904', 'https://panel.example.invalid:20903/healthz'],
  ]) {
    assert.equal(relayProbeUrl(relay, host, protocol, port), expected);
  }
  assert.equal(relayProbeUrl(null, '127.0.0.1'), null);
});

test('live combo activity distinguishes a route in flight from an unreachable control plane', () => {
  const now = 1760000000000;
  const activity = {
    entries: [{ combo: 'work', requested: 'work', step: 'local/model', started_at: now - 20 }],
  };
  const view = comboActivityView(activity, { now });
  assert.equal(view.state, 'live');
  assert.equal(view.combo, 'work');
  assert.equal(view.route, 'local/model');
  assert.equal(comboActivityView({ entries: [] }, { now }).state, 'empty');
  assert.equal(comboActivityView(activity, { now, unreachable: true }).state, 'unreachable');
});

test('the manual keeps safe local links and escapes literal HTML', () => {
  const html = renderMarkdown('# Fixture manual\n\n[Local guide](guides/staging.md)\n\n<b>literal</b>');
  assert.match(html, /href="guides\/staging\.md"/);
  assert.match(html, /&lt;b&gt;literal&lt;\/b&gt;/);
});

test('polling pauses when the page is hidden and coalesces overlapping visibility updates', async () => {
  const doc = { visibilityState: 'hidden' };
  const win = new EventTarget();
  let calls = 0;
  let finish;
  const pending = new Promise((resolve) => { finish = resolve; });
  const poller = createPoller({ tick: () => { calls++; return pending; }, intervalMs: 60000, doc, win });
  const visibility = () => win.dispatchEvent(new Event('visibilitychange'));
  try {
    poller.start();
    assert.equal(calls, 0);
    doc.visibilityState = 'visible';
    visibility();
    visibility();
    visibility();
    assert.equal(calls, 1);
    finish();
    await new Promise(setImmediate);
    assert.equal(calls, 2);
    doc.visibilityState = 'hidden';
    visibility();
  } finally {
    poller.stop();
  }
});

test('panel dialect spellings match the Rust dialect enum', () => {
  assert.equal(new Set(DIALECTS).size, DIALECTS.length, 'DIALECTS has a duplicate');
  for (const dialect of DIALECTS) {
    assert.ok(dialectSpellings.has(dialect), `${dialect} is not a serde Dialect spelling`);
  }
  assert.deepEqual(
    [...DIALECTS].sort(),
    [...dialectSpellings].sort(),
    'DIALECTS must offer every serializeable Dialect and no spelling the backend rejects',
  );
});

test('capability ids match the Rust enum in order, with complete groups', () => {
  assert.deepEqual(
    CAPABILITIES.map((capability) => capability.id),
    rustCapabilityVariants().map(kebabVariant),
    'CAPABILITIES must list exactly the Capability variants in enum order',
  );
  assert.deepEqual(
    CAPABILITY_GROUPS.map((group) => group.id),
    ['Text', 'Audio', 'Images and video', 'Other'],
  );
  const groupIds = new Set(CAPABILITY_GROUPS.map((group) => group.id));
  const seen = new Set();
  for (const capability of CAPABILITIES) {
    assert.ok(!seen.has(capability.id), `duplicate capability id ${capability.id}`);
    seen.add(capability.id);
    for (const key of ['label', 'group', 'hint']) {
      assert.equal(typeof capability[key], 'string', `${capability.id} is missing ${key}`);
    }
    assert.ok(capability.label.length > 0 && capability.hint.length > 0, capability.id);
    assert.ok(groupIds.has(capability.group), `${capability.id} uses unknown group ${capability.group}`);
  }
  for (const group of CAPABILITY_GROUPS) {
    assert.ok(group.hint.length > 0, `${group.id} has no group hint`);
    assert.ok(CAPABILITIES.some((capability) => capability.group === group.id), group.id);
  }
});

test('capability and account ordering helpers enforce table order and dialect support', () => {
  assert.deepEqual(capabilityIds([]), []);
  assert.deepEqual(capabilityIds(['models', 'chat']), ['chat', 'models']);
  assert.deepEqual(capabilityIds(['models', 'chat', 'models']), ['chat', 'models']);
  assert.deepEqual(capabilityIds(new Set(['models', 'chat'])), ['chat', 'models']);
  assert.deepEqual(capabilityIds(['teleport']), []);
  assert.deepEqual(capabilityIds(['models', 'teleport', 'chat']), ['chat', 'models']);

  assert.deepEqual(unsupportedCapabilities('anthropic', ['chat', 'embeddings', 'ocr']), ['embeddings', 'ocr']);
  assert.deepEqual(unsupportedCapabilities('open-ai', ['chat', 'ocr']), []);

  const boxes = new Map([
    ['chat', { checked: true }],
    ['embeddings', { checked: true }],
    ['messages', { checked: false }],
  ]);
  syncCapabilitiesToDialect('anthropic', boxes);
  assert.equal(boxes.get('chat').checked, true);
  assert.equal(boxes.get('embeddings').checked, false);
  assert.equal(boxes.get('messages').checked, false);

  assert.deepEqual(
    orderedAccounts([{ id: 'b', priority: 2 }, { id: 'a', priority: 1 }, { id: 'c', priority: 1 }]).map((a) => a.id),
    ['a', 'c', 'b'],
  );
  assert.deepEqual(movedAccountOrder(['a', 'b', 'c'], 'c', 'a', false), ['c', 'a', 'b']);
  assert.deepEqual(movedAccountOrder(['a', 'b', 'c'], 'a', 'b', true), ['b', 'a', 'c']);
});

test('dialect capabilities cover every offered dialect in table order', () => {
  assert.deepEqual(
    Object.keys(DIALECT_CAPABILITIES).sort(),
    [...DIALECTS].sort(),
    'DIALECT_CAPABILITIES must have exactly one row per offered dialect',
  );
  const known = new Set(CAPABILITIES.map((capability) => capability.id));
  for (const [dialect, rows] of Object.entries(DIALECT_CAPABILITIES)) {
    assert.ok(DIALECTS.includes(dialect), `${dialect} is not offered`);
    assert.equal(new Set(rows).size, rows.length, `${dialect} has duplicate capabilities`);
    for (const id of rows) assert.ok(known.has(id), `${dialect} has unknown capability ${id}`);
  }
  assert.equal(DIALECT_CAPABILITIES.freecode.includes('chat'), true);
  assert.equal(DEFAULT_CAPABILITIES.includes('chat'), true);
  assert.ok(DEFAULT_CAPABILITIES.includes('fine-tuning') && DEFAULT_CAPABILITIES.includes('search'));
});

test('every provider preset is complete, uniquely named, and has an offered auth kind and dialect', () => {
  const seen = new Set();
  for (const preset of allPresets) {
    assert.ok(DIALECTS.includes(preset.dialect), `${preset.name} uses ${preset.dialect}`);
    assert.ok(offeredAuthKinds.includes(preset.auth), `${preset.name} uses auth ${preset.auth}`);
    for (const key of ['name', 'dialect', 'baseUrl', 'auth', 'hint']) {
      assert.equal(typeof preset[key], 'string', `${preset.name} is missing ${key}`);
    }
    assert.ok(preset.name.length > 0 && preset.hint.length > 0, `${preset.name} is incomplete`);
    assert.ok(!seen.has(preset.name), `duplicate preset name ${preset.name}`);
    seen.add(preset.name);
    if (preset.auth === 'oauth') {
      assert.match(preset.platform, /^[a-z][a-z0-9-]*$/, `${preset.name} has a malformed platform`);
    }
  }
  const oauthPresets = allPresets.filter((preset) => preset.auth === 'oauth');
  assert.ok(oauthPresets.length >= 4, 'the OAuth presets went missing');
  for (const preset of oauthPresets) {
    assert.equal(DIALECT_OAUTH_PLATFORMS[preset.dialect], preset.platform);
  }
  const modal = allPresets.filter((preset) => preset.name === 'Modal vLLM');
  assert.equal(modal.length, 1);
  assert.equal(modal[0].dialect, 'modal-vllm');
  assert.equal(modal[0].auth, 'modal');
  assert.match(modal[0].hint, /HTTPS public URL/i);
  assert.match(modal[0].hint, /Token ID\.Token Secret/i);

  const byName = new Map(allPresets.map((preset) => [preset.name, preset]));
  for (const [name, baseUrl] of [['OpenCode Zen', 'https://opencode.ai/zen/v1'], ['OpenCode Go', 'https://opencode.ai/zen/go/v1']]) {
    const preset = byName.get(name);
    assert.ok(preset, `${name} preset is missing`);
    assert.equal(preset.baseUrl, baseUrl);
    assert.equal(preset.dialect, 'open-ai');
    assert.equal(preset.auth, 'bearer');
  }
});

test('OAuth presets match the catalog dialect and platform pairs', () => {
  const pairs = new Set(
    catalogProviders.filter((entry) => entry.authType === 'oauth')
      .map((entry) => `${entry.dialect}|${entry.platform}`),
  );
  for (const preset of allPresets.filter((item) => item.auth === 'oauth')) {
    assert.ok(
      pairs.has(`${preset.dialect}|${preset.platform}`),
      `catalog/providers.toml has no OAuth provider for ${preset.dialect} / ${preset.platform}`,
    );
  }
});

test('provider presets agree with the matching catalog templates', () => {
  const agrees = (a, b) => a === b || a.startsWith(`${b}/`) || b.startsWith(`${a}/`);
  const aliases = new Map([
    ['Google Gemini', 'gemini'],
    ['Codex', 'openai-codex'],
    ['Copilot', 'github-copilot'],
    ['Z Code', 'zcode'],
    ['Claude Code', 'claude-code'],
  ]);
  for (const preset of allPresets) {
    const aliased = aliases.get(preset.name);
    if (aliased !== undefined) {
      assert.deepEqual([...(preset.capabilities ?? [])], catalogById.get(aliased).capabilities,
        `${preset.name} capabilities disagree with catalog ${aliased}`);
      continue;
    }
    const documented = catalogByLabel.get(preset.name);
    if (documented === undefined) continue;
    assert.ok(agrees(preset.baseUrl, documented.baseUrl), `${preset.name} base URL disagrees`);
    assert.deepEqual([...(preset.capabilities ?? [])], documented.capabilities,
      `${preset.name} capabilities disagree with the catalog`);
  }
  const freecode = catalogById.get('freecode');
  assert.ok(freecode, 'catalog/providers.toml must ship freecode');
  assert.equal(freecode.dialect, 'freecode');
  assert.ok(freecode.capabilities.includes('chat'));
  assert.equal(freecode.authType, 'oauth');
  assert.equal(freecode.platform, 'freecode');
  const preset = allPresets.find((item) => item.name === 'Freecode');
  assert.ok(preset, 'the panel Freecode preset is missing');
  assert.equal(preset.dialect, freecode.dialect);
  assert.equal(preset.baseUrl, freecode.baseUrl);
  assert.equal(preset.auth, freecode.authType);
  assert.equal(preset.platform, freecode.platform);
  assert.deepEqual([...preset.capabilities], freecode.capabilities);
  assert.equal(DIALECT_BASE_URLS.freecode, freecode.baseUrl);
});

test('capability-gated media presets copy their catalog templates', () => {
  const ids = ['fish-audio', 'elevenlabs', 'deepgram', 'stability-ai'];
  assert.deepEqual(ids.filter((id) => !catalogById.has(id)), []);
  for (const id of ids) {
    const template = catalogById.get(id);
    const preset = allPresets.find((item) => item.name === template.label);
    assert.ok(preset, `catalog provider ${id} (${template.label}) has no panel preset`);
    assert.equal(preset.dialect, template.dialect);
    assert.equal(preset.baseUrl, template.baseUrl);
    assert.equal(preset.auth, template.authType);
    assert.equal(preset.authName ?? '', template.authName);
    assert.equal(preset.authPrefix ?? '', template.authPrefix);
    assert.equal(template.capabilities.length, 1);
    assert.deepEqual([...preset.capabilities], template.capabilities);
    assert.deepEqual({ ...(preset.routeOverrides ?? {}) }, template.routeOverrides);
  }
});

test('GPU setup follows engine pins, command previews, and credential parsing', async () => {
  const {
    DEFAULT_VLLM_VERSION, VLLM_IMAGE, BASALT_VERSION, BASALT_CUDA_IMAGE,
    catalogEngines, engineWantsModelFile, engineWantsBasaltFile,
    serveCommandArgv, serveCommandPreview, parseModalCredentials,
    BASALT_DEFAULT_CONTEXT, BASALT_MAX_RUNNING, basaltMaxRunning, basaltConversionWarning,
    normalizeEngineDraft, engineApplyFields, modalBaseUrl,
  } = await import('../gpu-setup-model.js');
  assert.equal(DEFAULT_VLLM_VERSION, '0.35.0');
  assert.equal(VLLM_IMAGE, 'vllm/vllm-openai:v0.35.0');
  assert.equal(BASALT_VERSION, 'v0.11.0');
  assert.equal(BASALT_CUDA_IMAGE, 'nvidia/cuda:13.0.2-runtime-ubuntu24.04');
  const catalog = {
    gpus: [{ id: 'B300', compute_capability: '10.3', vram_gb: 288 }],
    platforms: [{ id: 'modal', gpus: [{ id: 'B300' }] }],
    engines: [
      { id: 'vllm', label: 'vLLM', model_file: 'safetensors' },
      { id: 'llamacpp', label: 'llama.cpp', model_file: 'gguf' },
      { id: 'basalt', label: 'Basalt', model_file: 'basalt' },
    ],
  };
  assert.equal(catalogEngines(catalog).find((e) => e.id === 'basalt').model_file, 'basalt');
  assert.equal(engineWantsModelFile(catalog, 'basalt'), true);
  assert.equal(engineWantsBasaltFile(catalog, 'basalt'), true);
  assert.equal(engineWantsBasaltFile(catalog, 'llamacpp'), false);
  const baseDraft = { engine: 'vllm', gpu: 'B300', workspace: 'fixture', repo: 'org/model', accountId: 'a', mode: 'streaming', weightQuant: 'none', kvCacheDtype: 'auto' };
  assert.match(serveCommandArgv({ engine: 'basalt', modelPath: 'org/model', modelFile: 'pack.basalt', context: 8192, parallel: 4, kvType: 'int8' }).join(' '),
    /bin\/basalt serve --model pack\.basalt --alias org\/model --kv int8 --max-context 8192 --max-running 4/);
  assert.equal(BASALT_DEFAULT_CONTEXT, 131072);
  assert.equal(BASALT_MAX_RUNNING, 64);
  const basaltEmpty = { ...baseDraft, engine: 'basalt', modelFile: '' };
  assert.equal(normalizeEngineDraft(basaltEmpty, catalog).maxModelLen, 131072);
  assert.equal(engineApplyFields(basaltEmpty, catalog).model_file, undefined);
  assert.equal(engineApplyFields(basaltEmpty, catalog, { clearModelFile: true }).model_file, null);
  assert.equal(engineApplyFields({ ...basaltEmpty, modelFile: 'pack.basalt' }, catalog).model_file, 'pack.basalt');
  assert.match(basaltConversionWarning(basaltEmpty, catalog), /Are you sure\?/);
  assert.equal(basaltConversionWarning({ ...basaltEmpty, modelFile: 'pack.basalt' }, catalog), null);
  assert.equal(basaltMaxRunning({ ...basaltEmpty, gpu: 'B300' }, catalog), null);
  const basaltPreview = { ...basaltEmpty, workspace: 'fixture', accountId: 'a', sessions: 1 };
  assert.doesNotMatch(serveCommandPreview(basaltPreview, catalog), /--max-running/);
  assert.match(serveCommandPreview({ ...basaltPreview, maxNumSeqs: 64 }, catalog), /--max-running 64/);
  assert.match(serveCommandPreview({ ...baseDraft, workspace: 'fixture', accountId: 'a', sessions: 4 }, catalog), /--max-num-seqs 4/);
  assert.equal(modalBaseUrl(baseDraft), 'https://fixture--manarouter-rental-a-model-streaming-b300-serve.modal.run');
  const parsed = parseModalCredentials('modal token set --token-id ak-one --token-secret as-two\nModal-Key: wk-three\nModal-Secret: ws-four');
  assert.equal(parsed.apiTokenId, 'ak-one');
  assert.equal(parsed.proxyTokenSecret, 'ws-four');
  assert.equal(parsed.complete, true);
});

test('At a glance averages remaining quota per service and plan across accounts', () => {
  const provider = {
    id: 'codex',
    label: 'OpenAI Codex',
    model_plans: [
      { id: 'plus', label: 'Plus' },
      { id: 'pro', label: 'Pro' },
    ],
  };
  const rowA = { provider, account: { id: 'a1', model_plan: 'plus' }, key: 'codex\u0000a1' };
  const rowB = { provider, account: { id: 'a2', model_plan: 'plus' }, key: 'codex\u0000a2' };
  const rowC = { provider, account: { id: 'a3' }, key: 'codex\u0000a3' };
  const records = new Map([
    [rowA.key, {
      windows: [
        { key: '5h', family: 'session', fraction_reported: true, remaining_percentage: 80, total: 100, reset_at: '2026-12-27T02:00:00Z' },
        { key: '1w', family: 'weekly', fraction_reported: true, remaining_percentage: 60, total: 100, reset_at: '2026-12-30T00:00:00Z' },
      ],
    }],
    [rowB.key, {
      windows: [
        { key: '5h', family: 'session', fraction_reported: true, remaining_percentage: 40, total: 100, reset_at: '2026-12-27T01:00:00Z' },
        { key: '1w', family: 'weekly', fraction_reported: true, remaining_percentage: 80, total: 100, reset_at: '2026-12-31T00:00:00Z' },
      ],
    }],
    [rowC.key, {
      plan: 'pro',
      windows: [
        { key: '5h', family: 'session', fraction_reported: true, remaining_percentage: 90, total: 100, reset_at: '2026-12-27T03:00:00Z' },
      ],
    }],
  ]);

  const result = summarizeGlance([{ provider, rows: [rowA, rowB, rowC] }], records);
  assert.equal(result.length, 1);
  assert.equal(result[0].plans.length, 2);

  const plus = result[0].plans.find((p) => p.planKey === 'plus');
  assert.equal(plus.planLabel, 'Plus');
  assert.equal(plus.accountCount, 2);
  assert.equal(plus.firstRow, rowA);
  const plus5h = plus.windows.find((w) => w.id === '5h');
  assert.equal(plus5h.avgRemaining, 60);
  assert.equal(plus5h.minRemaining, 40);
  assert.equal(plus5h.maxRemaining, 80);
  assert.equal(plus5h.soonestResetAt, '2026-12-27T01:00:00Z');
  const plus1w = plus.windows.find((w) => w.id === '1w');
  assert.equal(plus1w.avgRemaining, 70);

  const pro = result[0].plans.find((p) => p.planKey === 'pro');
  assert.equal(pro.planLabel, 'pro');
  assert.equal(pro.accountCount, 1);
  assert.equal(pro.windows[0].avgRemaining, 90);
});
