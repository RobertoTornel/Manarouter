import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';
import { request, onUnauthorized } from '../api.js';
import { comboActivityView } from '../combo-live.js';
import { mergeQuotaRecord, moveStep, quotaAccountVisible, remapParticipants, relayProbeUrl, stepAccountSelection } from '../format.js';
import { renderMarkdown } from '../markdown.js';
import { parseRequestOverrides, requestOverridesText } from '../model-overrides.js';
import { createPoller } from '../poll.js';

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

const panelPath = join(dirname(fileURLToPath(import.meta.url)), '..');
const repoPath = join(panelPath, '..');
const providersSource = readFileSync(join(panelPath, 'view-providers.js'), 'utf8');
const providerCatalogToml = readFileSync(join(repoPath, 'catalog/providers.toml'), 'utf8');
const dialectRust = readFileSync(join(repoPath, 'crates/mr-core/src/dialect.rs'), 'utf8');

function balancedLiteral(text, opener) {
  const start = text.indexOf(opener);
  assert.notEqual(start, -1, `${opener} not found in view-providers.js`);
  const open = opener[opener.length - 1];
  const close = open === '{' ? '}' : ']';
  let depth = 0;
  for (let i = start + opener.length - 1; i < text.length; i += 1) {
    const ch = text[i];
    if (ch === "'" || ch === '"' || ch === '`') {
      const quote = ch;
      i += 1;
      while (i < text.length && text[i] !== quote) {
        if (text[i] === '\\') i += 1;
        i += 1;
      }
      continue;
    }
    if (ch === open) depth += 1;
    else if (ch === close) {
      depth -= 1;
      if (depth === 0) return text.slice(start + opener.length - 1, i + 1);
    }
  }
  throw new Error(`unterminated literal after ${opener}`);
}

function withoutLineComments(text) {
  return text.split('\n').filter((line) => !line.trimStart().startsWith('//')).join('\n');
}

const offeredDialects = vm.runInNewContext(balancedLiteral(providersSource, 'const DIALECTS = ['));
const capabilityTable = vm.runInNewContext(balancedLiteral(providersSource, 'const CAPABILITIES = ['));
const capabilityGroups = vm.runInNewContext(balancedLiteral(providersSource, 'const CAPABILITY_GROUPS = ['));
const defaultCapabilities = vm.runInNewContext(balancedLiteral(providersSource, 'const DEFAULT_CAPABILITIES = ['));
const dialectCapabilities = vm.runInNewContext(
  `(${balancedLiteral(withoutLineComments(providersSource), 'const DIALECT_CAPABILITIES = {')})`,
);
const providerPresets = vm.runInNewContext(
  `(${balancedLiteral(withoutLineComments(providersSource), 'const PROVIDER_PRESETS = {')})`,
);
const offeredAuthKinds = vm.runInNewContext(balancedLiteral(providersSource, 'const AUTH_KINDS = ['))
  .map(([kind]) => kind);
const dialectBaseUrls = vm.runInNewContext(
  `(${balancedLiteral(withoutLineComments(providersSource), 'const DIALECT_BASE_URLS = {')})`,
);

function rustCapabilityVariants() {
  const start = dialectRust.indexOf('pub enum Capability {');
  assert.notEqual(start, -1, 'pub enum Capability not found in crates/mr-core/src/dialect.rs');
  const end = dialectRust.indexOf('\n}', start);
  assert.notEqual(end, -1, 'unterminated Capability enum in crates/mr-core/src/dialect.rs');
  return [...dialectRust.slice(start, end).matchAll(
    /^\s{4}([A-Z][A-Za-z0-9]*)\s*(?:=\s*\d+)?,/gm,
  )].map((match) => match[1]);
}

function kebabVariant(variant) {
  return variant.replace(/([a-z0-9])([A-Z])/g, '$1-$2').toLowerCase();
}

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

test('panel dialect spellings match the Rust dialect enum', () => {
  assert.equal(new Set(offeredDialects).size, offeredDialects.length, 'DIALECTS has a duplicate');
  for (const dialect of offeredDialects) {
    assert.ok(DialectSpellings.has(dialect), `${dialect} is not a serde Dialect spelling`);
  }
  assert.deepEqual(
    [...offeredDialects].sort(),
    [...DialectSpellings].sort(),
    'DIALECTS must offer every serializeable Dialect and no spelling the backend rejects',
  );
});

const retiredDialectBlock = dialectRust.slice(
  dialectRust.indexOf('pub const RETIRED:'),
  dialectRust.indexOf('];', dialectRust.indexOf('pub const RETIRED:')) + 2,
);
const retiredDialectSpellings = new Set(
  [...retiredDialectBlock.matchAll(/Self::([A-Z][A-Za-z0-9]*)/g)].map((match) => kebabVariant(match[1])),
);
const DialectSpellings = new Set(
  [...dialectRust.matchAll(/^\s{4}([A-Z][A-Za-z0-9]*) = \d+,$/gm)]
    .filter((match) => dialectRust.indexOf('pub enum Dialect {') < match.index)
    .filter((match) => match.index < dialectRust.indexOf('\n}', dialectRust.indexOf('pub enum Dialect {')))
    .map((match) => kebabVariant(match[1]))
    .filter((spelling) => !retiredDialectSpellings.has(spelling)),
);

test('capability ids match the Rust enum in order, with complete groups', () => {
  assert.deepEqual(
    Array.from(capabilityTable, (capability) => capability.id),
    rustCapabilityVariants().map(kebabVariant),
    'CAPABILITIES must list exactly the Capability variants in enum order',
  );
  assert.deepEqual(
    Array.from(capabilityGroups, (group) => group.id),
    ['Text', 'Audio', 'Images and video', 'Other'],
  );
  const groupIds = new Set(capabilityGroups.map((group) => group.id));
  const seen = new Set();
  for (const capability of capabilityTable) {
    assert.ok(!seen.has(capability.id), `duplicate capability id ${capability.id}`);
    seen.add(capability.id);
    for (const key of ['label', 'group', 'hint']) {
      assert.equal(typeof capability[key], 'string', `${capability.id} is missing ${key}`);
    }
    assert.ok(capability.label.length > 0 && capability.hint.length > 0, capability.id);
    assert.ok(groupIds.has(capability.group), `${capability.id} uses unknown group ${capability.group}`);
  }
  for (const group of capabilityGroups) {
    assert.ok(group.hint.length > 0, `${group.id} has no group hint`);
    assert.ok(capabilityTable.some((capability) => capability.group === group.id), group.id);
  }
});

test('the capability helper keeps table order and drops unknown ids', () => {
  const start = providersSource.indexOf('function capabilityIds(');
  assert.notEqual(start, -1);
  const end = providersSource.indexOf('\n}', start);
  const context = vm.createContext({ CAPABILITIES: capabilityTable });
  vm.runInContext(providersSource.slice(start, end + 2), context);
  const idsFor = (selected) => {
    context.selected = selected;
    return [...vm.runInContext('capabilityIds(selected)', context)];
  };
  assert.deepEqual(idsFor([]), []);
  assert.deepEqual(idsFor(['models', 'chat']), ['chat', 'models']);
  assert.deepEqual(idsFor(['models', 'chat', 'models']), ['chat', 'models']);
  assert.deepEqual(idsFor(new Set(['models', 'chat'])), ['chat', 'models']);
  assert.deepEqual(idsFor(['teleport']), []);
  assert.deepEqual(idsFor(['models', 'teleport', 'chat']), ['chat', 'models']);
});

test('dialect capabilities cover every offered dialect in table order', () => {
  assert.deepEqual(
    Object.keys(dialectCapabilities).sort(),
    [...offeredDialects].sort(),
    'DIALECT_CAPABILITIES must have exactly one row per offered dialect',
  );
  const known = new Set(Array.from(capabilityTable, (capability) => capability.id));
  for (const [dialect, rows] of Object.entries(dialectCapabilities)) {
    assert.ok(offeredDialects.includes(dialect), `${dialect} is not offered`);
    assert.equal(new Set(rows).size, rows.length, `${dialect} has duplicate capabilities`);
    for (const id of rows) assert.ok(known.has(id), `${dialect} has unknown capability ${id}`);
  }
  assert.equal(dialectCapabilities.freecode.includes('chat'), true,
    'Freecode must offer chat so /v1/chat/completions can reach its Messages upstream');
  assert.equal(defaultCapabilities.includes('chat'), true);
  assert.ok(defaultCapabilities.includes('fine-tuning') && defaultCapabilities.includes('search'));
});

test('every provider preset is complete, uniquely named, and has an offered auth kind and dialect', () => {
  const all = [...providerPresets.providers, ...providerPresets.platforms];
  const seen = new Set();
  for (const preset of all) {
    assert.ok(offeredDialects.includes(preset.dialect), `${preset.name} uses ${preset.dialect}`);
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
  const oauthPresets = all.filter((preset) => preset.auth === 'oauth');
  assert.ok(oauthPresets.length >= 4, 'the OAuth presets went missing');
  const oauthPlatforms = Object.fromEntries(
    oauthPresets.filter((preset) => preset.platform)
      .map((preset) => [preset.dialect, preset.platform]),
  );
  for (const dialect of Object.keys(oauthPlatforms)) {
    const mixed = all.some((preset) => preset.dialect === dialect && preset.auth !== 'oauth');
    if (!mixed) assert.deepEqual(
      all.filter((preset) => preset.dialect === dialect && preset.auth !== 'oauth').map((preset) => preset.name),
      [],
      `${dialect} is OAuth-only but also has a non-OAuth preset`,
    );
  }
  const modal = all.filter((preset) => preset.name === 'Modal vLLM');
  assert.equal(modal.length, 1);
  assert.equal(modal[0].dialect, 'modal-vllm');
  assert.equal(modal[0].auth, 'modal');
  assert.match(modal[0].hint, /HTTPS public URL/i);
  assert.match(modal[0].hint, /Token ID\.Token Secret/i);
  const byName = new Map(all.map((preset) => [preset.name, preset]));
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
  for (const preset of [...providerPresets.providers, ...providerPresets.platforms]
    .filter((item) => item.auth === 'oauth')) {
    assert.ok(
      pairs.has(`${preset.dialect}|${preset.platform}`),
      `catalog/providers.toml has no OAuth provider for ${preset.dialect} / ${preset.platform}`,
    );
  }
  assert.match(
    providersSource,
    /const DIALECT_OAUTH_PLATFORMS = Object\.freeze\(Object\.fromEntries\(\s*PROVIDER_PRESETS\.platforms/,
  );
});

test('provider presets agree with the matching catalog templates', () => {
  const all = [...providerPresets.providers, ...providerPresets.platforms];
  const agrees = (a, b) => a === b || a.startsWith(`${b}/`) || b.startsWith(`${a}/`);
  const aliases = new Map([
    ['Google Gemini', 'gemini'],
    ['Codex', 'openai-codex'],
    ['Copilot', 'github-copilot'],
    ['Z Code', 'zcode'],
    ['Claude Code', 'claude-code'],
  ]);
  for (const preset of all) {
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
  assert.ok(freecode.capabilities.includes('chat'), 'the Freecode catalog template must declare chat');
  assert.equal(freecode.authType, 'oauth');
  assert.equal(freecode.platform, 'freecode');
  const preset = all.find((item) => item.name === 'Freecode');
  assert.ok(preset, 'the panel Freecode preset is missing');
  assert.equal(preset.dialect, freecode.dialect);
  assert.equal(preset.baseUrl, freecode.baseUrl);
  assert.equal(preset.auth, freecode.authType);
  assert.equal(preset.platform, freecode.platform);
  assert.deepEqual([...preset.capabilities], freecode.capabilities);
  assert.equal(dialectBaseUrls.freecode, freecode.baseUrl);
});

test('capability-gated media presets copy their catalog templates', () => {
  const ids = ['fish-audio', 'elevenlabs', 'deepgram', 'stability-ai'];
  assert.deepEqual(ids.filter((id) => !catalogById.has(id)), []);
  const all = [...providerPresets.providers, ...providerPresets.platforms];
  for (const id of ids) {
    const template = catalogById.get(id);
    const preset = all.find((item) => item.name === template.label);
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

test('provider form saves capabilities, seeds dialect defaults, and refuses empty ticks', () => {
  assert.match(providersSource, /checkbox\.input\.setAttribute\('data-capability', capability\.id\)/);
  assert.match(providersSource, /payload\.capabilities = selectedCapabilities;/);
  assert.match(providersSource, /function syncCapabilitiesToDialect\(dialectWire, capabilityBoxes\)/);
  assert.match(providersSource, /syncCapabilitiesToDialect\(dialectIn\.value, capabilityBoxes\)/);
  assert.match(providersSource, /unsupportedCapabilities\(dialectIn\.value, selectedCapabilities\)/);
  assert.match(
    providersSource,
    /isEdit && Array\.isArray\(p\.capabilities\) && p\.capabilities\.length > 0\s*\? new Set\(p\.capabilities\)\s*: new Set\(DIALECT_CAPABILITIES\[dialectIn\.value\] \?\? DEFAULT_CAPABILITIES\)/,
  );
  assert.match(
    providersSource,
    /field: 'capabilities',\s*message: 'A provider with no capabilities can serve nothing\. Tick at least one\.'/,
  );
  assert.match(providersSource, /\['capabilities', h\('span', \{ class: 'mono' \}, declaredCapabilities\.join\(', '\)\)\]/);
  assert.match(providersSource, /Array\.isArray\(p\.capabilities\) && p\.capabilities\.length\s*\? p\.capabilities\s*: DEFAULT_CAPABILITIES/);
});

test('GPU setup follows engine pins and engine-specific environments', async () => {
  const {
    DEFAULT_VLLM_VERSION, VLLM_IMAGE, BASALT_VERSION, BASALT_CUDA_IMAGE,
    catalogEngines, engineWantsModelFile, engineWantsBasaltFile, imageEnvironment,
    serveCommandArgv, serveCommandPreview, deploymentBundle, hfTokenApplyPayload, parseModalCredentials,
    BASALT_DEFAULT_CONTEXT, BASALT_MAX_RUNNING, basaltMaxRunning, basaltConversionWarning,
    normalizeEngineDraft, validateEngineFields, engineApplyFields,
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
  assert.deepEqual(imageEnvironment(baseDraft, catalog), [['VLLM_USE_FLASHINFER_SAMPLER', '0']]);
  assert.deepEqual(imageEnvironment({ ...baseDraft, engine: 'llamacpp' }, catalog), []);
  assert.deepEqual(imageEnvironment({ ...baseDraft, engine: 'basalt' }, catalog), []);
  assert.match(serveCommandArgv({ engine: 'basalt', modelPath: 'org/model', modelFile: 'pack.basalt', context: 8192, parallel: 4, kvType: 'int8' }).join(' '),
    /bin\/basalt serve --model pack\.basalt --alias org\/model --kv int8 --max-context 8192 --max-running 4/);
  assert.equal(BASALT_DEFAULT_CONTEXT, 131072);
  assert.equal(BASALT_MAX_RUNNING, 64);
  const basaltEmpty = { ...baseDraft, engine: 'basalt', modelFile: '' };
  assert.equal(normalizeEngineDraft(basaltEmpty, catalog).maxModelLen, 131072);
  assert.deepEqual(validateEngineFields(basaltEmpty, catalog), []);
  assert.equal(engineApplyFields(basaltEmpty, catalog).model_file, undefined);
  assert.equal(engineApplyFields(basaltEmpty, catalog, { clearModelFile: true }).model_file, null);
  assert.equal(engineApplyFields({ ...basaltEmpty, modelFile: 'pack.basalt' }, catalog).model_file, 'pack.basalt');
  assert.match(basaltConversionWarning(basaltEmpty, catalog), /Are you sure\?/);
  assert.equal(basaltConversionWarning({ ...basaltEmpty, modelFile: 'pack.basalt' }, catalog), null);
  assert.equal(basaltMaxRunning({ ...basaltEmpty, gpu: 'B300' }, catalog), null);
  // An unprobed Basalt draft's default `sessions: 1` must not surface as `--max-running 1`;
  // the preview matches the bundle, which omits the flag until a concurrency is known.
  const basaltPreview = { ...basaltEmpty, workspace: 'fixture', accountId: 'a', sessions: 1 };
  assert.doesNotMatch(serveCommandPreview(basaltPreview, catalog), /--max-running/);
  assert.match(serveCommandPreview({ ...basaltPreview, maxNumSeqs: 64 }, catalog), /--max-running 64/);
  assert.match(serveCommandPreview({ ...baseDraft, workspace: 'fixture', accountId: 'a', sessions: 4 }, catalog), /--max-num-seqs 4/);
  const converted = deploymentBundle({ ...basaltEmpty, maxModelLen: 131072 }, {}, catalog);
  assert.match(converted.text, /repo = |REPO = "org\/model"/);
  assert.match(converted.text, /convert\.py/);
  assert.match(converted.text, /--checkpoint", SOURCE_DIR/);
  assert.match(converted.text, /--out", MODEL_PATH/);
  assert.match(converted.text, /HF_TOKEN/);
  assert.match(converted.text, /manarouter-hf-cache/);
  assert.match(converted.text, /modal\.Secret\.from_name\("manarouter-hf"\)/);
  assert.match(converted.text, /startup_timeout=3600/);
  assert.match(converted.notes.join('\n'), /Deploying pushes the selected HF token/);
  assert.match(converted.notes.join('\n'), /modal secret create manarouter-hf HF_TOKEN=\.\.\./);
  assert.doesNotMatch(converted.text, /--api-key/);
  for (const engine of ['vllm', 'llamacpp', 'basalt']) {
    const draft = { ...baseDraft, engine, modelFile: engine === 'llamacpp' ? 'm.gguf' : engine === 'basalt' ? 'p.basalt' : '' };
    const bundle = deploymentBundle(draft, {}, catalog);
    assert.doesNotMatch(bundle.text, /CUDA-12|needs CUDA 13\.1/);
    if (engine === 'vllm') {
      assert.match(bundle.text, /vllm\/vllm-openai:v0\.35\.0/);
      assert.match(bundle.text, /VLLM_USE_FLASHINFER_SAMPLER/);
    } else if (engine === 'llamacpp') {
      assert.match(bundle.text, /nvidia\/cuda:13\.5\.0-runtime-ubuntu24\.04/);
      assert.match(bundle.text, /llama-b13665-bin-ubuntu-cuda-13\.5-x64\.tar\.gz/);
      assert.doesNotMatch(bundle.text, /VLLM_USE_FLASHINFER_SAMPLER/);
    } else {
      assert.match(bundle.text, /nvidia\/cuda:13\.0\.2-runtime-ubuntu24\.04/);
      assert.match(bundle.text, /basalt-v0\.11\.0-linux-x64\.tar\.gz/);
      assert.match(bundle.text, /uv sync/);
      assert.match(bundle.text, /"--allowed-host", "\*"/);
      assert.match(bundle.text, /--model", MODEL_PATH/);
      assert.doesNotMatch(bundle.text, /--api-key/);
      assert.match(bundle.text, /requires_proxy_auth=True/);
      assert.doesNotMatch(bundle.text, /VLLM_USE_FLASHINFER_SAMPLER/);
    }
  }
  assert.deepEqual(hfTokenApplyPayload({ hfTokenNew: 'hf_fixture', hfTokenNewLabel: 'hub-main' }), {
    action: 'create-hf-token', token: { id: 'hub-main', label: 'hub-main', secret: 'hf_fixture' },
  });
  assert.equal(hfTokenApplyPayload({ hfTokenNew: '', hfTokenNewLabel: '' }), null);
  const parsed = parseModalCredentials('modal token set --token-id ak-one --token-secret as-two\nModal-Key: wk-three\nModal-Secret: ws-four');
  assert.equal(parsed.apiTokenId, 'ak-one');
  assert.equal(parsed.proxyTokenSecret, 'ws-four');
  assert.equal(parsed.complete, true);
});

test('GPU setup wires recorded Hugging Face tokens into the modal dialog and probe', () => {
  const rentalsSource = readFileSync(join(panelPath, 'view-gpu-rentals.js'), 'utf8');
  const modelFieldsSource = readFileSync(join(panelPath, 'gpu-model-fields.js'), 'utf8');
  assert.match(rentalsSource, /mod\.engineApplyFields\(draft, catalog, \{ clearModelFile: Boolean\(dep\) \}\)/);
  assert.match(rentalsSource, /selectControl\('hfTokenId', tokenChoices, state\.draft\.hfTokenId \|\| ''/);
  assert.match(rentalsSource, /state\.draft\.hfTokenId = value;/);
  assert.match(rentalsSource, /if \(d\.platform === 'modal' \|\| dep\) deployment\.hf_token = d\.hfTokenId \|\| null;/);
  assert.match(rentalsSource, /hfTokenId: dep\.hfToken \?\? '',/);
  assert.match(rentalsSource, /baseUrl: dep\.baseUrl \?\? '',/);
  assert.match(rentalsSource, /const baseUrl = asString\(d\.baseUrl\)\.trim\(\);/);
  assert.match(rentalsSource, /else if \(dep && dep\.baseUrl\) deployment\.base_url = null;/);
  assert.doesNotMatch(rentalsSource, /hf_token\s*:\s*d\.hfTokenNew/);
  assert.match(modelFieldsSource, /draft\.hfTokenId \? \{ hf_token_id: draft\.hfTokenId \} : \{\}/);
  assert.match(modelFieldsSource, /basalt: true, \.\.\.\(modelFile && modelFile\.toLowerCase\(\)\.endsWith\('\.basalt'\) \? \{ model_file: modelFile \} : \{\}\)/);
  assert.doesNotMatch(modelFieldsSource, /hf_token\s*:\s*draft\.hfToken/);
});

test('GPU rentals offers to install a missing Modal CLI without leaking secrets', () => {
  const rentalsSource = readFileSync(join(panelPath, 'view-gpu-rentals.js'), 'utf8');
  const cssSource = readFileSync(join(panelPath, 'gpu-rentals.css'), 'utf8');
  assert.match(rentalsSource, /Modal cli needed/);
  assert.match(rentalsSource, /outcome\.code === 'modal_cli_missing'/);
  assert.match(rentalsSource, /action: 'install-modal-cli'/);
  assert.match(rentalsSource, /button\('Accept'/);
  assert.match(rentalsSource, /rentals\?\.modal_cli/);
  assert.match(rentalsSource, /aria-busy/);
  assert.match(cssSource, /\.gpu-cli-needed/);
  assert.doesNotMatch(rentalsSource, /\.innerHTML\s*=/);
});

test('account profiles collapse by default and auto-save on close', () => {
  const accountsSource = readFileSync(join(panelPath, 'view-accounts.js'), 'utf8');
  assert.match(accountsSource, /h\('details', \{ class: 'disclosure', open: profile\._new \|\| profile\._open \|\| false \}\)/);
  assert.match(accountsSource, /details\.addEventListener\('toggle', \(\) => \{/);
  assert.match(accountsSource, /api\.put\('\/api\/account-profiles', \{ previous, profiles: payload \}\)/);
  assert.doesNotMatch(accountsSource, /Save profiles/);
  const rentalsSource = readFileSync(join(panelPath, 'view-gpu-rentals.js'), 'utf8');
  assert.match(rentalsSource, /function addHfTokenFlow/);
  assert.match(rentalsSource, /action: 'create-hf-token'/);
  assert.match(rentalsSource, /https:\/\/huggingface\.co\/settings\/tokens/);
  assert.doesNotMatch(rentalsSource, /\.innerHTML\s*=/);
});

test('At a glance averages remaining quota per service and plan across accounts', async () => {
  const { summarizeGlance } = await import(new URL('../view-quota.js', import.meta.url));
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
  // remaining: (80 + 40) / 2 = 60
  assert.equal(plus5h.avgRemaining, 60);
  assert.equal(plus5h.minRemaining, 40);
  assert.equal(plus5h.maxRemaining, 80);
  assert.equal(plus5h.soonestResetAt, '2026-12-27T01:00:00Z');
  const plus1w = plus.windows.find((w) => w.id === '1w');
  // remaining: (60 + 80) / 2 = 70
  assert.equal(plus1w.avgRemaining, 70);

  const pro = result[0].plans.find((p) => p.planKey === 'pro');
  assert.equal(pro.planLabel, 'pro');
  assert.equal(pro.accountCount, 1);
  assert.equal(pro.windows[0].avgRemaining, 90);
});

test('keys rate limits and 1-click plan pickers preserve panel contracts', () => {
  const keysSource = readFileSync(join(panelPath, 'view-keys.js'), 'utf8');
  assert.match(keysSource, /Enforce rate limits per IP/);
  assert.match(keysSource, /data-field.*limits\.\$\{key\}/);
  assert.match(keysSource, /per_ip:\s*perIp\.input\.checked/);

  assert.match(providersSource, /class:\s*'input plan-select'/);
  assert.match(providersSource, /planSel\.addEventListener\('change'/);

  const quotaSource = readFileSync(join(panelPath, 'view-quota.js'), 'utf8');
  assert.match(quotaSource, /class:\s*'input quota-plan-select'/);
  assert.match(quotaSource, /export function summarizeGlance/);
});
