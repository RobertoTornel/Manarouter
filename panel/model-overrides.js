import { h } from './dom.js';

export const REQUEST_OVERRIDES_HELP = 'A JSON object merged into the outgoing upstream request body for this model. '
  + 'It is applied after dialect translation and after the reasoning fragment. An existing client '
  + 'scalar is left alone, and nothing is created that this object does not name. Use it for '
  + 'provider-specific fields the relay does not model, for example {"background": true}.';

export function parseRequestOverrides(text) {
  const raw = String(text ?? '').trim();
  if (!raw) return { ok: true, value: null };
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch (err) {
    return { ok: false, error: 'This is not valid JSON: ' + (err?.message ?? 'could not parse it') };
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return { ok: false, error: 'Request overrides must be a JSON object, for example {"background": true}.' };
  }
  const keys = Object.keys(parsed);
  if (!keys.length) {
    return { ok: false, error: 'An empty object adds nothing on the wire: leave the box blank for no overrides.' };
  }
  for (const key of keys) {
    if (!key.trim()) {
      return { ok: false, error: 'Every key must be a non-empty field name.' };
    }
    if (parsed[key] === null) {
      return { ok: false, error: '"' + key + '" is null, which merges nothing; remove the key instead.' };
    }
  }
  return { ok: true, value: parsed };
}

export function requestOverridesText(overrides) {
  if (!overrides || typeof overrides !== 'object' || Array.isArray(overrides)) return '';
  if (!Object.keys(overrides).length) return '';
  try {
    return JSON.stringify(overrides, null, 2);
  } catch {
    return '';
  }
}

export function buildRequestOverridesEditor(overrides, { modelId = '' } = {}) {
  const input = h('textarea', {
    class: 'input mono',
    rows: '4',
    spellcheck: 'false',
    autocomplete: 'off',
    'aria-label': modelId ? 'Request overrides JSON object for ' + modelId : 'Request overrides JSON object',
  });
  const errorEl = h('p', { class: 'field-error', role: 'alert' });
  errorEl.hidden = true;
  input.value = requestOverridesText(overrides);

  const details = h('details', { class: 'model-overrides' },
    h('summary', {}, 'Request overrides'),
    h('p', { class: 'hint' }, REQUEST_OVERRIDES_HELP),
    input,
    errorEl);
  details.open = Boolean(input.value);

  function clearError() {
    errorEl.hidden = true;
    errorEl.textContent = '';
    input.removeAttribute('aria-invalid');
  }

  function showError(message) {
    errorEl.textContent = message;
    errorEl.hidden = false;
    input.setAttribute('aria-invalid', 'true');
    details.open = true;
    input.focus();
  }

  input.addEventListener('input', () => {
    if (!errorEl.hidden) clearError();
  });

  function read() {
    const result = parseRequestOverrides(input.value);
    if (result.ok) clearError();
    else showError(result.error);
    return result;
  }

  return { details, input, read, showError, clearError };
}
