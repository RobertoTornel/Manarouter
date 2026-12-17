import { api } from './api.js';
import { proxySelect } from './view-accounts.js';
import { readConfig, renderValidation } from './config-editor.js';
import { errorBlock, field, h, toggle } from './dom.js';

export async function renderProxies(mount, ctx) {
  let config, assignments;
  try { [config, assignments] = await Promise.all([readConfig(), api.get('/api/account-profiles')]); }
  catch (error) { mount.replaceChildren(errorBlock(error)); return; }

  const proxies = (config.proxies ?? []).map((proxy) => ({ ...proxy }));
  const list = h('div', { class: 'stack' });
  const status = h('div');
  const controlsByProxy = new Map();

  function syncProxyControls() {
    for (const [proxy, controls] of controlsByProxy) {
      proxy.id = controls.id.value.trim();
      proxy.url = controls.url.value.trim();
      proxy.enabled = controls.enabled.checked;
      proxy.username = controls.username.value.trim() || null;
      delete proxy.password;
      if (controls.password.value) proxy.password = controls.password.value;
      if (!proxy.username && proxy.secret_ref) proxy.password = null;
    }
  }

  function drawProxies() {
    controlsByProxy.clear();
    list.replaceChildren();
    if (!proxies.length) list.append(h('p', { class: 'hint' }, 'No upstream proxies configured.'));
    for (const [index, proxy] of proxies.entries()) {
      const id = h('input', { class: 'input mono', type: 'text', value: proxy.id ?? '', 'aria-label': `Proxy ${index + 1} id` });
      const url = h('input', { class: 'input mono', type: 'text', value: proxy.url ?? '', placeholder: 'http://proxy.example:8080', 'aria-label': `Proxy ${index + 1} URL` });
      const enabled = toggle(`Proxy ${index + 1} enabled`, {
        checked: proxy.enabled !== false,
        help: 'Accounts assigned to a disabled proxy cannot connect until it is enabled or reassigned.',
      });
      const username = h('input', { class: 'input', type: 'text', value: proxy.username ?? '', autocomplete: 'off' });
      const password = h('input', { class: 'input', type: 'password', autocomplete: 'new-password',
        value: proxy.password ?? '', placeholder: proxy.secret_ref ? 'Saved in vault' : 'Optional' });
      const remove = h('button', { class: 'btn btn-sm', type: 'button' }, 'Remove proxy');
      remove.addEventListener('click', () => {
        syncProxyControls();
        proxies.splice(index, 1);
        drawProxies();
      });
      const row = h('div', { class: 'editor-row settings-proxy' },
        h('div', { class: 'grid-2' },
          field('Proxy ID', id, { hint: 'Stable id used by provider/account proxy references.' }),
          field('Proxy URL', url)),
        h('div', { class: 'grid-2' },
          field('Username', username),
          field('Password', password, { hint: proxy.secret_ref ? 'Leave blank to keep the saved password.' : null })),
        enabled.row,
        remove,
      );
      list.append(row);
      controlsByProxy.set(proxy, { id, url, username, password, enabled: enabled.input });
    }
  }
  drawProxies();

  const add = h('button', { class: 'btn', type: 'button' }, 'Add proxy');
  add.addEventListener('click', () => {
    syncProxyControls();
    proxies.push({ id: '', url: '', enabled: true });
    drawProxies();
  });
  const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save proxies');
  save.addEventListener('click', async () => {
    syncProxyControls();
    const nextProxies = proxies.map((proxy) => ({ ...proxy }));
    const invalid = nextProxies.find((proxy) => !proxy.id || !proxy.url);
    if (invalid) {
      status.replaceChildren(h('div', { class: 'form-errors', role: 'alert' }, 'Enter an ID and URL for each proxy.'));
      return;
    }
    const missingPassword = nextProxies.some((proxy) => proxy.username && !proxy.password && !proxy.secret_ref && !proxy.url.startsWith('socks4://'));
    if (missingPassword) {
      status.replaceChildren(h('div', { class: 'form-errors', role: 'alert' }, 'Enter a password for the proxy username.'));
      return;
    }
    save.disabled = true;
    try {
      await api.putRaw('/api/config/raw', JSON.stringify({ proxies: nextProxies }));
      await renderValidation(status);
      ctx.toast.success('Proxies saved.');
      await renderProxies(mount, ctx);
    } catch (err) {
      status.replaceChildren(errorBlock(err));
    } finally { save.disabled = false; }
  });
  const accounts = h('section', { class: 'card stack' }, h('h2', {}, 'Account egress'));
  for (const credential of assignments.credentials ?? []) {
    const selector = proxySelect(assignments.proxies, credential.proxy, 'Inherit profile or provider');
    const apply = h('button', { type: 'submit', class: 'btn btn-sm' }, 'Save assignment');
    const result = h('div', { role: 'status' });
    const describe = (account) => `${account.provider} / ${account.label || account.id} · ${account.effective_proxy || (account.assigned_proxy ? `${account.assigned_proxy} (unavailable)` : 'Direct')}`;
    const summary = h('summary', {}, describe(credential));
    const form = h('form', { class: 'stack disclosure-body' },
      field('Proxy', selector),
      apply, result);
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      apply.disabled = true;
      try {
        try {
          await api.put(`/api/providers/${encodeURIComponent(credential.provider)}/accounts/${encodeURIComponent(credential.id)}/assignment`, {
            proxy: selector.value || null,
          });
        } catch (error) {
          result.replaceChildren(errorBlock(error));
          return;
        }
        result.textContent = 'Assignment saved.';
        try {
          const { credentials } = await api.get('/api/account-profiles');
          const updated = credentials.find((account) => account.provider === credential.provider && account.id === credential.id);
          if (updated) summary.textContent = describe(updated);
        } catch {
          result.textContent = 'Assignment saved. Refresh to see the active proxy.';
        }
      } finally { apply.disabled = false; }
    });
    accounts.append(h('details', { class: 'disclosure' }, summary, form));
  }
  if (!assignments.credentials?.length) accounts.append(h('a', { href: '#/providers' }, 'Add a provider account'));
  mount.replaceChildren(h('div', { class: 'stack' }, h('section', { class: 'card stack' },
    h('h2', {}, 'Proxy endpoints'),
    h('p', { class: 'hint' }, 'Save an endpoint, then assign it under Account egress. Add a username and password if the proxy requires authentication.'),
    list,
    h('div', { class: 'dialog-actions' }, add, save), status,
  ), accounts));
}
