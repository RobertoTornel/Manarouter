import { api } from './api.js';
import { h, clear, chip, copyButton, emptyState, errorBlock, field, formActions, kv, toggle } from './dom.js';
import { contentDialog } from './dialog.js';
import { formatLocalTime } from './format.js';

function formatPayload(raw, entityType) {
  if (!raw) return '(deleted / absent)';
  if (entityType === 'secret') return '(secret value hidden)';
  try {
    return JSON.stringify(JSON.parse(raw), null, 2);
  } catch {
    return String(raw);
  }
}

export async function renderPeers(mount, ctx) {
  let status = null;
  let loadError = null;
  let busy = false;

  async function refresh() {
    try {
      status = await api.get('/api/peers/status');
      loadError = null;
    } catch (err) {
      loadError = err?.message || 'Could not load peer sync status.';
    }
    if (mount.isConnected) paint();
  }

  async function runAction(label, fn) {
    if (busy) return;
    busy = true;
    paint();
    try {
      await fn();
      await refresh();
    } catch (err) {
      ctx.toast.error(`${label} failed`, err);
    } finally {
      busy = false;
      if (mount.isConnected) paint();
    }
  }

  async function openPairingDialog() {
    try {
      const res = await api.post('/api/peers/pairing-code', {});
      await contentDialog(document.getElementById('dialog-root'), 'Peer pairing code', (body, close) => {
        body.append(
          h('p', {}, 'Enter this one-time pairing code on the joining peer along with the lead URL below.'),
          h('div', { class: 'card peers-code-box' },
            h('code', { class: 'mono peers-code' }, res.code),
            copyButton(res.code, { label: 'Copy code', className: 'btn btn-primary' })),
          h('p', { class: 'hint' }, `Lead URL: ${res.lead_url}`),
          h('p', { class: 'hint' }, `Expires: ${formatLocalTime(res.expires_at)} (single use).`),
          formActions(h('button', { class: 'btn btn-primary', type: 'button', onclick: () => close(true) }, 'Done')),
        );
      });
    } catch (err) {
      ctx.toast.error('Could not create pairing code', err);
    }
  }

  function renderStatusCard() {
    const isLead = status.role === 'lead';
    const roleChip = status.enabled
      ? chip(isLead ? 'Lead' : 'Member', isLead ? 'chip-green' : 'chip-neutral')
      : chip('Disabled', 'chip-neutral');
    const conflictChip = status.conflict_count > 0
      ? chip(`${status.conflict_count} conflict${status.conflict_count === 1 ? '' : 's'}`, 'chip-amber')
      : chip('In sync', 'chip-green');

    const actions = h('div', { class: 'toolbar' });
    if (!status.enabled || !isLead) {
      actions.append(h('button', {
        class: 'btn btn-primary',
        type: 'button',
        disabled: busy,
        onclick: async () => {
          const ok = await ctx.confirm({
            title: 'Promote this peer to lead?',
            message: 'This instance will become the cluster lead (bumping the election epoch) and generate pairing codes for joining peers.',
            confirmLabel: 'Make lead',
            danger: false,
          });
          if (!ok) return;
          await runAction('Promote to lead', async () => {
            await api.post('/api/peers/promote', {});
            ctx.toast.success('This peer is now the lead.');
          });
        },
      }, status.enabled ? 'Promote to lead' : 'Start as lead'));
    }
    if (status.enabled && isLead) {
      actions.append(h('button', {
        class: 'btn btn-primary',
        type: 'button',
        disabled: busy,
        onclick: openPairingDialog,
      }, 'Create pairing code'));
    }
    if (status.enabled) {
      actions.append(h('button', {
        class: 'btn',
        type: 'button',
        disabled: busy,
        onclick: () => runAction('Sync now', async () => {
          await api.post('/api/peers/sync', {});
          ctx.toast.success('Peer sync completed.');
        }),
      }, 'Sync now'));
    }

    const summary = kv([
      ['Peer name', status.label || '—'],
      ['Peer ID', status.instance_id || '—'],
      ['Advertise URL', status.advertise_url || '—'],
      ['Lead URL', status.lead_url || '—'],
      ['Epoch / Rev', `epoch ${status.lead_epoch ?? 0} · rev ${status.config_rev ?? 0}`],
      ['Last sync', formatLocalTime(status.last_sync_at)],
    ]);

    return h('section', { class: 'card' },
      h('div', { class: 'peers-head' },
        h('h2', {}, 'Network status'),
        h('div', { class: 'peers-badges' }, roleChip, conflictChip)),
      actions,
      status.last_error ? errorBlock({ message: status.last_error }) : null,
      summary);
  }

  function renderConflictsCard() {
    const conflicts = status.conflicts || [];
    if (!conflicts.length) return null;
    const list = conflicts.map((c) => h('article', { class: 'card peers-conflict' },
      h('div', { class: 'peers-head' },
        h('strong', {}, `${c.entity_type}: ${c.entity_id}`),
        h('span', { class: 'hint' }, `Detected ${formatLocalTime(c.created_at)}`)),
      h('div', { class: 'peers-diff' },
        h('div', {},
          h('div', { class: 'hint' }, 'Local version'),
          h('pre', { class: 'mono peers-pre' }, formatPayload(c.local_payload, c.entity_type))),
        h('div', {},
          h('div', { class: 'hint' }, 'Remote version'),
          h('pre', { class: 'mono peers-pre' }, formatPayload(c.remote_payload, c.entity_type)))),
      h('div', { class: 'toolbar' },
        h('button', {
          class: 'btn',
          type: 'button',
          disabled: busy,
          onclick: () => runAction('Keep local', async () => {
            await api.post(`/api/peers/conflicts/${encodeURIComponent(c.id)}/resolve`, { choice: 'keep_local' });
            ctx.toast.success(`Kept local version of ${c.entity_type}:${c.entity_id}.`);
          }),
        }, 'Keep local'),
        h('button', {
          class: 'btn btn-primary',
          type: 'button',
          disabled: busy,
          onclick: () => runAction('Use remote', async () => {
            await api.post(`/api/peers/conflicts/${encodeURIComponent(c.id)}/resolve`, { choice: 'use_remote' });
            ctx.toast.success(`Applied remote version of ${c.entity_type}:${c.entity_id}.`);
          }),
        }, 'Use remote'))));

    return h('section', { class: 'card' },
      h('h2', {}, `Conflicts (${conflicts.length})`),
      h('p', { class: 'hint' }, 'Both this peer and the lead edited these items since the last sync. Choose which version to keep.'),
      ...list);
  }

  function renderJoinCard() {
    const leadUrlInput = h('input', { class: 'input mono', type: 'url', placeholder: 'http://100.88.142.8:20901', required: true });
    const codeInput = h('input', { class: 'input mono', type: 'text', placeholder: 'MR-XXXX-XXXX', required: true });
    const nameInput = h('input', { class: 'input', type: 'text', placeholder: status.label || 'my-peer' });
    const advInput = h('input', { class: 'input mono', type: 'url', placeholder: status.advertise_url || 'http://100.x.y.z:20901' });

    const form = h('form', {
      class: 'stack',
      onsubmit: async (e) => {
        e.preventDefault();
        await runAction('Join network', async () => {
          await api.post('/api/peers/join', {
            lead_url: leadUrlInput.value.trim(),
            code: codeInput.value.trim(),
            name: nameInput.value.trim() || undefined,
            advertise_url: advInput.value.trim() || undefined,
          });
          ctx.toast.success('Joined peer network and synced configuration.');
        });
      },
    },
      field('Lead peer URL', leadUrlInput, { hint: 'Tailscale or LAN URL of the lead peer conductor.' }),
      field('Pairing code', codeInput, { hint: 'Generated on the lead peer under Peers → Create pairing code.' }),
      field('This peer name', nameInput, { hint: 'Optional friendly name shown to other peers.' }),
      field('Advertise URL', advInput, { hint: 'Optional URL other peers use to reach this conductor.' }),
      formActions(h('button', { class: 'btn btn-primary', type: 'submit', disabled: busy }, 'Join network')));

    return h('section', { class: 'card' }, h('h2', {}, 'Join an existing network'), form);
  }

  function renderMembersCard() {
    const members = status.members || [];
    if (!members.length) {
      return h('section', { class: 'card' },
        h('h2', {}, 'Peers'),
        emptyState('No peers registered yet.', 'Start as lead and create a pairing code, or join an existing lead peer.'));
    }
    const rows = members.map((m) => {
      const isLead = m.id === status.lead_peer_id;
      return h('tr', {},
        h('td', {}, h('strong', {}, m.name || m.id), isLead ? [' ', chip('Lead', 'chip-green')] : null),
        h('td', { class: 'mono' }, m.url || '—'),
        h('td', { class: 'mono' }, m.version || '—'),
        h('td', { class: 'mono' }, String(m.config_rev ?? 0)),
        h('td', {}, formatLocalTime(m.last_seen_at)),
        h('td', { class: 'actions' }, m.id !== status.instance_id
          ? h('button', {
              class: 'btn btn-sm btn-danger',
              type: 'button',
              disabled: busy,
              onclick: async () => {
                const ok = await ctx.confirm({
                  title: `Remove peer ${m.name || m.id}?`,
                  message: 'The peer will be removed from this cluster list.',
                  confirmLabel: 'Remove',
                  danger: true,
                });
                if (!ok) return;
                await runAction('Remove peer', () => api.del(`/api/peers/${encodeURIComponent(m.id)}`));
              },
            }, 'Remove')
          : h('span', { class: 'hint' }, 'This peer')));
    });

    return h('section', { class: 'card' },
      h('h2', {}, 'Peers'),
      h('div', { class: 'table-scroll' },
        h('table', { class: 'tbl' },
          h('thead', {}, h('tr', {},
            ...['Name', 'URL', 'Version', 'Rev', 'Last seen', 'Actions']
              .map((label) => h('th', { scope: 'col' }, label)))),
          h('tbody', {}, ...rows))));
  }

  function renderSettingsDisclosure() {
    const enabledToggle = toggle('Enable peer sync', { checked: Boolean(status.enabled) });
    const labelInput = h('input', { class: 'input', type: 'text', value: status.label || '' });
    const advInput = h('input', { class: 'input mono', type: 'url', value: status.advertise_url || '' });
    const intervalInput = h('input', { class: 'input mono', type: 'number', min: '5', value: String(status.sync_interval_secs ?? 30) });
    const failoverInput = h('input', { class: 'input mono', type: 'number', min: '15', value: String(status.failover_timeout_secs ?? 90) });

    const form = h('form', {
      class: 'stack disclosure-body',
      onsubmit: async (e) => {
        e.preventDefault();
        await runAction('Save peer settings', async () => {
          await api.put('/api/peers/config', {
            enabled: enabledToggle.input.checked,
            label: labelInput.value.trim(),
            advertise_url: advInput.value.trim(),
            sync_interval_secs: Number(intervalInput.value) || 30,
            failover_timeout_secs: Number(failoverInput.value) || 90,
          });
          ctx.toast.success('Peer sync settings saved.');
        });
      },
    },
      enabledToggle.row,
      field('Peer label', labelInput),
      field('Advertise URL', advInput, { hint: 'Tailscale or LAN URL reachable by other peers.' }),
      field('Sync interval (seconds)', intervalInput),
      field('Lead failover timeout (seconds)', failoverInput, { hint: 'How long the lead may be unreachable before election promotes another peer.' }),
      formActions(h('button', { class: 'btn btn-primary', type: 'submit', disabled: busy }, 'Save settings')));

    return h('details', { class: 'card disclosure' }, h('summary', {}, 'Sync settings'), form);
  }

  function paint() {
    clear(mount);
    if (loadError) {
      mount.append(errorBlock({ message: loadError }));
      return;
    }
    if (!status) {
      mount.append(h('div', { class: 'card' }, 'Loading peer network…'));
      return;
    }
    const conflictsCard = renderConflictsCard();
    mount.append(renderStatusCard());
    if (conflictsCard) mount.append(conflictsCard);
    mount.append(renderMembersCard());
    if (!status.enabled || status.role !== 'lead') mount.append(renderJoinCard());
    mount.append(renderSettingsDisclosure());
  }

  await refresh();
}
