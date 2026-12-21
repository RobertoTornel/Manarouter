// view-peers.js — P2P network sharing, pairing codes, conflict resolution, and lead failover.
//
// Lets multiple Manarouter instances (typically on a Tailscale network) elect a lead peer,
// sync providers/credentials/combos/settings from it, propagate changes from any member back to
// the lead, and surface divergent edits as explicit conflicts for the operator to resolve.

import { api } from './api.js';
import { h, clear, chip, emptyState, errorBlock, field, formActions, toggle } from './dom.js';
import { confirmDialog, contentDialog } from './dialog.js';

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
    paint();
  }

  function formatTime(ms) {
    if (!ms) return '—';
    const d = new Date(Number(ms));
    return Number.isNaN(d.getTime()) ? '—' : d.toLocaleString();
  }

  function formatPayload(raw, entityType) {
    if (!raw) return '(deleted / absent)';
    // Vault secrets travel in the conflict payload as plaintext ({"value": "..."}). Never draw
    // them: the operator picks a side by entity, and a provider key on screen is a leak.
    if (entityType === 'secret') return '(secret value hidden)';
    try {
      return JSON.stringify(JSON.parse(raw), null, 2);
    } catch {
      return String(raw);
    }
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
      paint();
    }
  }

  async function openPairingDialog() {
    try {
      const res = await api.post('/api/peers/pairing-code', {});
      const codeEl = h('code', { class: 'mono', style: 'font-size:1.35rem;letter-spacing:0.08em;' }, res.code);
      const copyBtn = h('button', {
        class: 'btn btn-primary',
        type: 'button',
        onclick: async () => {
          try {
            await navigator.clipboard.writeText(res.code);
            ctx.toast.success('Pairing code copied.');
          } catch {
            ctx.toast.info('Select and copy the code manually.');
          }
        },
      }, 'Copy code');
      await contentDialog(document.getElementById('dialog-root'), 'Peer pairing code', (body, close) => {
        body.append(
          h('p', {}, 'Enter this one-time pairing code on the joining peer along with the lead URL below.'),
          h('div', { class: 'card', style: 'display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;' },
            codeEl,
            copyBtn,
          ),
          h('p', { class: 'hint' }, `Lead URL: ${res.lead_url}`),
          h('p', { class: 'hint' }, `Expires: ${formatTime(res.expires_at)} (single use).`),
          h('div', { class: 'dialog-actions' },
            h('button', { class: 'btn btn-primary', type: 'button', onclick: () => close(true) }, 'Done')),
        );
      });
    } catch (err) {
      ctx.toast.error('Could not create pairing code', err);
    }
  }

  function renderStatusCard() {
    const isLead = status.role === 'lead';
    const roleChip = status.enabled
      ? chip(isLead ? 'Lead' : 'Member', isLead ? 'ok' : 'info')
      : chip('Disabled', 'muted');
    const conflictChip = status.conflict_count > 0
      ? chip(`${status.conflict_count} conflict${status.conflict_count === 1 ? '' : 's'}`, 'warn')
      : chip('In sync', 'ok');

    const actions = h('div', { class: 'toolbar' });
    if (!status.enabled || !isLead) {
      actions.append(h('button', {
        class: 'btn btn-primary',
        type: 'button',
        disabled: busy,
        onclick: async () => {
          const ok = await confirmDialog(document.getElementById('dialog-root'), {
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

    const summary = h('dl', { class: 'kv-grid' },
      h('dt', {}, 'Peer name'), h('dd', {}, status.label || '—'),
      h('dt', {}, 'Peer ID'), h('dd', { class: 'mono' }, status.instance_id || '—'),
      h('dt', {}, 'Advertise URL'), h('dd', { class: 'mono' }, status.advertise_url || '—'),
      h('dt', {}, 'Lead URL'), h('dd', { class: 'mono' }, status.lead_url || '—'),
      h('dt', {}, 'Epoch / Rev'), h('dd', { class: 'mono' }, `epoch ${status.lead_epoch ?? 0} · rev ${status.config_rev ?? 0}`),
      h('dt', {}, 'Last sync'), h('dd', {}, formatTime(status.last_sync_at)),
    );

    const card = h('section', { class: 'card' },
      h('div', { style: 'display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin-bottom:12px;' },
        h('h2', { style: 'margin:0;' }, 'Network status'),
        h('div', { style: 'display:flex;gap:8px;align-items:center;' }, roleChip, conflictChip),
      ),
      actions,
      status.last_error ? errorBlock({ message: status.last_error }) : null,
      summary,
    );
    return card;
  }

  function renderConflictsCard() {
    const conflicts = status.conflicts || [];
    if (!conflicts.length) return null;
    const list = conflicts.map((c) => h('article', { class: 'card', style: 'border-color:var(--warn, #e0a040);margin-top:12px;' },
      h('div', { style: 'display:flex;justify-content:space-between;align-items:center;gap:8px;flex-wrap:wrap;' },
        h('strong', {}, `${c.entity_type}: ${c.entity_id}`),
        h('span', { class: 'hint' }, `Detected ${formatTime(c.created_at)}`),
      ),
      h('div', { style: 'display:grid;grid-template-columns:repeat(auto-fit,minmax(240px,1fr));gap:12px;margin:12px 0;' },
        h('div', {},
          h('div', { class: 'hint', style: 'margin-bottom:4px;' }, 'Local version'),
          h('pre', { class: 'mono', style: 'max-height:180px;overflow:auto;padding:8px;background:var(--bg-subtle, rgba(255,255,255,0.04));border-radius:6px;font-size:0.8rem;' }, formatPayload(c.local_payload, c.entity_type)),
        ),
        h('div', {},
          h('div', { class: 'hint', style: 'margin-bottom:4px;' }, 'Remote version'),
          h('pre', { class: 'mono', style: 'max-height:180px;overflow:auto;padding:8px;background:var(--bg-subtle, rgba(255,255,255,0.04));border-radius:6px;font-size:0.8rem;' }, formatPayload(c.remote_payload, c.entity_type)),
        ),
      ),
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
        }, 'Use remote'),
      ),
    ));

    return h('section', { class: 'card' },
      h('h2', {}, `Conflicts (${conflicts.length})`),
      h('p', { class: 'hint' }, 'Both this peer and the lead edited these items since the last sync. Choose which version to keep.'),
      ...list,
    );
  }

  function renderJoinCard() {
    const leadUrlInput = h('input', { type: 'url', placeholder: 'http://100.88.142.8:20901', required: true });
    const codeInput = h('input', { type: 'text', placeholder: 'MR-XXXX-XXXX', required: true, class: 'mono' });
    const nameInput = h('input', { type: 'text', placeholder: status.label || 'my-peer' });
    const advInput = h('input', { type: 'url', placeholder: status.advertise_url || 'http://100.x.y.z:20901' });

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
      formActions(h('button', { class: 'btn btn-primary', type: 'submit', disabled: busy }, 'Join network')),
    );

    return h('section', { class: 'card' },
      h('h2', {}, 'Join an existing network'),
      form,
    );
  }

  function renderMembersCard() {
    const members = status.members || [];
    if (!members.length) {
      return h('section', { class: 'card' },
        h('h2', {}, 'Peers'),
        emptyState('No peers registered yet.', 'Start as lead and create a pairing code, or join an existing lead peer.'),
      );
    }
    const rows = members.map((m) => {
      const isLead = m.id === status.lead_peer_id;
      return h('tr', {},
        h('td', {}, h('strong', {}, m.name || m.id), isLead ? [' ', chip('Lead', 'ok')] : null),
        h('td', { class: 'mono' }, m.url || '—'),
        h('td', { class: 'mono' }, m.version || '—'),
        h('td', { class: 'mono' }, String(m.config_rev ?? 0)),
        h('td', {}, formatTime(m.last_seen_at)),
        h('td', {}, m.id !== status.instance_id
          ? h('button', {
              class: 'btn',
              type: 'button',
              disabled: busy,
              onclick: async () => {
                const ok = await confirmDialog(document.getElementById('dialog-root'), {
                  title: `Remove peer ${m.name || m.id}?`,
                  message: 'The peer will be removed from this cluster list.',
                  confirmLabel: 'Remove',
                  danger: true,
                });
                if (!ok) return;
                await runAction('Remove peer', () => api.del(`/api/peers/${encodeURIComponent(m.id)}`));
              },
            }, 'Remove')
          : h('span', { class: 'hint' }, 'This peer')),
      );
    });

    return h('section', { class: 'card' },
      h('h2', {}, 'Peers'),
      h('div', { class: 'table-scroll' },
        h('table', { class: 'tbl' },
          h('thead', {}, h('tr', {},
            h('th', {}, 'Name'),
            h('th', {}, 'URL'),
            h('th', {}, 'Version'),
            h('th', {}, 'Rev'),
            h('th', {}, 'Last seen'),
            h('th', {}, 'Actions'),
          )),
          h('tbody', {}, ...rows),
        ),
      ),
    );
  }

  function renderSettingsDisclosure() {
    const enabledToggle = toggle('Enable peer sync', { checked: Boolean(status.enabled) });
    const labelInput = h('input', { type: 'text', value: status.label || '' });
    const advInput = h('input', { type: 'url', value: status.advertise_url || '' });
    const intervalInput = h('input', { type: 'number', min: '5', value: String(status.sync_interval_secs ?? 30) });
    const failoverInput = h('input', { type: 'number', min: '15', value: String(status.failover_timeout_secs ?? 90) });

    const form = h('form', {
      class: 'stack',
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
      formActions(h('button', { class: 'btn btn-primary', type: 'submit', disabled: busy }, 'Save settings')),
    );

    return h('details', { class: 'card disclosure' },
      h('summary', {}, 'Sync settings'),
      form,
    );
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
    if (!status.enabled || status.role !== 'lead') {
      mount.append(renderJoinCard());
    }
    mount.append(renderSettingsDisclosure());
  }

  await refresh();
}
