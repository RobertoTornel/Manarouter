import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { readFile } from 'node:fs/promises';

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const origin = new URL(process.argv[2]);
assert.equal(origin.hostname, '127.0.0.1', 'the browser suite takes a disposable loopback panel URL');
const executablePath = process.env.CHROMIUM_EXECUTABLE || undefined;
const browser = await chromium.launch({ executablePath });
try {
  const context = await browser.newContext({ viewport: { width: 390, height: 844 } });
  const page = await context.newPage();
  page.setDefaultTimeout(10000);
  const failures = [];
  page.on('pageerror', (error) => failures.push(error.message));
  // The runner's panel and health probe use fixture listeners. Refuse all other destinations.
  await context.route('**/*', (route) => {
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
  // Profiles are collapsed by default; collapsing the open editor is the auto-save gesture.
  await page.locator('details.disclosure[open] > summary').first().click();
  await page.getByText('Account profiles saved.', { exact: true }).waitFor();
  await page.getByText('operator', { exact: true }).first().waitFor();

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
  await page.keyboard.press('Escape');
  await page.goto(new URL('/#/gpu-rentals', origin).href);
  await page.getByRole('button', { name: 'Add account' }).click();
  const account = page.getByRole('dialog', { name: 'Add account' });
  await account.locator('[data-field="account_id"]').fill('fixture-modal');
  await account.getByLabel('Workspace').fill('fixture');
  await account.getByLabel('Token ID', { exact: true }).fill('ak-fixture');
  await account.getByLabel('Token Secret', { exact: true }).fill('as-fixture');
  await account.getByLabel('Proxy ID', { exact: true }).fill('wk-fixture');
  await account.getByLabel('Proxy Secret', { exact: true }).fill('ws-fixture');
  const accountSaved = page.waitForResponse((response) =>
    new URL(response.url()).pathname === '/api/gpu/apply' && response.request().method() === 'POST');
  await account.getByRole('button', { name: 'Save account' }).click();
  const saved = await accountSaved;
  assert.equal(saved.status(), 200);
  assert.deepEqual(saved.request().postDataJSON().account, {
    id: 'fixture-modal', label: '', platform: 'modal', workspace: 'fixture',
    api_token_id: 'ak-fixture', api_token_secret: 'as-fixture',
    token_id: 'wk-fixture', token_secret: 'ws-fixture',
  });
  await account.waitFor({ state: 'hidden' });

  async function choosePlatform(dialog, name) {
    await dialog.getByRole('combobox', { name: 'Platform', exact: true }).click();
    const option = dialog.getByRole('listbox').getByRole('option', { name, exact: true });
    await option.hover();
    assert.equal(await option.isVisible(), true);
    await option.click();
  }

  await page.getByRole('button', { name: 'Add model' }).click();
  const modelDialog = page.getByRole('dialog', { name: 'Add model' });
  const modelPlatform = modelDialog.getByRole('combobox', { name: 'Platform', exact: true });
  await modelPlatform.click();
  const modelPlatforms = modelDialog.getByRole('listbox');
  await modelPlatforms.getByRole('option').first().hover();
  assert.equal(await modelPlatforms.isVisible(), true);
  await page.keyboard.press('Escape');
  assert.equal(await modelDialog.isVisible(), true);
  assert.equal(await modelPlatforms.isHidden(), true);
  await modelPlatform.press('ArrowDown');
  await modelPlatform.press('Enter');
  assert.equal(await modelPlatforms.isHidden(), true);

  const colabSpecs = '/api/gpu/lanes/colab/specs';
  let specReads = 0;
  await page.route(`**${colabSpecs}`, (route) => {
    specReads++;
    assert.equal(route.request().method(), 'GET');
    return route.fulfill({ json: { specs: [
      { variant: 'VARIANT_GPU', accelerator: 'T4', shape: 'SHAPE_STANDARD', eligible: true },
      { variant: 'VARIANT_GPU', accelerator: 'A100', shape: 'SHAPE_HIGHMEM', eligible: false },
      { variant: 'VARIANT_CPU', accelerator: 'NONE', shape: 'SHAPE_STANDARD', eligible: true },
    ] } });
  });
  await choosePlatform(modelDialog, 'Colab');
  assert.equal(specReads, 0);
  await modelDialog.getByText(/Colab uses GPU runtimes/).waitFor();
  await modelDialog.getByRole('button', { name: 'View Colab GPUs' }).click();
  const colabGpus = page.getByRole('dialog', { name: 'Colab GPUs' });
  await colabGpus.getByRole('row', { name: 'T4 Standard Eligible', exact: true }).waitFor();
  await colabGpus.getByRole('row', { name: 'A100 High memory Ineligible', exact: true }).waitFor();
  assert.equal(await colabGpus.getByRole('row').count(), 3);
  assert.equal(specReads, 1);
  await page.keyboard.press('Escape');

  await page.getByRole('button', { name: 'Add model' }).click();
  await choosePlatform(modelDialog, 'Colab');
  await modelDialog.getByRole('button', { name: 'Create notebook', exact: true }).click();
  const notebookDialog = page.getByRole('dialog', { name: 'Colab notebook' });
  assert.equal(specReads, 1);
  await notebookDialog.getByRole('button', { name: 'Load eligible GPUs' }).click();
  const gpu = notebookDialog.getByRole('combobox', { name: 'GPU', exact: true });
  await gpu.click();
  await notebookDialog.getByRole('option', { name: 'T4', exact: true }).click();
  await notebookDialog.getByLabel('Model', { exact: true }).fill('fixture/model');
  assert.equal(await notebookDialog.getByLabel('Notebook type').inputValue(), 'llama_cpp');
  await page.route('**/api/gpu/probe', route => {
    const body = route.request().postDataJSON();
    assert.equal(body.repo, 'fixture/model');
    assert.equal(body.gguf, true);
    return route.fulfill({ json: {
      arch: { num_hidden_layers: 32, num_key_value_heads: 8, head_dim: 128 },
      gguf_files: [
        { file: 'model-Q4_K_M.gguf', bytes: 2147483648 },
        { file: 'model-Q8_0.gguf', bytes: 4294967296 },
      ],
    } });
  });
  await notebookDialog.getByRole('button', { name: 'Probe', exact: true }).click();
  const estimate = notebookDialog.locator('.gpu-concurrency-value');
  await estimate.getByText(/^\d+$/).waitFor();
  const initialEstimate = Number(await estimate.textContent());
  await notebookDialog.getByLabel('Context', { exact: true }).fill('8192');
  assert(Number(await estimate.textContent()) < initialEstimate);
  const longerContextEstimate = Number(await estimate.textContent());
  await notebookDialog.getByLabel('Cache quant', { exact: true }).selectOption('q8_0');
  assert(Number(await estimate.textContent()) > longerContextEstimate);
  await notebookDialog.getByLabel('Quant', { exact: true }).selectOption('Q8_0');
  const fetchNotebook = async (dialog, platform) => {
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      dialog.getByRole('button', { name: 'Download notebook' }).click(),
    ]);
    assert.equal(download.suggestedFilename(), `manarouter-${platform}.ipynb`);
    return JSON.parse(await readFile(await download.path(), 'utf8'));
  };
  const inferenceNotebook = await fetchNotebook(notebookDialog, 'colab');
  assert.equal(inferenceNotebook.nbformat, 4);
  assert.match(inferenceNotebook.cells[0].source, /Preferred accelerator: \*\*T4\*\*/);
  const settings = inferenceNotebook.cells.find(cell => cell.id === 'settings').source;
  assert.match(settings, /MODEL_REPO = "fixture\/model"/);
  assert.match(settings, /WEIGHT_QUANT = "Q8_0"/);
  assert.match(settings, /CACHE_QUANT = "q8_0"/);
  assert.match(settings, /CONTEXT = 8192/);
  const generation = inferenceNotebook.cells.find(cell => cell.id === 'generate').source;
  assert.match(generation, /--single-turn/);
  assert.doesNotMatch(generation, /--conversation/);
  await notebookDialog.getByLabel('Notebook type').selectOption('custom');
  assert.equal(await notebookDialog.getByLabel('Model', { exact: true }).isHidden(), true);
  await notebookDialog.getByLabel('Python code').fill("print('hello Colab')\n");
  const customNotebook = await fetchNotebook(notebookDialog, 'colab');
  assert.equal(customNotebook.cells[1].source, "print('hello Colab')\n");
  await page.keyboard.press('Escape');

  const fixtureKaggle = await page.request.post(new URL('/api/gpu/apply', origin).href, { data: {
    action: 'create-account',
    account: { id: 'fixture-kaggle', platform: 'kaggle' },
  } });
  assert.equal(fixtureKaggle.status(), 200);
  await page.reload();
  await page.getByText('fixture-kaggle', { exact: true }).waitFor();
  await page.getByRole('button', { name: 'Add model' }).click();
  await choosePlatform(modelDialog, 'Kaggle');
  await modelDialog.getByRole('button', { name: 'Create notebook', exact: true }).click();
  const kaggleNotebook = page.getByRole('dialog', { name: 'Kaggle notebook' });
  await kaggleNotebook.getByLabel('Model', { exact: true }).fill('fixture/model');
  await kaggleNotebook.getByLabel('GGUF file (optional)').fill('weights/model.gguf');
  const kagglePreset = await fetchNotebook(kaggleNotebook, 'kaggle');
  assert.match(kagglePreset.cells.find(cell => cell.id === 'settings').source, /MODEL_FILE = "weights\/model\.gguf"/);
  await kaggleNotebook.getByLabel('Notebook type').selectOption('custom');
  await kaggleNotebook.getByLabel('Python code').fill("print('hello Kaggle')");
  assert.equal((await fetchNotebook(kaggleNotebook, 'kaggle')).cells[1].source, "print('hello Kaggle')");
  await page.keyboard.press('Escape');

  const kaggleLane = '/api/gpu/lanes/kaggle';
  const fakeRun = { run_id: 'fixture-run', state: 'submitted', slug: 'fixture/serve-demo', model: 'demo.gguf' };
  await page.route(`**${kaggleLane}/serve`, async (route) => {
    assert.deepEqual(route.request().postDataJSON(), {
      account: 'fixture-kaggle', username: 'fixture',
      job: { model_repo: 'fixture/model', model_file: 'demo.gguf', spec_type: 'none' },
    });
    await route.fulfill({ json: fakeRun });
  });
  await page.route(`**${kaggleLane}/serves`, route => route.fulfill({ json: { serves: [fakeRun] } }));
  await page.route(`**${kaggleLane}/serve/fixture-run/cancel`, (route) => {
    assert.equal(route.request().method(), 'POST');
    fakeRun.state = 'failed';
    return route.fulfill({ json: { cancelled: true } });
  });
  await page.getByRole('button', { name: 'Add model' }).click();
  await choosePlatform(modelDialog, 'Kaggle');
  await modelDialog.getByRole('button', { name: 'Serve model' }).click();
  const serveKaggle = page.getByRole('dialog', { name: 'Serve Kaggle model' });
  await serveKaggle.getByLabel('Kaggle username').fill('fixture');
  await serveKaggle.getByLabel('Model repo').fill('fixture/model');
  await serveKaggle.getByLabel('GGUF file').fill('demo.gguf');
  await serveKaggle.getByRole('button', { name: 'Start serving' }).click();
  const runs = page.getByRole('dialog', { name: 'Kaggle serving runs' });
  const run = runs.getByRole('row').filter({ hasText: fakeRun.slug });
  await run.getByRole('button', { name: 'Stop', exact: true }).click();
  await run.getByRole('cell', { name: 'failed', exact: true }).waitFor();
  await page.keyboard.press('Escape');

  await page.getByRole('button', { name: 'Add model' }).click();
  await choosePlatform(modelDialog, 'Modal');
  assert.equal(await modelDialog.getByRole('combobox', { name: 'Modal account' }).inputValue(), 'fixture-modal');
  await modelDialog.getByRole('button', { name: /^T4\b/ }).click();
  const modelRepo = 'fixture/t4';
  await modelDialog.locator('[data-field="repo"]').fill(modelRepo);
  const deploymentSaved = page.waitForResponse((response) =>
    new URL(response.url()).pathname === '/api/gpu/apply'
      && response.request().method() === 'POST'
      && response.request().postDataJSON().action === 'create-deployment');
  await modelDialog.getByRole('button', { name: 'Add model', exact: true }).click();
  const deploymentResponse = await deploymentSaved;
  assert.equal(deploymentResponse.status(), 200, await deploymentResponse.text());
  assert.equal(deploymentResponse.request().postDataJSON().account_id, 'fixture-modal');
  await page.getByRole('row').filter({ hasText: modelRepo })
    .getByRole('button', { name: 'Deploy', exact: true }).waitFor();

  const authorizeUrl = 'https://oauth-fixture.invalid/start';
  const colabLogin = '/api/gpu/lanes/colab/login';
  const colabCloud = '/api/gpu/lanes/colab/cloud';
  const createdProjects = [];
  const automaticProject = 'manarouter-colab-123456789abcf';
  let discovery = 'existing';
  let newProjectEnableAttempts = 0;
  await page.route(`**${colabCloud}/projects`, (route) => {
    if (route.request().method() === 'POST') {
      const data = route.request().postDataJSON();
      createdProjects.push(data);
      const { project } = data;
      return route.fulfill({ json: { project } });
    }
    if (discovery === 'unknown') return route.fulfill({ status: 403, json: {} });
    if (discovery === 'empty') return route.fulfill({ json: { projects: [], no_projects: true } });
    if (discovery === 'managed') return route.fulfill({
      json: { projects: [{ id: automaticProject, label: 'Manarouter Colab', managed_by_manarouter: true }] },
    });
    return route.fulfill({ json: { projects: [{ id: 'fixture-quota', label: 'Fixture project' }] } });
  });
  await page.route(`**${colabCloud}/enable`, (route) => {
    const { project } = route.request().postDataJSON();
    if (project === automaticProject && ++newProjectEnableAttempts === 1) {
      return route.fulfill({ status: 403, json: {
        error: { code: 'colab_quota_project_denied', message: 'Fixture activation refusal.' },
      } });
    }
    return route.fulfill({ json: { quota_project: project } });
  });
  await page.route(`**${colabCloud}/select`, (route) => {
    assert.deepEqual(route.request().postDataJSON(), { sign_in_project: automaticProject });
    if (discovery === 'unknown') return route.fulfill({ status: 403, json: {} });
    if (discovery === 'empty') return route.fulfill({ json: { projects: [], no_projects: true } });
    const quotaProject = discovery === 'managed' ? automaticProject : 'fixture-ready';
    return route.fulfill({ json: {
      projects: [{ id: quotaProject, label: 'Selected project' }],
      quota_project: quotaProject,
      no_projects: false,
    } });
  });
  let colabAttempt = 0;
  let finishColab;
  await page.route(`**${colabLogin}`, (route) => route.fulfill({
    json: { session_id: `colab-${++colabAttempt}`, authorization_url: authorizeUrl },
  }));
  await page.route(`**${colabLogin}?*`, (route) => route.fulfill({ json: { cancelled: true } }));
  await page.route(`**${colabLogin}/complete`, (route) => {
    finishColab = () => route.fulfill({
      json: discovery === 'existing'
        ? { state: 'done', suggested_account_id: 'fixture-colab', quota_project: 'fixture-quota' }
        : { state: 'done', suggested_account_id: 'fixture-colab', automatic_project: automaticProject },
    });
  });
  await page.route(`**${colabLogin}/redirect`, async (route) => {
    await route.fulfill({ json: { accepted: true } });
    await finishColab();
  });

  await page.getByRole('button', { name: 'Add account' }).click();
  await choosePlatform(account, 'Google Colab');
  await account.getByLabel('Google Cloud quota project').fill('fixture-quota');
  const loginStarted = page.waitForRequest(`**${colabLogin}`);
  const google = account.getByRole('button', { name: 'Sign in with Google' });
  const completing = () => page.waitForRequest(`**${colabLogin}/complete`);
  let completion = completing();
  await google.click();
  assert.deepEqual((await loginStarted).postDataJSON(), { quota_project: 'fixture-quota' });
  assert.deepEqual((await completion).postDataJSON(), { session_id: 'colab-1' });
  const cancelling = page.waitForRequest((request) =>
    request.method() === 'DELETE' && new URL(request.url()).pathname === colabLogin);
  await account.getByRole('button', { name: 'Cancel sign-in' }).click();
  assert.equal(new URL((await cancelling).url()).searchParams.get('session_id'), 'colab-1');
  await account.getByText('Sign-in cancelled.', { exact: true }).waitFor();
  await account.getByLabel('Callback URL').waitFor({ state: 'hidden' });

  completion = completing();
  await google.click();
  assert.deepEqual((await completion).postDataJSON(), { session_id: 'colab-2' });
  const callbackUrl = 'http://127.0.0.1:7777/callback?code=fixture&state=fixture';
  await account.getByLabel('Callback URL').fill(callbackUrl);
  const redirect = page.waitForRequest(`**${colabLogin}/redirect`);
  await account.getByRole('button', { name: 'Use this URL' }).click();
  assert.deepEqual((await redirect).postDataJSON(), { session_id: 'colab-2', url: callbackUrl });
  await account.getByText('signed in', { exact: true }).waitFor();
  assert.equal(await account.locator('[data-field="account_id"]').inputValue(), 'fixture-colab');
  // The fake OAuth completion does not write to the conductor vault. Provide a synthetic
  // token through the real account form so the edit below can reuse a stored grant.
  await account.getByLabel('Access token', { exact: true }).fill('fixture-access');
  await account.getByRole('button', { name: 'Save account' }).click();
  await account.waitFor({ state: 'hidden' });
  const colabRow = page.locator('[data-account-id="fixture-colab"]');
  await colabRow.getByRole('button', { name: 'Quota project' }).click();
  const projectDialog = page.getByRole('dialog', { name: 'Google Cloud quota project' });
  const projectInput = projectDialog.getByLabel('Google Cloud quota project');
  await projectInput.click();
  await projectDialog.getByRole('option', { name: /Fixture project/ }).click();
  const [enabling] = await Promise.all([
    page.waitForRequest(`**${colabCloud}/enable`),
    projectDialog.getByRole('button', { name: 'Enable Colab API', exact: true }).click(),
  ]);
  assert.deepEqual(enabling.postDataJSON(), { project: 'fixture-quota' });
  await projectDialog.waitFor({ state: 'hidden' });
  await colabRow.getByRole('button', { name: 'Quota project' }).click();
  await projectDialog.getByLabel('Google Cloud quota project').fill('fixture-revised');
  const updated = page.waitForResponse((response) =>
    new URL(response.url()).pathname === '/api/gpu/apply'
      && response.request().method() === 'POST'
      && response.request().postDataJSON().action === 'update-account');
  await projectDialog.getByRole('button', { name: 'Save quota project' }).click();
  const updatedAccount = await updated;
  assert.equal(updatedAccount.status(), 200);
  assert.deepEqual(updatedAccount.request().postDataJSON().account, {
    id: 'fixture-colab', oauth_grant: { quota_project: 'fixture-revised' },
  });
  await projectDialog.waitFor({ state: 'hidden' });

  async function signInWithoutProject() {
    await page.getByRole('button', { name: 'Add account' }).click();
    await choosePlatform(account, 'Google Colab');
    await Promise.all([completing(), google.click()]);
    await account.getByLabel('Callback URL').fill(callbackUrl);
    await account.getByRole('button', { name: 'Use this URL' }).click();
    await account.getByText('signed in', { exact: true }).waitFor();
  }

  discovery = 'unknown';
  await signInWithoutProject();
  await account.getByText(/Could not select a quota project automatically/).waitFor();
  assert.deepEqual(createdProjects, []);
  await page.keyboard.press('Escape');

  discovery = 'empty';
  await signInWithoutProject();
  await account.getByText('Fixture activation refusal.').waitFor();
  assert.deepEqual(createdProjects, [{ project: automaticProject, automatic: true }]);
  assert.equal(await account.getByLabel('Google Cloud quota project').inputValue(), automaticProject);
  await account.getByRole('button', { name: 'Enable Colab API', exact: true }).click();
  await account.getByText('Colab API enabled and quota project saved.').waitFor();
  assert.equal(newProjectEnableAttempts, 2);
  assert.deepEqual(createdProjects, [{ project: automaticProject, automatic: true }]);
  await page.keyboard.press('Escape');

  for (const [mode, project] of [['managed', automaticProject], ['pick-existing', 'fixture-ready']]) {
    discovery = mode;
    await signInWithoutProject();
    await account.getByText(`Quota project ${project} saved.`).waitFor();
    assert.equal(await account.getByLabel('Google Cloud quota project').inputValue(), project);
    assert.equal(newProjectEnableAttempts, 2);
    assert.equal(createdProjects.length, 1);
    await page.keyboard.press('Escape');
  }

  // Run the mounted provider form once per declared flow. Only the fake OAuth endpoints
  // answer these calls; the browser may never contact a provider.
  const flows = { browser: 'authorize', paste: 'paste', device: 'device-code', screen: 'screen' };
  await page.route('**/api/oauth', (route) => route.fulfill({
    json: { platforms: Object.keys(flows).map((flow) => ({ id: flow, flow })) },
  }));
  await page.route('**/api/oauth/*/*', (route) => {
    const [, , , flow] = new URL(route.request().url()).pathname.split('/');
    return route.fulfill({ json: {
      session_id: flow, authorization_url: authorizeUrl, login_url: authorizeUrl,
      verification_uri: authorizeUrl, user_code: 'fixture-code', interval_seconds: 10,
    } });
  });
  await page.route('**/api/oauth/sessions/*', (route) => route.fulfill({ json: { cancelled: true } }));
  await page.route('**/api/oauth/sessions/*/complete', () => { /* Wait for cancellation. */ });
  for (const [flow, action] of Object.entries(flows)) {
    await page.evaluate(async (platform) => {
      const { buildOAuthAccountForm } = await import('/view-providers.js');
      document.querySelector('.route-view').replaceChildren(
        buildOAuthAccountForm({ id: 'fixture-provider', auth: { platform } }, {}),
      );
    }, flow);
    const start = page.waitForResponse(`**/api/oauth/${flow}/${action}`);
    const connect = page.getByRole('button', { name: /^Connect/ });
    await connect.click();
    assert.equal((await start).status(), 200);
    await page.getByRole('link', { name: 'Open sign-in page' }).waitFor();
    const retire = page.waitForRequest((request) =>
      request.method() === 'DELETE' && new URL(request.url()).pathname === `/api/oauth/sessions/${flow}`);
    await page.getByRole('button', { name: 'Cancel sign-in' }).click();
    assert.deepEqual((await retire).postDataJSON(), { provider_id: 'fixture-provider' });
    await page.getByText('Sign-in cancelled.', { exact: true }).waitFor();
  }

  assert.deepEqual(failures, []);
} finally {
  await browser.close();
}
