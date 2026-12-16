import { api } from './api.js';
import { emptyState, errorBlock, field, h } from './dom.js';

export function profileSelect(profiles, selected, { automatic = false } = {}) {
  const options = profiles.map((profile) => h('option', { value: profile.tag }, profile.label || profile.tag));
  const select = h('select', { class: 'input' },
    automatic ? h('option', { value: ':auto' }, 'Match by identity') : null,
    h('option', { value: '' }, 'Unassigned'), ...options);
  select.value = selected ?? (automatic ? ':auto' : '');
  return select;
}

export function proxySelect(proxies, selected, fallback = 'Inherit') {
  const select = h('select', { class: 'input' }, h('option', { value: '' }, fallback),
    ...proxies.map((proxy) => h('option', { value: proxy.id },
      (proxy.label || proxy.id) + (proxy.enabled ? '' : ' (disabled)'))));
  select.value = selected ?? '';
  return select;
}

export function assignmentEditor(credential, profiles, proxies, onSave) {
  const owner = profileSelect(profiles, credential.owner, { automatic: true });
  const proxy = proxySelect(proxies, credential.proxy);
  const save = h('button', { type: 'submit', class: 'btn btn-sm' }, 'Save assignment');
  const status = h('div', { role: 'status' });
  const form = h('form', { class: 'stack' },
    field('Account profile', owner, { hint: credential.effective_owner ? `Current: ${credential.effective_owner}` : null }),
    field('Credential proxy', proxy, { hint: credential.effective_proxy ? `Current: ${credential.effective_proxy}` : null }),
    save, status);
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    save.disabled = true;
    try {
      await api.put(`/api/providers/${encodeURIComponent(credential.provider)}/accounts/${encodeURIComponent(credential.id)}/assignment`, {
        owner: owner.value === ':auto' ? null : owner.value,
        proxy: proxy.value || null,
      });
      await onSave();
      status.textContent = 'Assignment saved.';
    } catch (error) {
      status.replaceChildren(errorBlock(error));
    } finally { save.disabled = false; }
  });
  return form;
}

export async function renderAccounts(mount, ctx) {
  let data;
  try { data = await api.get('/api/account-profiles'); }
  catch (error) { mount.replaceChildren(errorBlock(error)); return; }
  const profiles = data.profiles.map((profile) => ({ ...profile, aliases: [...(profile.aliases ?? [])] }));
  const list = h('div', { class: 'stack' });
  const profileStatus = h('div', { role: 'status' });

  function draw() {
    list.replaceChildren(...profiles.map((profile) => {
      const id = h('input', { class: 'input mono', 'aria-label': 'Profile ID', value: profile.tag, readOnly: Boolean(profile.tag && data.profiles.some((item) => item.tag === profile.tag)) });
      const name = h('input', { class: 'input', value: profile.label ?? '' });
      const matches = h('textarea', { class: 'input', 'aria-label': 'Matching identities', rows: 3 });
      matches.value = (profile.aliases ?? []).join('\n');
      const proxy = proxySelect(data.proxies, profile.proxy, 'Use provider default');
      id.addEventListener('input', () => { profile.tag = id.value.trim(); });
      name.addEventListener('input', () => { profile.label = name.value.trim() || null; });
      matches.addEventListener('input', () => { profile.aliases = matches.value.split('\n').map((line) => line.trim()).filter(Boolean); });
      proxy.addEventListener('change', () => { profile.proxy = proxy.value; });
      const remove = h('button', { type: 'button', class: 'btn btn-sm' }, 'Remove profile');
      remove.addEventListener('click', () => { profiles.splice(profiles.indexOf(profile), 1); draw(); });
      return h('div', { class: 'card stack' },
        h('div', { class: 'grid-2' }, field('Profile ID', id), field('Display name', name)),
        field('Matching identities', matches, { hint: 'One email, username or provider account label per line.' }),
        field('Default proxy', proxy), remove);
    }));
  }
  draw();
  const add = h('button', { type: 'button', class: 'btn' }, 'Add profile');
  add.addEventListener('click', () => { profiles.push({ tag: '', aliases: [], proxy: '' }); draw(); });
  const save = h('button', { type: 'button', class: 'btn btn-primary' }, 'Save profiles');
  save.addEventListener('click', async () => {
    save.disabled = true;
    try {
      await api.put('/api/account-profiles', { previous: data.profiles, profiles });
      ctx.toast.success('Account profiles saved.');
      await renderAccounts(mount, ctx);
    } catch (error) {
      profileStatus.replaceChildren(errorBlock(error));
    } finally { save.disabled = false; }
  });

  const credentials = h('section', { class: 'card stack' }, h('h2', {}, 'Provider credentials'));
  for (const credential of data.credentials) {
    const title = credential.label || credential.id;
    const owner = credential.effective_owner ? ` · ${credential.effective_owner}` : '';
    credentials.append(h('details', {},
      h('summary', {}, `${credential.provider} / ${title}${owner}`),
      assignmentEditor(credential, data.profiles, data.proxies, () => {
        ctx.toast.success('Assignment saved.');
        return renderAccounts(mount, ctx);
      })));
  }
  if (!data.credentials.length) credentials.append(emptyState('Add credentials from Providers.'));
  mount.replaceChildren(h('div', { class: 'stack' },
    h('section', { class: 'card stack' }, h('h2', {}, 'Account profiles'), list,
      h('div', { class: 'dialog-actions' }, add, save), profileStatus),
    credentials));
}
