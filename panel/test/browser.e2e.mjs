import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const origin = new URL(process.argv[2]);
assert.equal(origin.hostname, '127.0.0.1', 'the browser suite takes a disposable loopback panel URL');
const executablePath = process.env.CHROMIUM_EXECUTABLE || undefined;
const browser = await chromium.launch({ executablePath });
try {
  const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(10000);
  const failures = [];
  page.on('pageerror', (error) => failures.push(error.message));
  // The runner's panel and health probe use fixture listeners. Refuse all other destinations.
  await page.route('**/*', (route) => {
    const url = new URL(route.request().url());
    const relayOrigin = process.argv[3];
    return url.origin === origin.origin || url.origin === relayOrigin ? route.continue() : route.abort();
  });
  await page.goto(new URL('/#/accounts', origin).href);
  const nav = page.getByRole('navigation', { name: 'Primary' });
  assert.equal(await nav.isHidden(), true);
  await page.getByRole('button', { name: 'Add profile' }).click();
  await page.getByLabel('Profile ID').fill('operator');
  await page.getByLabel('Matching identities').fill('Fixture operator');
  await page.getByRole('button', { name: 'Save profiles' }).click();
  await page.getByText('Account profiles saved.', { exact: true }).waitFor();

  const menu = page.getByRole('button', { name: 'Menu' });
  await menu.click();
  await page.keyboard.press('Escape');
  assert.equal(await menu.getAttribute('aria-expanded'), 'false');
  await menu.click();
  await nav.getByRole('link', { name: 'Providers' }).click();
  await page.getByRole('heading', { name: 'Providers', exact: true }).waitFor();
  assert.equal(await nav.isHidden(), true);
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);

  await page.setViewportSize({ width: 1280, height: 800 });
  await page.locator('[data-provider-id="backup"] .provider-open').click();
  const headers = page.locator('.drawer-body details').filter({ has: page.getByText('Headers', { exact: true }) });
  await headers.locator('summary').click();
  await headers.getByRole('button', { name: 'Add entry' }).click();
  await headers.getByLabel('Key 1', { exact: true }).fill('X-Fixture');
  await headers.getByLabel('Value 1', { exact: true }).fill('kept');
  await headers.getByRole('button', { name: 'Add entry' }).click();
  await headers.getByRole('button', { name: 'Remove entry 2' }).click();
  const update = page.waitForResponse((response) =>
    new URL(response.url()).pathname === '/api/providers/backup' && response.request().method() === 'PUT');
  await headers.getByRole('button', { name: 'Save', exact: true }).click();
  const response = await update;
  assert.equal(response.status(), 200);
  assert.deepEqual(response.request().postDataJSON(), { headers: { 'X-Fixture': 'kept' } });

  await nav.getByRole('link', { name: 'Keys' }).click();
  await page.getByRole('button', { name: 'New key' }).click();
  await page.getByLabel('Label').fill('browser fixture');
  await page.getByRole('button', { name: 'Create key' }).click();
  const revealed = page.getByRole('dialog').locator('input[readonly]');
  await revealed.waitFor();
  assert.match(await revealed.inputValue(), /^mr-[a-f0-9]{50}$/);
  assert.deepEqual(failures, []);
} finally {
  await browser.close();
}
