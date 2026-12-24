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

function assignmentEditor(credential, profiles, onSave) {
  const owner = profileSelect(profiles, credential.owner, { automatic: true });
  const save = h('button', { type: 'submit', class: 'btn btn-sm' }, 'Save assignment');
  const status = h('div', { role: 'status' });
  const form = h('form', { class: 'stack disclosure-body' },
    field('Account profile', owner, { hint: credential.effective_owner ? `Current: ${credential.effective_owner}` : null }),
    h('div', { class: 'form-actions' }, save, h('a', { href: '#/proxies' }, 'Manage proxy')), status);
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    save.disabled = true;
    try {
      await api.put(`/api/providers/${encodeURIComponent(credential.provider)}/accounts/${encodeURIComponent(credential.id)}/assignment`, {
        owner: owner.value === ':auto' ? null : owner.value,
      });
      await onSave();
      status.textContent = 'Assignment saved.';
    } catch (error) {
      status.replaceChildren(errorBlock(error));
    } finally { save.disabled = false; }
  });
  return form;
}

function profilePayload(profile) {
  const out = {
    tag: String(profile.tag ?? '').trim(),
    aliases: [...(profile.aliases ?? [])].map((alias) => String(alias).trim()).filter(Boolean),
    proxy: profile.proxy ?? '',
  };
  const label = String(profile.label ?? '').trim();
  if (label) out.label = label;
  return out;
}

export async function renderAccounts(mount, ctx) {
  let data;
  try { data = await api.get('/api/account-profiles'); }
  catch (error) { mount.replaceChildren(errorBlock(error)); return; }
  // `previous` is the exact server list this page loaded; the conductor rejects a save when it
  // differs (another tab edited profiles in the meantime).
  let previous = data.profiles.map((profile) => ({ ...profile }));
  let profiles = data.profiles.map((profile) => ({ ...profile, aliases: [...(profile.aliases ?? [])], _dirty: false }));
  const list = h('div', { class: 'stack' });
  const profileStatus = h('div', { role: 'status' });

  function showError(error) {
    profileStatus.replaceChildren(errorBlock(error));
  }

  async function save() {
    const payload = profiles.map(profilePayload);
    if (payload.some((profile) => !profile.tag)) {
      showError(new Error('Give every account profile an id.'));
      return false;
    }
    if (new Set(payload.map((profile) => profile.tag.toLowerCase())).size !== payload.length) {
      showError(new Error('Each account profile needs its own id.'));
      return false;
    }
    profileStatus.replaceChildren();
    try {
      await api.put('/api/account-profiles', { previous, profiles: payload });
      ctx.toast.success('Account profiles saved.');
      await renderAccounts(mount, ctx);
      return true;
    } catch (error) {
      showError(error);
      return false;
    }
  }

  function draw(focusProfile = null) {
    list.replaceChildren(...profiles.map((profile) => {
      const details = h('details', { class: 'disclosure', open: profile._new || profile._open || false });
      const summary = h('summary', {}, profile.label || profile.tag || 'New profile');
      const id = h('input', { class: 'input mono', 'aria-label': 'Profile ID', value: profile.tag, readOnly: Boolean(profile.tag && previous.some((item) => item.tag === profile.tag)) });
      const name = h('input', { class: 'input', 'aria-label': 'Display name', value: profile.label ?? '' });
      const matches = h('textarea', { class: 'input', 'aria-label': 'Matching identities', rows: 3 });
      matches.value = (profile.aliases ?? []).join('\n');
      const proxy = proxySelect(data.proxies, profile.proxy, 'Use provider default');
      const rowStatus = h('div', { role: 'status' });

      const syncSummary = () => { summary.textContent = profile.label || profile.tag || 'New profile'; };
      id.addEventListener('input', () => { profile.tag = id.value.trim(); profile._dirty = true; syncSummary(); });
      name.addEventListener('input', () => { profile.label = name.value.trim() || null; profile._dirty = true; syncSummary(); });
      matches.addEventListener('input', () => { profile.aliases = matches.value.split('\n').map((line) => line.trim()).filter(Boolean); profile._dirty = true; });
      proxy.addEventListener('change', () => { profile.proxy = proxy.value; profile._dirty = true; });
      const remove = h('button', { type: 'button', class: 'btn btn-sm' }, 'Remove profile');
      remove.addEventListener('click', async () => {
        const index = profiles.indexOf(profile);
        if (index < 0) return;
        const removed = profiles.splice(index, 1)[0];
        // Removing an existing profile is a change on its own; save immediately. A profile that
        // was never saved just disappears from the local draft.
        if (profile._new) {
          draw();
          return;
        }
        const ok = await save();
        if (!ok) {
          profiles.splice(index, 0, removed);
          draw();
        }
      });

      details.append(summary,
        h('div', { class: 'stack disclosure-body' },
          h('div', { class: 'grid-2' }, field('Profile ID', id), field('Display name', name)),
          field('Matching identities', matches, { hint: 'One email, username or provider account label per line.' }),
          field('Profile proxy', proxy, { hint: 'Used unless the credential has its own proxy.' }),
          h('div', { class: 'form-actions' }, remove), rowStatus));

      // Auto-save when the profile collapses: the summary is the save gesture, so there is no
      // separate Save button to forget. Opening never saves.
      details.addEventListener('toggle', () => {
        if (details.open) { profile._open = true; return; }
        profile._open = false;
        const wasNew = profile._new;
        profile._new = false;
        if (!profile._dirty) {
          // A profile that was opened but never edited needs no save. A brand-new blank one that
          // was never filled in is dropped rather than left to fail the next save.
          if (wasNew && !profile.tag) {
            profiles.splice(profiles.indexOf(profile), 1);
            draw();
          }
          return;
        }
        if (!profile.tag) {
          profile._open = true;
          details.open = true;
          rowStatus.replaceChildren(errorBlock(new Error('Give this profile an id before closing it.')));
          id.focus();
          return;
        }
        profile._dirty = false;
        void save().then((ok) => {
          if (!ok) {
            profile._open = true;
            profile._dirty = true;
            details.open = true;
            id.focus();
          }
        });
      });

      if (focusProfile === profile) {
        profile._open = true;
        details.open = true;
        queueMicrotask(() => id.focus());
      }
      return details;
    }));
  }
  draw();

  const add = h('button', { type: 'button', class: 'btn' }, 'Add profile');
  add.addEventListener('click', () => {
    const profile = { tag: '', label: null, aliases: [], proxy: '', _dirty: false, _new: true, _open: true };
    profiles.push(profile);
    draw(profile);
  });

  const credentials = h('section', { class: 'card stack' }, h('h2', {}, 'Provider credentials'));
  for (const credential of data.credentials) {
    const title = credential.label || credential.id;
    const owner = credential.effective_owner ? ` · ${credential.effective_owner}` : '';
    credentials.append(h('details', { class: 'disclosure' },
      h('summary', {}, `${credential.provider} / ${title}${owner}`),
      assignmentEditor(credential, data.profiles, () => {
        ctx.toast.success('Assignment saved.');
        return renderAccounts(mount, ctx);
      })));
  }
  if (!data.credentials.length) credentials.append(emptyState('Add credentials from Providers.'));
  mount.replaceChildren(h('div', { class: 'stack' },
    h('section', { class: 'card stack' }, h('h2', {}, 'Account profiles'), list,
      h('div', { class: 'dialog-actions' }, add), profileStatus),
    credentials));
}
