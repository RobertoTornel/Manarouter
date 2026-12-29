import { copyText, h, icon } from './dom.js';

const FOCUSABLE = 'button, [href], input, select, textarea, [tabindex]:not([tabindex="-1"])';

let dialogSeq = 0;

function addTitle(card, text, cls) {
  const id = `dlg-title-${++dialogSeq}`;
  card.setAttribute('aria-labelledby', id);
  return h('h2', { id, class: cls }, text);
}

function openDialog(root, build, { dismissable = true, dismissValue = false } = {}) {
  const opener = document.activeElement;
  const backdrop = h('div', { class: 'dialog-backdrop' });
  const card = h('div', {
    class: 'dialog',
    role: 'dialog',
    'aria-modal': 'true',
  });
  backdrop.append(card);

  let resolve;
  const done = new Promise((res) => { resolve = res; });

  function close(result) {
    document.removeEventListener('keydown', onKey, true);
    backdrop.remove();
    if (opener && typeof opener.focus === 'function') opener.focus();
    resolve(result === undefined ? dismissValue : result);
  }

  function onKey(e) {
    if (e.key === 'Escape' && dismissable) {
      if (e.target?.matches?.('[role="combobox"][aria-expanded="true"]')) return;
      e.stopPropagation();
      close(dismissValue);
      return;
    }
    if (e.key === 'Tab') {
      const items = [...card.querySelectorAll(FOCUSABLE)].filter((el) => !el.disabled);
      if (!items.length) return;
      if (!card.contains(document.activeElement)) {
        items[0].focus();
        e.preventDefault();
        return;
      }
      const first = items[0];
      const last = items[items.length - 1];
      if (e.shiftKey && document.activeElement === first) { last.focus(); e.preventDefault(); }
      else if (!e.shiftKey && document.activeElement === last) { first.focus(); e.preventDefault(); }
    }
  }

  document.addEventListener('keydown', onKey, true);
  build(card, close);
  root.append(backdrop);

  const initial = card.querySelector('[data-autofocus]') ?? card.querySelector(FOCUSABLE);
  if (initial) initial.focus();

  return { close, done };
}

export function confirmDialog(root, {
  title,
  message,
  warnLines = [],
  confirmLabel = 'Confirm',
  cancelLabel = 'Cancel',
  danger = true,
} = {}) {
  return openDialog(root, (card, close) => {
    card.append(
      addTitle(card, title),
      ...(message ? [h('p', { class: 'dialog-msg' }, message)] : []),
      ...warnLines.map((w) => h('p', { class: 'dialog-warn' }, w)),
      h('div', { class: 'dialog-actions' },
        h('button', {
          class: 'btn',
          type: 'button',
          'data-autofocus': danger ? '' : null,
          onclick: () => close(false),
        }, cancelLabel),
        h('button', {
          class: `btn ${danger ? 'btn-danger' : 'btn-primary'}`,
          type: 'button',
          'data-autofocus': danger ? null : '',
          onclick: () => close(true),
        }, confirmLabel),
      ),
    );
  }, { dismissable: true }).done;
}

export function promptDialog(root, {
  title,
  message,
  defaultValue = '',
  placeholder = '',
  confirmLabel = 'Confirm',
  cancelLabel = 'Cancel',
} = {}) {
  return openDialog(root, (card, close) => {
    const input = h('input', {
      class: 'input mono',
      type: 'text',
      value: defaultValue,
      placeholder,
      'data-autofocus': '',
      style: 'width: 100%; margin: 12px 0 16px;',
    });
    const submit = () => {
      const val = input.value.trim();
      if (val) close(val);
    };
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        submit();
      }
    });

    card.append(
      addTitle(card, title),
      ...(message ? [h('p', { class: 'dialog-msg' }, message)] : []),
      input,
      h('div', { class: 'dialog-actions' },
        h('button', {
          class: 'btn',
          type: 'button',
          onclick: () => close(null),
        }, cancelLabel),
        h('button', {
          class: 'btn btn-primary',
          type: 'button',
          onclick: submit,
        }, confirmLabel),
      ),
    );
  }, { dismissable: true, dismissValue: null }).done;
}

export function secretKeyDialog(root, { key, label = 'Client key' }) {
  return openDialog(root, (card, close) => {
    const input = h('input', {
      class: 'input mono',
      type: 'text',
      readonly: true,
      value: String(key ?? ''),
      'aria-label': `${label} — shown only once`,
      spellcheck: 'false',
    });
    const copyBtn = h('button', { class: 'btn', type: 'button' }, 'Copy');
    copyBtn.addEventListener('click', async () => {
      const ok = await copyText(input.value);
      if (!ok) {
        input.focus();
        input.select();
      }
      copyBtn.textContent = ok ? 'Copied' : 'Select & copy manually';
      setTimeout(() => { copyBtn.textContent = 'Copy'; }, 2000);
    });

    card.append(
      addTitle(card, label),
      h('p', { class: 'dialog-warn' },
        'This is the only time the full key is shown. Copy it and store it now — it cannot be retrieved again.'),
      h('div', { class: 'key-reveal' }, input, copyBtn),
      h('div', { class: 'dialog-actions' },
        h('button', {
          class: 'btn btn-primary',
          type: 'button',
          'data-autofocus': '',
          onclick: () => close(true),
        }, 'I\u2019ve stored it — close'),
      ),
    );
  }, { dismissable: true }).done;
}

export function closeButton(onClick, label = 'Close') {
  const b = h('button', { class: 'icon-btn', type: 'button', 'aria-label': label }, icon('x'));
  b.addEventListener('click', onClick);
  return b;
}

export function contentDialog(root, title, build, { dismissable = true } = {}) {
  return openDialog(root, (card, close) => {
    const body = h('div', { class: 'dialog-body' });
    card.append(
      h('div', { class: 'dialog-head' },
        addTitle(card, title, 'dialog-title'),
        closeButton(() => close(false), 'Close')),
      body,
    );
    build(body, close);
  }, { dismissable }).done;
}
