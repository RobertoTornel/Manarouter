// model-overrides.js — the per-model "Request overrides" editor, shared by both model forms
// (the Providers page's inline `buildModelEditor` and the Models page's `modelMetadataEditor`).
//
// WHY this exists at all: `ModelEntry.request_overrides` is the escape hatch for a
// provider-specific knob the relay does not model (`background`, a service tier, a vendor
// extension the client cannot name). The relay merges the object into the outgoing body AFTER
// dialect translation and after the reasoning fragment; an existing client scalar is left alone
// and nothing is created that the object does not name (see `apply_request_overrides` in
// `crates/manarouter-relay/src/server.rs`).
//
// The parse rules mirror `Config::validate` in `crates/mr-core/src/model.rs` exactly, so a typo
// is refused inline instead of surviving as a 400 whose message names the whole model entry:
// a JSON *object*, not an array or a scalar; no empty object (it adds nothing on the wire); no
// empty key; and no `null` value (the merge drops it, so it would look configured and do nothing).
//
// The textarea is the stored form, not a wire string: whitespace-only means "no overrides", and
// the caller omits the field so the saved config carries no empty object.

import { h } from './dom.js';

/** What the help text says, in one place so the two editors cannot drift apart. */
export const REQUEST_OVERRIDES_HELP = 'A JSON object merged into the outgoing upstream request body for this model. '
  + 'It is applied after dialect translation and after the reasoning fragment. An existing client '
  + 'scalar is left alone, and nothing is created that this object does not name. Use it for '
  + 'provider-specific fields the relay does not model, for example {"background": true}.';

/**
 * The textarea's text → the object a model entry stores, or the reason it is refused.
 *
 * Returns `{ ok: true, value }` where `value` is `null` for "no overrides" (blank/whitespace),
 * or `{ ok: false, error }` with a sentence fit to show beside the field.
 */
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

/** The stored object → the textarea's text, pretty-printed so a nested override stays readable. */
export function requestOverridesText(overrides) {
  if (!overrides || typeof overrides !== 'object' || Array.isArray(overrides)) return '';
  if (!Object.keys(overrides).length) return '';
  try {
    return JSON.stringify(overrides, null, 2);
  } catch {
    return '';
  }
}

/**
 * The collapsible "Request overrides" section for one model.
 *
 * Returns `{ details, input, read, showError, clearError }`: `details` is the `<details>` to
 * append, `read()` parses the current text and reports the problem inline (returning the parse
 * result so the caller can bail out before submitting), and the other members exist for callers
 * that want to clear or set the error deliberately.
 *
 * The disclosure opens on its own when the model already carries overrides: an existing override
 * must be visible without hunting for it, and a hidden one is the failure this editor exists to
 * prevent (a request that looks configured and is not).
 */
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

  // Editing after a refusal clears the verdict: the old sentence describes text that is no longer
  // in the box, and leaving it there would make a corrected value look broken.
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
