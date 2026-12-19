import { api } from './api.js';
import { errorBlock, field, h } from './dom.js';

const START_TIMEOUT_MS = 30_000;
const SESSION_TIMEOUT_MS = 10 * 60_000 + START_TIMEOUT_MS;

export function oauthStart(path, body) {
  return api.post(path, body, { signal: AbortSignal.timeout(START_TIMEOUT_MS) });
}

export function oauthWait(ms, signal) {
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const timer = setTimeout(() => {
      signal.removeEventListener('abort', abort);
      resolve();
    }, ms);
    function abort() {
      clearTimeout(timer);
      reject(signal.reason);
    }
    signal.addEventListener('abort', abort, { once: true });
  });
}

function httpUrl(value) {
  try {
    const url = new URL(value);
    return ['http:', 'https:'].includes(url.protocol) ? url.href : null;
  } catch {
    return null;
  }
}

// Reserve the tab in the click handler so popup blockers allow it. The link still works if
// the browser refused the tab or it was closed while the start request was running.
function reserveTab() {
  const tab = window.open('about:blank', '_blank');
  if (tab) tab.opener = null;
  return tab;
}

export function oauthControls({ connect, run, retire, onBusy, onSuccess, onError, onCancel }) {
  const cancel = h('button', { type: 'button', class: 'btn', hidden: true }, 'Cancel sign-in');
  let active;

  function stop() {
    if (!active || active.signal.aborted) return;
    active.controller.abort();
    active.tab?.close();
    cancel.hidden = true;
    onCancel?.();
  }

  cancel.addEventListener('click', stop);
  connect.addEventListener('click', async () => {
    if (active) return;
    const controller = new AbortController();
    const tab = reserveTab();
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(SESSION_TIMEOUT_MS)]);
    const attempt = {
      controller, signal, tab, id: null,
      use(sessionId) {
        if (!sessionId) throw new Error('The server did not start an OAuth session.');
        this.id = sessionId;
        signal.throwIfAborted();
      },
      open(value) {
        const url = httpUrl(value);
        if (!url) throw new Error('The provider did not return a sign-in URL.');
        if (tab && !tab.closed) {
          const navigation = tab.document.createElement('a');
          navigation.href = url;
          navigation.referrerPolicy = 'no-referrer';
          tab.document.body.append(navigation);
          navigation.click();
        }
        return h('a', { href: url, target: '_blank', rel: 'noopener noreferrer' }, 'Open sign-in page');
      },
    };
    active = attempt;
    const removal = new MutationObserver(() => {
      if (!connect.isConnected) stop();
    });
    removal.observe(document.body, { childList: true, subtree: true });
    connect.disabled = true;
    cancel.hidden = false;
    onBusy?.(true);
    let result;
    let completed = false;
    try {
      result = await run(attempt);
      signal.throwIfAborted();
      completed = true;
    } catch (error) {
      if (!controller.signal.aborted) {
        onError(signal.aborted || error.name === 'TimeoutError'
          ? new Error('Sign-in timed out. Start a new attempt to try again.') : error);
      }
    } finally {
      removal.disconnect();
      tab?.close();
      if (!completed && attempt.id) {
        try {
          await retire(attempt.id, AbortSignal.timeout(5000));
        } catch { /* The server expires abandoned attempts. */ }
      }
      active = null;
      connect.disabled = false;
      cancel.hidden = true;
      onBusy?.(false);
      if (controller.signal.aborted && connect.isConnected) connect.focus();
    }
    if (completed) onSuccess(result);
  });

  return { cancel, stop };
}

export function redirectPaste(submitRedirect) {
  const input = h('input', { class: 'input mono', autocomplete: 'off', spellcheck: 'false' });
  const button = h('button', { class: 'btn', type: 'button' }, 'Use this URL');
  const prompt = field('Callback URL', input);
  const label = prompt.firstElementChild;
  const notice = h('p', { class: 'hint' });
  const status = h('div', { role: 'status' });
  const block = h('div', { hidden: true }, prompt, notice, button, status);
  let current;

  function show(attempt, { codeOnly = false, acceptAnyPaste = false } = {}) {
    hide();
    current = { attempt, codeOnly, acceptAnyPaste };
    label.textContent = codeOnly ? 'One-time code' : 'Callback URL';
    button.textContent = codeOnly ? 'Use this code' : 'Use this URL';
    notice.textContent = codeOnly
      ? 'Copy the full code shown on the sign-in page.'
      : 'If the callback page does not load, copy its full address from the browser and paste it here.';
    input.placeholder = codeOnly ? 'Paste the code' : 'Paste the URL from the address bar';
    block.hidden = false;
    input.focus();
  }

  function hide() {
    current = null;
    block.hidden = true;
    button.disabled = false;
    input.value = '';
    status.replaceChildren();
  }

  async function send() {
    if (!current || button.disabled) return;
    const url = input.value.trim();
    if (!url) {
      input.focus();
      return;
    }
    const challenge = current;
    button.disabled = true;
    status.textContent = 'Checking…';
    try {
      await submitRedirect(challenge.attempt, url);
      if (current === challenge) status.textContent = 'Accepted. Finishing sign-in…';
    } catch (error) {
      if (current !== challenge) return;
      input.value = '';
      status.replaceChildren(errorBlock(error));
      button.disabled = false;
      input.focus();
    }
  }

  button.addEventListener('click', send);
  input.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter') return;
    event.preventDefault();
    void send();
  });
  input.addEventListener('paste', () => {
    const challenge = current;
    setTimeout(() => {
      if (!challenge || current !== challenge) return;
      const value = input.value.trim();
      if (challenge.acceptAnyPaste ? value : value.includes(challenge.codeOnly ? '#' : 'code=')) void send();
    });
  });
  return { block, show, hide };
}
