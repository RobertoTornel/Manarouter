import { api } from './api.js';
import { h, downloadBlob, emptyState, errorBlock } from './dom.js';
import { extractList } from './format.js';
import { renderMarkdown } from './markdown.js';

export async function renderDocs(mount, _ctx, selected) {
  const listEl = h('ul', { class: 'docs-nav' });
  const content = h('div', { class: 'card' });
  mount.replaceChildren(h('div', { class: 'docs-view' },
    h('div', { class: 'docs-layout' },
      h('div', { class: 'card docs-index' }, h('h2', {}, 'Documents'), listEl),
      content)));

  let docs = [];
  let loadSeq = 0;
  try {
    docs = extractList(await api.get('/api/docs'), 'docs');
  } catch (err) {
    content.replaceChildren(errorBlock(err));
    return;
  }

  if (!docs.length) {
    listEl.append(h('li', { class: 'hint' }, 'none'));
    content.replaceChildren(emptyState('No documentation is available in this build.',
      'GET /api/docs returned an empty list.'));
    return;
  }

  const [name, section] = (selected ?? '').split('#', 2);
  const wanted = docs.some((d) => docName(d) === name) ? name : docName(docs[0]);
  if (wanted !== name) history.replaceState(null, '', docsHash(wanted));
  renderList();
  await load(wanted, section);

  function docName(d) {
    return d.name ?? d.path ?? d.title ?? '';
  }

  function renderList() {
    listEl.replaceChildren();
    for (const d of docs) {
      const btn = h('button', { class: 'docs-nav-item', type: 'button' },
        h('div', { class: 'dtitle' }, d.title ?? docName(d)),
        d.purpose ? h('div', { class: 'dpurpose' }, d.purpose) : null);
      btn.addEventListener('click', () => {
        location.hash = docsHash(docName(d));
      });
      if (docName(d) === wanted) btn.setAttribute('aria-current', 'true');
      listEl.append(h('li', {}, btn));
    }
  }

  async function load(name, section) {
    const seq = ++loadSeq;
    content.replaceChildren(h('p', { class: 'hint' }, 'loading…'));
    let text;
    try {
      text = await api.getRaw(`/api/docs/${encodeURIComponent(name)}`);
    } catch (err) {
      if (seq !== loadSeq) return;
      content.replaceChildren(errorBlock(err));
      return;
    }
    if (seq !== loadSeq) return;

    const body = h('div', { class: 'md-body' });
    body.innerHTML = renderMarkdown(text);

    const manual = new URL(`https://manual.invalid/docs/${name}.md`);
    for (const link of body.querySelectorAll('a[href]')) {
      const href = link.getAttribute('href');
      let target;
      try { target = new URL(href, manual); } catch { continue; }
      if (target.origin !== manual.origin) continue;
      const path = target.pathname;
      const doc = path.slice('/docs/'.length).replace(/\.md$/, '');
      if (path.startsWith('/docs/') && docs.some((d) => docName(d) === doc)) {
        link.href = docsHash(doc, target.hash.slice(1));
      } else {
        link.href = new URL(path.slice(1), 'https://github.com/RobertoTornel/Manarouter/blob/main/').href + target.hash;
      }
    }

    const docTitle = docs.find((d) => docName(d) === name)?.title ?? name;
    const firstHeading = body.querySelector('h1');
    if (firstHeading && firstHeading.textContent.trim() === String(docTitle).trim()) firstHeading.remove();

    const downloadBtn = h('button', { class: 'btn btn-ghost btn-sm', type: 'button' }, 'Download');
    downloadBtn.addEventListener('click', () => downloadBlob(text, markdownFileName(name), 'text/markdown;charset=utf-8'));

    content.replaceChildren(
      h('div', { class: 'docs-pane-head' },
        h('h2', { class: 'docs-doc-title' }, docTitle),
        h('span', { class: 'spacer' }),
        downloadBtn),
      body,
    );
    if (section) document.getElementById(section)?.scrollIntoView();
  }
}

function docsHash(name, section) {
  return `#/docs/${encodeURIComponent(section ? `${name}#${section}` : name)}`;
}

function markdownFileName(name) {
  return `${String(name).split('/').at(-1).replace(/\.md$/i, '')}.md`;
}
