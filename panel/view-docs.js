// view-docs.js — documentation browser (GET /api/docs → list, GET /api/docs/{name} → raw markdown).
//
// Documents are markdown and are rendered by markdown.js, which HTML-escapes the whole input
// before applying any formatting: raw HTML in a document shows up as visible text, never as
// markup. The RAW text is kept alongside the render so Download saves the source, not the HTML.
//
// SECURITY NOTE — the one innerHTML in the panel: `body.innerHTML = renderMarkdown(text)` below
// is safe for exactly one reason: renderMarkdown emits only its own fixed set of tags and has
// already escaped every character that came from the document. Do not assign anything else here.

import { api } from './api.js';
import { h, emptyState, errorBlock } from './dom.js';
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
  let loadSeq = 0; // last-request-wins: a slow older response must not overwrite a newer one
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

    // Body of rendered markdown. The scroll and type scale live in lab-docs.css; this file only
    // decides what goes in the pane.
    const body = h('div', { class: 'md-body' });
    body.innerHTML = renderMarkdown(text); // safe — see the SECURITY NOTE at the top of this file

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

    // Most documents open with their own H1, which repeats the title already stated by the card
    // header above the body. Drop that one duplicate so the pane does not say the same thing twice;
    // a document whose first heading is something else keeps it.
    const docTitle = docs.find((d) => docName(d) === name)?.title ?? name;
    const firstHeading = body.querySelector('h1');
    if (firstHeading && firstHeading.textContent.trim() === String(docTitle).trim()) firstHeading.remove();

    const downloadBtn = h('button', { class: 'btn btn-ghost btn-sm', type: 'button' }, 'Download');
    downloadBtn.addEventListener('click', () => downloadRaw(text, name));

    // Header row: the document title, then the download action pushed to the far right by .spacer.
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

/** Save the RAW markdown (never the rendered HTML) as `<name>.md` via a Blob object URL. */
function downloadRaw(rawText, name) {
  const blob = new Blob([rawText], { type: 'text/markdown;charset=utf-8' });
  const url = URL.createObjectURL(blob);
  const link = h('a', { href: url, download: fileName(name) });
  document.body.append(link);
  link.click();
  link.remove();
  // Revoke on a later task: click() can return before a browser has finished reading the blob.
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

/** `/api/docs` names are file stems, but never write `x.md.md` if one ever arrives with a suffix. */
function fileName(name) {
  return `${String(name).split('/').at(-1).replace(/\.md$/i, '')}.md`;
}
