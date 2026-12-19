import { api } from './api.js';
import { contentDialog } from './dialog.js';
import { errorBlock, field, h } from './dom.js';

const lane = '/api/gpu/lanes/kaggle';

export function serveKaggleModel(root, accounts) {
  return contentDialog(root, 'Serve Kaggle model', (body, close) => {
    const account = h('select', { class: 'input', required: true },
      accounts.length !== 1 ? h('option', { value: '' }, 'Choose a Kaggle account') : null,
      accounts.map(({ id, label }) => h('option', { value: id }, label)));
    const username = h('input', { class: 'input', required: true, spellcheck: 'false' });
    const model = h('input', { class: 'input', placeholder: 'owner/repo', required: true });
    const file = h('input', { class: 'input', placeholder: 'model.gguf', required: true, pattern: '.+\\.gguf' });
    const start = h('button', { type: 'submit', class: 'btn btn-primary', disabled: !accounts.length }, 'Start serving');
    const status = h('div', { role: 'status' });
    body.append(h('form', { class: 'form-fields', onsubmit: submit },
      field('Account', account),
      accounts.length ? null : h('p', { class: 'hint' }, 'Add a Kaggle account in GPU rentals first.'),
      field('Kaggle username', username),
      field('Model repo', model),
      field('GGUF file', file),
      h('p', { class: 'hint' }, 'Starting uses Kaggle GPU quota on a T4 ×2 runtime and opens a public tunnel without authentication.'),
      status,
      h('div', { class: 'dialog-actions' }, start)));

    async function submit(event) {
      event.preventDefault();
      start.disabled = true;
      status.textContent = 'Submitting to Kaggle…';
      try {
        await api.post(lane + '/serve', {
          account: account.value,
          username: username.value.trim(),
          job: { model_repo: model.value.trim(), model_file: file.value.trim(), spec_type: 'none' },
        }, { skipAuthRedirect: true });
        if (body.isConnected) {
          close();
          void showKaggleServes(root);
        }
      } catch (error) {
        status.replaceChildren(errorBlock(error));
      } finally {
        start.disabled = false;
      }
    }
  });
}

export function showKaggleServes(root) {
  return contentDialog(root, 'Kaggle serving runs', (body) => {
    const rows = h('tbody');
    const status = h('div', { role: 'status' });
    const refresh = action('Refresh', load);
    body.append(h('div', { class: 'table-scroll' }, h('table', { class: 'tbl' },
      h('thead', null, h('tr', null, ['Notebook', 'Model', 'State', 'Endpoint', 'Actions']
        .map(label => h('th', { scope: 'col' }, label)))), rows)),
    refresh, status);
    void load().catch(error => status.replaceChildren(errorBlock(error)));

    async function load() {
      const { serves } = await api.get(lane + '/serves');
      rows.replaceChildren(...serves.map(run => {
        const path = lane + '/serve/' + encodeURIComponent(run.run_id);
        const active = run.state === 'submitted' || run.state === 'running';
        return h('tr', null,
          h('td', null, run.slug),
          h('td', null, run.model),
          h('td', null, run.state),
          h('td', { class: 'mono' }, run.base_url || '—'),
          h('td', { class: 'gpu-actions' }, active ? [
            action('Check status', async () => {
              const { detail } = await api.get(path, { skipAuthRedirect: true });
              await load();
              if (detail) status.textContent = detail;
            }),
            action('Stop', async () => {
              await api.post(path + '/cancel', {}, { skipAuthRedirect: true });
              await load();
            }),
          ] : null));
      }));
      status.textContent = serves.length ? '' : 'No Kaggle serving runs.';
    }

    function action(label, run) {
      return h('button', { type: 'button', class: 'btn', onclick: async (event) => {
        const button = event.currentTarget;
        button.disabled = true;
        try {
          await run();
        } catch (error) {
          status.replaceChildren(errorBlock(error));
        } finally {
          button.disabled = false;
        }
      } }, label);
    }
  });
}
