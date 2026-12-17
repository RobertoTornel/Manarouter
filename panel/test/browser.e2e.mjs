// Lightweight browser smoke test for the panel's guarded login and client-key lifecycle.
// Uses an isolated mock API server; never contacts the user's Manarouter instance.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { extname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const repoRoot = new URL('../../', import.meta.url);
const require = createRequire(import.meta.url);
let browserType;
const browserName = process.env.BROWSER || 'chromium';
try {
  const playwright = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
  browserType = browserName === 'firefox' ? playwright.firefox : playwright.chromium;
  if (!browserType) throw new Error(`Unsupported browser: ${browserName}`);
} catch (error) {
  console.error(`Playwright unavailable: ${error.message}`);
  console.error(`Install Playwright and its ${browserName} browser; set PLAYWRIGHT_MODULE only if it is not resolvable from this checkout.`);
  process.exit(2);
}

const panelRoot = fileURLToPath(repoRoot);
const browserExecutable = process.env[browserName.toUpperCase() + '_EXECUTABLE'];
const mime = { '.css': 'text/css; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.html': 'text/html; charset=utf-8', '.svg': 'image/svg+xml' };
const accountProfiles = [];
const providers = [{
  id: 'local', label: 'Local test provider', dialect: 'open-ai',
  base_url: 'http://127.0.0.1:29999', enabled: true, accounts: [{ id: 'local-account', label: 'Local account', enabled: true, proxy: 'existing' }],
  models: [{ id: 'base-model' }, { id: 'flash-model' }],
}];
const sessionCookie = 'manarouter_session=isolated-e2e-session';
let authenticated = false;
let keyRecords = [];
let nextKeyId = 1;
let nextSecret = 1;
let resetCalls = 0;
let configReads = 0;
let configCheckAvailable = false;
let configRaw = JSON.stringify({ latency: { pool_idle_secs: 90, pool_max_idle_per_host: 4, hedge_width: 7, future_tuning: 'keep-me' }, providers: [] }, null, 2);
const server = createServer(async (req, res) => {
  const url = new URL(req.url, 'http://127.0.0.1');
  if (url.pathname === '/panel' || url.pathname === '/panel/') {
    res.writeHead(302, { location: '/panel/index.html' });
    return res.end();
  }
  if (url.pathname.startsWith('/panel/')) {
    const rel = decodeURIComponent(url.pathname.slice('/panel/'.length));
    const filePath = join(panelRoot, 'panel', rel);
    if (!filePath.startsWith(join(panelRoot, 'panel') + '/') || filePath.includes('..')) {
      res.writeHead(400); return res.end();
    }
    try {
      const content = await readFile(filePath);
      res.writeHead(200, { 'content-type': mime[extname(filePath)] ?? 'application/octet-stream' });
      return res.end(content);
    } catch {
      res.writeHead(404); return res.end();
    }
  }
  const send = (status, body, headers = {}) => {
    res.writeHead(status, { 'content-type': 'application/json', ...headers });
    res.end(JSON.stringify(body));
  };
  if (url.pathname === '/healthz') return send(200, {});
  const readJson = async () => {
    let text = '';
    for await (const chunk of req) text += chunk;
    return text ? JSON.parse(text) : {};
  };
  if (url.pathname === '/api/session' && req.method === 'GET') {
    const ok = req.headers.cookie?.includes(sessionCookie) && authenticated;
    return send(200, { authenticated: Boolean(ok), password_required: true });
  }
  if (url.pathname === '/api/login' && req.method === 'POST') {
    const body = await readJson();
    if (body.password !== 'test-only-password') {
      return send(401, { error: { code: 'invalid_password', message: 'Incorrect password.' } });
    }
    authenticated = true;
    return send(200, { authenticated: true }, { 'set-cookie': `${sessionCookie}; HttpOnly; Path=/; SameSite=Strict` });
  }
  if (!req.headers.cookie?.includes(sessionCookie) || !authenticated) {
    return send(401, { error: { code: 'unauthorized', message: 'Sign in required.' } });
  }
  if (url.pathname === '/api/health') return send(200, { version: 'e2e', uptime_secs: 1, snapshot: { digest: 'test' }, counts: { providers: 1, combos: 0, aliases: 0, keys: keyRecords.length, accounts: 1 } });
  if (url.pathname === '/api/combos') return send(200, { combos: [] });
  if (url.pathname === '/api/activity') return send(200, { entries: [] });
  if (url.pathname === '/api/config/problems') {
    return configCheckAvailable
      ? send(200, { problems: [], degraded: false })
      : send(503, { error: { code: 'check_unavailable', message: 'Configuration check temporarily unavailable.' } });
  }
  if (url.pathname === '/api/config/validate') return send(200, { problems: [] });
  if (url.pathname === '/api/config/raw' && req.method === 'GET') {
    configReads++;
    res.writeHead(200, { 'content-type': 'application/json; charset=utf-8' });
    return res.end(configRaw);
  }
  if (url.pathname === '/api/config/raw' && req.method === 'PUT') {
    configRaw = await new Promise((resolve, reject) => {
      let body = '';
      req.setEncoding('utf8');
      req.on('data', (chunk) => { body += chunk; });
      req.on('end', () => resolve(body));
      req.on('error', reject);
    });
    return send(200, JSON.parse(configRaw));
  }
  const manual = [
    { name: 'index', title: 'Manarouter manual' },
    { name: 'guides/staging-and-testing', title: 'Staging and testing' },
  ];
  if (url.pathname === '/api/docs') return send(200, { docs: manual });
  const doc = manual.find(({ name }) => url.pathname === `/api/docs/${encodeURIComponent(name)}`);
  if (doc) {
    const content = await readFile(join(panelRoot, 'docs', `${doc.name}.md`));
    res.writeHead(200, { 'content-type': 'text/markdown; charset=utf-8' });
    return res.end(content);
  }
  if (url.pathname === '/api/account-profiles' && req.method === 'GET') {
    const account = providers[0].accounts[0];
    return send(200, {
      profiles: accountProfiles,
      proxies: [{ id: 'existing', enabled: true }, { id: 'home', enabled: true }],
      credentials: [{ ...account, provider: 'local', effective_owner: account.owner, effective_proxy: account.proxy }],
    });
  }
  if (url.pathname === '/api/account-profiles' && req.method === 'PUT') {
    const { profiles } = await readJson();
    accountProfiles.splice(0, accountProfiles.length, ...profiles);
    return send(200, { saved: true });
  }
  if (url.pathname === '/api/providers' && req.method === 'GET') return send(200, { providers });
  if (url.pathname === '/api/providers/local/accounts/local-account/assignment' && req.method === 'PUT') {
    const patch = await readJson();
    if ('owner' in patch) assert.deepEqual(patch, { owner: 'local-operator' });
    else assert.deepEqual(patch, { proxy: 'home' });
    Object.assign(providers[0].accounts[0], patch);
    return send(200, { saved: true });
  }
  if (url.pathname === '/api/providers/local' && req.method === 'PUT') {
    Object.assign(providers[0], await readJson());
    return send(200, providers[0]);
  }
  if (url.pathname === '/api/ports') {
    const listener = { host: '127.0.0.1', port: server.address().port, running_port: server.address().port };
    return send(200, { relay: listener, control: listener });
  }
  if (url.pathname === '/api/keys' && req.method === 'GET') return send(200, { keys: keyRecords });
  if (url.pathname === '/api/keys' && req.method === 'POST') {
    const body = await readJson();
    const secret = `mr-e2e-secret-${nextSecret++}`;
    const key = { id: `key-${nextKeyId++}`, label: body.label ?? 'E2E key', enabled: true, prefix: secret.slice(0, 7), allow_models: [] };
    keyRecords.push(key);
    return send(201, { ...key, key: secret });
  }
  const rotate = url.pathname.match(/^\/api\/keys\/([^/]+)\/(?:rotate|regenerate)$/);
  if (rotate && req.method === 'POST') {
    resetCalls++;
    const key = keyRecords.find((item) => item.id === decodeURIComponent(rotate[1]));
    if (!key) return send(404, { error: { code: 'not_found', message: 'Key not found.' } });
    const secret = `mr-e2e-secret-${nextSecret++}`;
    key.prefix = secret.slice(0, 7);
    return send(200, { ...key, key: secret });
  }
  return send(404, { error: { code: 'not_found', message: `No mock route: ${req.method} ${url.pathname}` } });
});

const address = await new Promise((resolve, reject) => {
  server.once('error', reject);
  server.listen(0, '127.0.0.1', () => resolve(server.address()));
});
const browser = await browserType.launch({ headless: true, ...(browserExecutable ? { executablePath: browserExecutable } : {}) });
const context = await browser.newContext();
const page = await context.newPage();
page.on('console', (message) => { if (message.type() === 'error') console.error(`browser console: ${message.text()}`); });
page.on('pageerror', (error) => console.error(`browser page error: ${error.message}`));
try {
  await page.route('**/api/**', async (route) => {
    // Requests go to this test's ephemeral HTTP origin, not a live configured application.
    await route.continue();
  });
  await page.goto(`http://127.0.0.1:${address.port}/panel/index.html`);
  await page.getByRole('textbox', { name: 'Panel password' }).waitFor();
  await page.getByRole('textbox', { name: 'Panel password' }).fill('test-only-password');
  await page.getByRole('button', { name: 'Sign in' }).click();
  await assertEventually(() => page.locator('#shell').evaluate((node) => !node.hidden));
  await page.getByRole('region', { name: 'Relay' }).getByText('Online').waitFor();
  const unavailable = page.getByRole('heading', { name: 'Configuration check unavailable' });
  await unavailable.waitFor();
  assert.equal(await page.getByText('Panel started degraded').count(), 0);
  configCheckAvailable = true;
  await page.getByRole('button', { name: 'Retry check' }).click();
  await unavailable.waitFor({ state: 'hidden' });
  await page.getByRole('link', { name: 'Keys' }).click();
  await page.getByRole('button', { name: 'New key' }).click();
  await page.getByLabel('Label').fill('browser e2e key');
  await page.getByRole('button', { name: 'Create key' }).click();
  const createdDialog = page.getByRole('dialog');
  await assertEventually(() => createdDialog.locator('input[readonly]').inputValue().then((value) => value === 'mr-e2e-secret-1'));
  await createdDialog.getByRole('button', { name: 'I’ve stored it — close' }).click();

  const keyRow = page.getByRole('row').filter({ hasText: 'browser e2e key' });
  await keyRow.getByRole('button', { name: 'Rotate' }).click();
  const confirm = page.getByRole('dialog');
  await confirm.getByRole('button', { name: 'Rotate key' }).click();
  const rotatedDialog = page.getByRole('dialog');
  await assertEventually(() => rotatedDialog.locator('input[readonly]').inputValue().then((value) => value === 'mr-e2e-secret-2'));
  assert.equal(resetCalls, 1, 'rotation should call the mock API once');
  await rotatedDialog.getByRole('button', { name: 'I’ve stored it — close' }).click();
  assert.equal((await page.locator('body').innerText()).includes('mr-e2e-secret-2'), false, 'the plaintext key must not remain rendered after its reveal dialog closes');
  await page.getByRole('link', { name: 'Settings' }).click();
  const lowResource = page.getByRole('checkbox', { name: 'Low-resource profile' });
  const rawConfig = page.getByRole('textbox', { name: 'Raw configuration file contents' });
  await assertEventually(async () => await rawConfig.inputValue() === configRaw);
  assert.equal(configReads, 2, 'the settings cards share a read and the raw editor reads its own copy');
  await lowResource.check();
  await page.getByRole('button', { name: 'Save pool settings' }).click();
  await assertEventually(() => page.getByText('Saved · relay restart required').count().then((count) => count === 1));
  const savedConfig = JSON.parse(configRaw);
  assert.equal(savedConfig.latency.pool_idle_secs, 30);
  assert.equal(savedConfig.latency.pool_max_idle_per_host, 2);
  assert.equal(savedConfig.latency.hedge_width, 7, 'unrelated latency values must be preserved');
  assert.equal(savedConfig.latency.future_tuning, 'keep-me', 'unknown raw fields must be preserved');
  await page.getByRole('link', { name: 'Documentation' }).click();
  await page.getByRole('link', { name: 'Stage and test on ports 20903 and 20904' }).click();
  await page.getByRole('heading', { name: 'Staging and testing', exact: true }).waitFor();
  assert.match(new URL(page.url()).hash, /guides%2Fstaging-and-testing$/);
  await page.goBack();
  await page.getByRole('heading', { name: 'Manarouter manual', exact: true }).waitFor();
  await page.getByRole('navigation', { name: 'Primary' }).getByRole('link', { name: 'Accounts' }).click();
  await page.getByRole('button', { name: 'Add profile' }).click();
  await page.getByLabel('Profile ID').fill('local-operator');
  await page.getByLabel('Matching identities').fill('member@example.invalid');
  await page.getByRole('button', { name: 'Save profiles' }).click();
  await assertEventually(async () => accountProfiles[0]?.aliases?.[0] === 'member@example.invalid');
  await page.getByRole('navigation', { name: 'Primary' }).getByRole('link', { name: 'Providers' }).click();
  await page.locator('[data-provider-id="local"] .provider-open').click();
  await page.getByRole('button', { name: 'Edit account profile for Local account' }).click();
  await page.getByRole('combobox', { name: 'Search account profiles' }).fill('local-oper');
  await page.getByRole('option', { name: /local-operator/ }).click();
  await assertEventually(async () => providers[0].accounts[0].owner === 'local-operator');
  const drawer = page.locator('.drawer-body');
  for (const section of ['Connection details', 'Timeouts', 'Headers', 'Route overrides']) {
    const summary = drawer.locator('summary').filter({ hasText: new RegExp(`^${section}$`) });
    await summary.click();
    assert.equal(await summary.evaluate((node) => node.parentElement.open), true);
    await summary.click();
    assert.equal(await summary.evaluate((node) => node.parentElement.open), false);
  }
  const headers = drawer.locator('details').filter({ has: page.getByText('Headers', { exact: true }) });
  await headers.locator('summary').click();
  await headers.getByRole('button', { name: 'Add entry' }).click();
  await headers.getByLabel('Key 1', { exact: true }).fill('X-Test-Header');
  await headers.getByLabel('Value 1', { exact: true }).fill('draft');
  await headers.getByRole('button', { name: 'Add entry' }).click();
  await headers.getByRole('button', { name: 'Remove entry 2' }).click();
  assert.equal(await headers.getByLabel('Key 1', { exact: true }).inputValue(), 'X-Test-Header');
  assert.equal(await headers.getByLabel('Value 1', { exact: true }).inputValue(), 'draft');
  await headers.getByRole('button', { name: 'Save', exact: true }).click();
  await assertEventually(async () => providers[0].headers?.['X-Test-Header'] === 'draft');
  await page.locator('#nav-list [data-route="proxies"]').click();
  await page.getByRole('button', { name: 'Add proxy' }).waitFor();
  await page.getByText('local / Local account · existing', { exact: true }).click();
  await page.getByLabel('Proxy', { exact: true }).selectOption('home');
  await page.getByRole('button', { name: 'Save assignment' }).click();
  await page.getByText('local / Local account · home', { exact: true }).waitFor();
  assert.equal(providers[0].accounts[0].owner, 'local-operator');
  await page.locator('#nav-list [data-route="providers"]').click();
  await page.locator('[data-provider-id="local"] .provider-open').click();
  await page.getByRole('button', { name: 'Edit', exact: true }).first().click();
  await page.getByRole('tab', { name: 'Plans' }).click();
  await page.getByRole('button', { name: 'Add plan' }).click();
  await page.getByLabel('Model plan id 1').fill('free');
  const modelPicker = page.getByRole('combobox', { name: 'Model for plan 1' });
  await modelPicker.fill('flash');
  await page.getByRole('option', { name: 'flash-model' }).click();
  await page.getByRole('button', { name: 'Save changes' }).click();
  await assertEventually(async () => providers[0].model_plans?.[0]?.models?.[0] === 'flash-model');
  await page.setViewportSize({ width: 390, height: 844 });
  const menu = page.getByRole('button', { name: 'Menu' });
  const nav = page.getByRole('navigation', { name: 'Primary' });
  assert.equal(await nav.isHidden(), true);
  await menu.click();
  await page.keyboard.press('Escape');
  assert.equal(await menu.getAttribute('aria-expanded'), 'false');
  await menu.click();
  await nav.getByRole('link', { name: 'Proxies' }).click();
  await page.getByRole('heading', { name: 'Proxy endpoints' }).waitFor();
  assert.equal(await nav.isHidden(), true);
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  authenticated = false;
  await page.evaluate(() => { location.hash = '#/keys'; });
  await page.getByRole('textbox', { name: 'Panel password' }).waitFor();
  assert.equal(await page.locator('#shell').isHidden(), true);
  console.log('PASS: login, client keys, settings, proxies, provider disclosures, draft preservation, account profiles, model plans, documentation, mobile navigation, and session expiry');
} finally {
  await browser.close();
  await new Promise((resolve) => server.close(resolve));
}

async function assertEventually(predicate, timeoutMs = 5000) {
  const started = Date.now();
  while (Date.now() - started < timeoutMs) {
    if (await predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  assert.fail('Timed out waiting for browser UI state');
}
