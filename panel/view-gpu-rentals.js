// view-gpu-rentals.js — rented GPU capacity, in two modes behind one route.
//
//   Inventory (#/gpu-rentals)         what is rented, what it has cost, what the platform
//                                     actually charges, and the bundle that deploys it.
//   Setup (#/gpu-rentals/new/<step>)  platform -> account -> model -> card -> sizing -> review.
//
// WHY both modes live in one file: they read the same endpoints, they render the same catalog
// and the same free-tier marker, and the operator crosses between them in one click. Splitting
// them would duplicate all of that. What is deliberately NOT here is the setup *logic* — step
// order, validation, probe application, sizing arithmetic and the generated app text live in
// panel/gpu-setup-model.js as pure functions. This file renders what those functions return and
// posts what the operator asks for; it does not re-implement them.
//
// WHY the deployment bundle is so prominent: Modal publishes no deployment REST API. Manarouter
// therefore cannot deploy on the operator's behalf, and the generated modal_app.py *is* the
// deployment. A view that hid that behind a button, or implied a REST call would do it, would be
// lying about what the product does. So the bundle, the command and that sentence are on the
// screen.
//
// WHY the account step comes before any model is chosen (requirement 8): an account is a platform
// credential, not a property of a model. Choosing a model first would mean holding a probe result
// that might never be deployable, and it would suggest the credential belongs to the model.
//
// NOTE ON SERVER STRINGS: platform labels, plan text, repository names, GPU ids, warning and error
// text all come from the conductor, from the platform, or from third parties. Every one of them
// enters the DOM as a text node through h(); there is deliberately no innerHTML in this file.

import { api } from './api.js';
import {
  h, icon, chip, field, kv, emptyState, errorBlock, copyButton, spinner, formActions, applyFieldErrors,
  clearFieldErrors,
} from './dom.js';
import { contentDialog } from './dialog.js';
import { formatAge, formatCompact, formatUptime, truncateMiddle } from './format.js';
import { createPoller } from './poll.js';

// ---------------------------------------------------------------------------
// Value helpers.
//
// Backend payloads are evolving with the implementation. Every server value is rendered through
// explicit normalisers and every missing value degrades to a visible em dash rather than
// "undefined" on the screen; secrets are never put back into the DOM.
// ---------------------------------------------------------------------------

function pick(obj, ...keys) {
  if (!obj || typeof obj !== 'object') return null;
  for (const k of keys) {
    const v = obj[k];
    if (v !== undefined && v !== null) return v;
  }
  return null;
}

function asString(v) {
  return v === undefined || v === null ? '' : String(v);
}

function asNumber(v) {
  if (typeof v === 'number') return Number.isFinite(v) ? v : null;
  if (typeof v === 'string' && v.trim() !== '') {
    const n = Number(v);
    return Number.isFinite(n) ? n : null;
  }
  return null;
}

function asBool(v) {
  if (v === true || v === false) return v;
  if (v === 'true') return true;
  if (v === 'false') return false;
  return null;
}

function listOf(v) {
  return Array.isArray(v) ? v : [];
}

function objectOf(v) {
  return v && typeof v === 'object' && !Array.isArray(v) ? v : null;
}

function dashes(v) {
  const s = asString(v).trim();
  return s || '—';
}

function errorMessage(err) {
  return asString(err?.message).trim() || 'The request failed.';
}

/**
 * Money. Sub-cent per-second prices are the whole point of the batch lane, so the digits are kept —
 * but only the significant ones: a price of $0.0011 per second reads as "$0.0011", not
 * "$0.001100". Two decimals is the floor, so a monthly plan of $0 still reads as "$0.00".
 */
function usd(v) {
  const n = asNumber(v);
  if (n === null) return '—';
  const abs = Math.abs(n);
  const digits = abs === 0 || abs >= 1 ? 2 : abs >= 0.01 ? 4 : 6;
  let text = n.toFixed(digits);
  if (digits > 2) {
    const trimmed = text.replace(/0+$/, '');
    if (trimmed.endsWith('.')) {
      // Smaller than the precision shown: "$0.000000" is honest, "$0.00" would be a lie.
    } else if (trimmed.split('.')[1].length < 2) {
      text = `${trimmed}0`;
    } else {
      text = trimmed;
    }
  }
  return `$${text}`;
}

function gibFromBytes(bytes) {
  const n = asNumber(bytes);
  if (n === null) return '—';
  return `${(n / 1024 ** 3).toFixed(1)} GiB`;
}

/** Only http(s) links are bound to an href: a catalogue string must never become a script URL. */
function safeHref(url) {
  const s = asString(url).trim();
  return /^https?:\/\//i.test(s) ? s : null;
}

function externalLink(url, label) {
  const href = safeHref(url);
  if (!href) return h('span', { class: 'mono' }, dashes(label || url));
  // The visible label is a hostname; the title carries the full URL, so a reader can tell which
  // page on that host is being cited without the cell growing to three lines.
  return h('a', { href, target: '_blank', rel: 'noopener noreferrer', title: href }, label || href);
}

// ---------------------------------------------------------------------------
// The free-tier marker (§5).
//
// `(Paid)` means one thing only: the platform's catalogue says this card is NOT available on the
// free plan (`free_plan: "unavailable"`, the H100, observed). `unknown` means exactly that —
// nobody has looked — and must never be rendered as paid: inventing an exclusion the platform
// never stated would cost the operator a card they could have used.
//
// The view keeps this rule locally rather than asking gpu-setup-model.js for it: the inventory has
// to render with the setup module absent (it is written in parallel), and the marker is a
// rendering rule about a catalogue field, not setup arithmetic.
// ---------------------------------------------------------------------------

function freePlanMarker(gpu) {
  const state = asString(pick(gpu, 'free_plan', 'freeTier', 'free_tier')).trim().toLowerCase();
  const source = asString(pick(gpu, 'source')).trim();
  const checked = asString(pick(gpu, 'checked_at', 'checkedAt')).trim();
  const provenance = [source || 'source not reported', checked ? `checked ${formatAge(checked)}` : null]
    .filter(Boolean).join(' · ');
  if (state === 'unavailable') return { paid: true, text: '(Paid)', state, provenance };
  if (state === 'available') return { paid: false, text: 'free tier', state, provenance };
  if (state === 'unknown') return { paid: false, text: 'free tier unknown', state, provenance };
  return { paid: false, text: 'free tier not reported', state, provenance };
}

/**
 * Exactly one badge is ever drawn here — `(Paid)` — because that is a limitation on what the
 * operator can rent. Every other state is plain grey text: "unknown" is an unlooked-at field, not a
 * problem, and dressing it as a chip would make the row look more substantial without saying more.
 */
function markerChip(gpu) {
  const marker = freePlanMarker(gpu);
  if (marker.paid) return chip('(Paid)', 'chip-amber', marker.provenance);
  return h('span', { class: 'hint', title: marker.provenance }, marker.text);
}

/** A card id and its label are the same name when only spacing and hyphens differ. */
function normalName(value) {
  return asString(value).toLowerCase().replace(/[\s-]+/g, '');
}

/** The catalogue's billing unit is the second; the table shows the hour because that is the unit
 *  a person budgets in. The per-second figure stays one hover away rather than in its own column. */
function secondsTitle(gpu) {
  const second = pick(gpu, 'price_usd_per_second');
  return second == null || asNumber(second) === null ? null : `${usd(second)} per second`;
}

function provenanceCell(item) {
  const source = asString(pick(item, 'source')).trim();
  const checked = asString(pick(item, 'checked_at', 'checkedAt')).trim();
  const url = pick(item, 'source_url', 'sourceUrl');
  const href = safeHref(url);
  const parts = [];
  // The source's own name is the link when there is one: "documented · 1d 17h ago · source" printed
  // the same fact twice and made a five-word column out of two.
  if (source && href) {
    parts.push(h('a', { class: 'mono gpu-prov-src', href, target: '_blank', rel: 'noopener noreferrer' }, source));
  } else if (source) {
    parts.push(h('span', { class: 'mono' }, source));
  } else if (href) {
    parts.push(h('a', { class: 'gpu-prov-src', href, target: '_blank', rel: 'noopener noreferrer' }, 'source'));
  } else {
    parts.push(h('span', { class: 'hint' }, 'source not reported'));
  }
  if (checked) parts.push(h('span', { class: 'hint', title: `checked ${checked}` }, ` · ${formatAge(checked)}`));
  const notes = asString(pick(item, 'notes')).trim();
  if (notes) parts.push(h('span', { class: 'hint' }, ' · '), h('span', { class: 'hint', title: notes }, 'note'));
  return h('div', { class: 'gpu-prov' }, ...parts);
}

// ---------------------------------------------------------------------------
// The draft the setup model works on.
//
// emptyDraft() decides the shape; the view only reads and writes through these two helpers. A key
// is written back into whichever container already owns it (draft.account.label, draft.deployment
// .gpu, ...), and only written at the top level when nothing owns it — writing a stray top-level
// `label` into a draft that is later serialised into a deployment body would hand the backend a
// field it does not accept.
// ---------------------------------------------------------------------------

const DRAFT_CONTAINERS = Object.freeze([
  'account', 'deployment', 'model', 'platform', 'card', 'rental',
]);

// `sizing` and `probe` reuse the draft's own names for computed values — sizing.gpu, probe.repo —
// because both describe the draft rather than hold part of it. They are therefore readable when
// looking a field up, and never writable: a card chosen in the form belongs on the draft, and a
// write into sizing.gpu is thrown away by the next applySizing(), which is exactly how the card
// selector came back blank after the operator picked a card.
const DRAFT_DERIVED = Object.freeze(['sizing', 'probe']);

function draftGet(draft, name) {
  if (!draft || typeof draft !== 'object') return undefined;
  if (draft[name] !== undefined && draft[name] !== null) return draft[name];
  for (const c of [...DRAFT_CONTAINERS, ...DRAFT_DERIVED]) {
    const box = objectOf(draft[c]);
    if (box && box[name] !== undefined && box[name] !== null) return box[name];
  }
  return undefined;
}

function draftSet(draft, name, value) {
  if (!draft || typeof draft !== 'object') return;
  for (const c of DRAFT_CONTAINERS) {
    const box = objectOf(draft[c]);
    if (box && Object.prototype.hasOwnProperty.call(box, name)) { box[name] = value; return; }
  }
  draft[name] = value;
}

/**
 * Requirement 5, as a rule rather than a paragraph: until the model repository field is non-empty
 * the quant selector is not populated at all. Returns the state the sizing step renders — a
 * disabled, blank selector and the sentence that explains why, or `ready: true`.
 */
export function quantGate(draft) {
  const repo = asString(draftGet(draft, 'repo')).trim();
  if (!repo) {
    return {
      ready: false,
      reason: 'The quant selector stays blank until the model repository is named on the model step. '
        + 'Nothing is fetched and nothing is guessed before then.',
    };
  }
  return { ready: true, reason: null };
}

// ---------------------------------------------------------------------------
// Setup-model plumbing. The module is loaded dynamically so the inventory mode (and its tests)
// render whether or not the setup module exists yet.
// ---------------------------------------------------------------------------

const REQUIRED_SETUP_EXPORTS = Object.freeze([
  'stepList', 'stepById', 'nextStep', 'prevStep', 'validateStep', 'emptyDraft', 'catalogIndex',
  'quantsForGpu', 'kvDtypesForGpu', 'planMarker', 'requiresHfToken', 'quantOptions', 'applyProbe',
  'applySizing', 'deploymentBundle', 'applyPayload', 'modalBaseUrl',
]);

function missingSetupModelBlock(err, missing = null) {
  return h('section', { class: 'card gpu-missing-setup' },
    h('h2', {}, 'The GPU setup flow is not available'),
    h('p', { class: 'hint' },
      'The inventory below this route still works. The step-by-step flow is rendered from the pure '
      + 'functions in panel/gpu-setup-model.js, and that module could not be loaded, so the view is '
      + 'reporting the gap instead of drawing a form that would save nothing.'),
    errorBlock({
      message: missing
        ? `panel/gpu-setup-model.js does not export: ${missing.join(', ')}`
        : `Could not load panel/gpu-setup-model.js: ${errorMessage(err)}`,
      details: [
        { field: 'module', message: 'Expected exports: ' + REQUIRED_SETUP_EXPORTS.join(', ') },
        { field: 'module', message: 'Nothing was stubbed: a plausible form here would accept input and persist none of it.' },
      ],
    }),
    h('div', { class: 'gpu-actions' },
      h('button', {
        class: 'btn', type: 'button', onclick: () => ctxNavigate('#/gpu-rentals'),
      }, 'Back to GPU rentals')),
  );
}

// Set per render; setup navigation needs it and the module has no access to ctx at import time.
let navigateFromView = null;

function ctxNavigate(hash) {
  if (typeof navigateFromView === 'function') return navigateFromView(hash);
  return null;
}

// ---------------------------------------------------------------------------
// Shared small builders.
// ---------------------------------------------------------------------------

function dataTable(headers, rows, className = '') {
  const head = h('tr', {}, ...headers.map((hd) => h('th', {
    scope: 'col',
    class: hd.num ? 'num' : null,
  }, hd.label)));
  return h('div', { class: 'table-scroll' },
    h('table', { class: `tbl${className ? ` ${className}` : ''}` },
      h('thead', {}, head),
      h('tbody', {}, ...rows)));
}

function section(title, ...children) {
  return h('section', { class: 'card gpu-section' }, h('h2', {}, title), ...children);
}

/** A card's title row: the section name and the one action that belongs to that section. */
function cardHead(title, action = null) {
  return h('div', { class: 'card-head' }, h('h2', {}, title), action);
}

/**
 * A button whose `onClick` the caller owns. `disabled` used to be accepted here and dropped on the
 * floor: every caller that passed it — the step wizard's forward button, the probe button, the
 * account dialog's save, the deploy window's "Record deployment" — stayed clickable, so a
 * deployment the fit check had just refused could still be recorded with one click. The attribute
 * and the property are both set because a disabled control must be disabled for a screen reader,
 * for a pointer, and for a test that inspects the element rather than the behaviour.
 */
function button(label, onClick, { className = 'btn', title = null, disabled = false } = {}) {
  const el = h('button', { class: className, type: 'button', title, onclick: onClick }, label);
  el.disabled = Boolean(disabled);
  if (disabled) el.setAttribute('disabled', '');
  return el;
}

function ghostButton(label, onClick, title = null) {
  return button(label, onClick, { className: 'btn btn-ghost', title });
}

function mono(value) {
  return h('span', { class: 'mono' }, dashes(value));
}

function hint(text) {
  return h('p', { class: 'hint' }, text);
}

/**
 * An endpoint failure that names its endpoint. The status line at the top of the view names the
 * call too, but an operator who has scrolled to a section must not have to scroll back to learn
 * which request failed; the block that carries the details says it as well.
 */
function failedEndpoint(endpoint, err) {
  return h('div', {},
    h('p', { class: 'hint mono' }, `${endpoint} failed.`),
    errorBlock(err));
}

/**
 * What this platform's bundle actually is (§9/§11). Modal publishes no deployment REST API, and
 * that sentence is the one this view must never omit. Other platforms are not assumed to be the
 * same: when the catalogue records a programmatic interface the panel says the bundle is still the
 * recorded artefact, and when the catalogue is silent it says so instead of inventing an absence.
 */
function modalHonestyLine(platform) {
  const label = dashes(pick(platform, 'label') || pick(platform, 'id') || 'the platform');
  const dep = objectOf(pick(platform, 'deployment')) ?? {};
  const programmatic = asBool(pick(dep, 'programmatic'));
  if (programmatic === true) {
    const sdk = asString(pick(dep, 'sdk')).trim();
    return h('p', { class: 'gpu-honesty' },
      `${label} exposes a deployment interface${sdk ? ` (${sdk})` : ''}. This panel still records `
      + 'the deployment and hands you the generated app file and command; it is the bundle, not a '
      + 'silent API call, that you deploy and can inspect.');
  }
  if (programmatic === false) {
    return h('p', { class: 'gpu-honesty' },
      `${label} publishes no deployment REST API. Manarouter cannot deploy for you: it generates the `
      + 'app file and the exact command, and this bundle is the deployment. Run the command yourself.');
  }
  return h('p', { class: 'gpu-honesty' },
    `The catalogue does not say whether ${label} publishes a deployment REST API, so the panel does `
    + 'not claim either way. What it can show is the generated app file and the exact command; this '
    + 'bundle is what has to be deployed, and you run it yourself.');
}

function platformExplain(platform) {
  const dep = objectOf(pick(platform, 'deployment'));
  const explain = asString(pick(dep ?? {}, 'explain')).trim();
  return explain ? h('p', { class: 'hint gpu-explain' }, explain) : null;
}

function inlineNodes(value) {
  // Markdown backticks appear in the setup model's notes and hints. They become <code> elements,
  // never markup: each fragment is a text node, so a repo name or a command cannot inject HTML.
  return asString(value).split(/(`[^`]*`)/).filter(Boolean).map((part) => (
    part.startsWith('`') && part.endsWith('`') && part.length >= 2
      ? h('code', { class: 'mono' }, part.slice(1, -1))
      : document.createTextNode(part)
  ));
}

function richHint(value, className = 'hint') {
  return h('p', { class: className }, ...inlineNodes(value));
}

function noteList(title, notes, className = 'gpu-notes') {
  const items = listOf(notes).filter((n) => n !== null && n !== undefined && n !== '');
  if (!items.length) return null;
  return h('div', { class: className },
    h('h3', {}, title),
    h('ul', {}, ...items.map((n) => h('li', {}, ...inlineNodes(messageOf(n))))));
}

function messageOf(item) {
  if (typeof item === 'string' || typeof item === 'number') return String(item);
  if (item && typeof item === 'object') {
    return asString(pick(item, 'message', 'reason', 'detail', 'error', 'text')).trim() || '—';
  }
  return '—';
}

function bundlePanel(bundle, platform, { emptyNote = null, honesty = true } = {}) {
  const box = objectOf(bundle) ?? {};
  const filename = asString(pick(box, 'filename')).trim() || 'modal_app.py';
  const text = asString(pick(box, 'text', 'bundle_text')).trim();
  const dep = objectOf(pick(platform, 'deployment'));
  const command = asString(pick(box, 'command')).trim()
    || asString(pick(dep ?? {}, 'cli')).trim()
    || `modal deploy ${filename}`;
  const sdk = asString(pick(dep ?? {}, 'sdk')).trim();
  const notes = listOf(pick(box, 'notes'));
  const warnings = listOf(pick(box, 'warnings'));

  // The explanation belongs to the bundle's first appearance. The review step already says it in
  // the step hint, so it asks for the bundle without repeating itself.
  const parts = honesty ? [modalHonestyLine(platform), platformExplain(platform)] : [];
  if (text) {
    parts.push(h('div', { class: 'gpu-bundle-head' },
      h('span', { class: 'mono' }, filename),
      copyButton(text, { label: `Copy ${filename}` })));
    // A text node, never innerHTML: the app text is generated by the conductor from operator input.
    parts.push(h('pre', { class: 'gpu-pre', 'aria-label': filename }, text));
  } else if (emptyNote) {
    parts.push(hint(emptyNote));
  }
  parts.push(h('div', { class: 'gpu-bundle-head' },
    h('span', { class: 'gpu-inline-label' }, 'Exact command'),
    copyButton(command, { label: 'Copy command' })));
  // A command is a literal too: keep it in a <pre> so a copy from the screen does not inherit
  // wrapping or markup, exactly like the file above.
  parts.push(h('pre', { class: 'gpu-pre gpu-command', 'aria-label': 'deploy command' }, command));
  // Seven consecutive two-line paragraphs read as one grey wall and none of them is optional. One
  // titled list keeps every sentence, ranks it under the file and the command, and lets the eye skip
  // the whole block once it has been read.
  const noteBlock = noteList('Before you run it', notes);
  if (noteBlock) parts.push(noteBlock);
  if (warnings.length) parts.push(noteList('Warnings that affect the deployment', warnings, 'gpu-notes gpu-caveat'));
  if (sdk) parts.push(hint(`SDK alternative, when you would rather not use the CLI: ${sdk}`));
  return h('div', { class: 'gpu-bundle' }, ...parts);
}

// ---------------------------------------------------------------------------
// Inventory mode.
// ---------------------------------------------------------------------------

const USAGE_POLL_MS = 15000;

/* The three lane platforms the merged page drives: Kaggle fine-tune runs, Colab runtimes and
   jobs, Modal deployment records. Molab, Saturn Cloud and Cerebrium were removed from this screen
   together with their attach forms, budget and bundle: the catalogue rents on Modal, Kaggle and
   Colab host the conductor's lanes, and order matters — it is the index the parallel fetch
   results are matched against. */
const LANE_PLATFORMS = Object.freeze(['kaggle', 'colab', 'modal']);

// Kaggle's own session cap. The backend refuses a larger deadline with 400 deadline_exceeds_cap
// rather than clamping; the form's max attribute carries the same number so the mistake is caught
// at the input before it is ever sent.
const KAGGLE_DEADLINE_CAP_SECS = 43200;

// ---------------------------------------------------------------------------
// Lane workbench helpers (merged from the former #/gpu-jobs view).
//
// The jobs page is now the lower half of this one route: Kaggle runs, Colab runtimes and jobs,
// and the Modal deployment records. The lane tiles up top hold each platform's live status; the
// section cards below hold the work each lane actually drives. The honesty rules are the same:
// a route this view does not know to exist gets no button; a refusal is quoted from the backend;
// a missing value renders as an em dash; nothing is invented. Every server string enters the DOM
// as a text node through h() — there is deliberately no innerHTML in this file.
// ---------------------------------------------------------------------------

// The lane status route differs per platform: Colab answers on its own bare route, the others on
// `/status`. A lane that answers 404 (Modal has no status route) is named for what it is, not
// blanked — the same honesty the disclosure applies to its lane cards.
function laneStatusPath(platform) {
  return platform === 'colab' ? '/api/gpu/lanes/colab' : '/api/gpu/lanes/' + platform + '/status';
}

/** Run states are the lanes' own snake_case words: quoted as-is, coloured only when known. */
function stateChip(state) {
  const text = dashes(state);
  if (text === 'running') return chip(text, 'chip-green');
  if (text === 'failed') return chip(text, 'chip-red');
  if (text === 'expired') return chip(text, 'chip-amber');
  return chip(text, 'chip-neutral');
}

/**
 * One readiness line, in the lane's own vocabulary. Only ready:true is green; a refusal or a
 * missing field is plain text, never an invented verdict.
 */
function readinessChip(status) {
  if (status?.ready === true) return chip('ready', 'chip-green');
  if (status?.ready === false) return chip('not ready', 'chip-neutral');
  const count = listOf(pick(status, 'accounts')).length;
  if (count > 0) return chip(String(count) + (count === 1 ? ' account' : ' accounts'), 'chip-neutral');
  return chip('status unknown', 'chip-neutral');
}

// Colab's workload words come from the status body (WorkloadKind::ALL, lowercase serde).
function colabWorkloads(status) {
  const listed = listOf(pick(status, 'workloads')).map((w) => asString(w).trim()).filter(Boolean);
  return listed.length ? listed : [];
}

// Colab runtime states are Google's spellings, verbatim (summarize_runtime).
function colabStateClass(state) {
  const s = asString(state).trim();
  if (s === 'ACTIVE') return 'chip-green';
  if (s === 'PROVISIONING') return 'chip-amber';
  return 'chip-neutral';
}

// The Colab job states the registry uses: queued, uploading, executing, fetching, completed, failed.
function colabJobStateClass(state) {
  const s = asString(state).trim();
  if (s === 'completed') return 'chip-green';
  if (s === 'failed') return 'chip-red';
  if (s === 'uploading' || s === 'executing' || s === 'fetching') return 'chip-green';
  return 'chip-neutral';
}

/** A lane error that only says the credential is missing, not that the route is broken. */
function credentialProblem(err) {
  if (!err) return null;
  const code = asString(err.code).trim();
  if (code === 'colab_oauth_unavailable' || code === 'http-401' || err.status === 401) return err;
  return null;
}

/**
 * A labelled control row with optional, explicitly associated help text — the workbench forms'
 * field treatment (the setup flow's fieldRow(wizard, desc) is a different machine: it renders
 * descriptors from the setup model, not operator-keyed values).
 */
function jobFieldRow(labelText, control, help, name, { required = false, wide = false } = {}) {
  const id = 'gpu-job-' + String(name ?? labelText).toLowerCase().replace(/[^a-z0-9]+/g, '-');
  control.id = id;
  // Text, number, select and multiline controls share the panel's standard field treatment.
  // Checkboxes keep their native compact geometry.
  if (control.tagName !== 'INPUT' || control.getAttribute('type') !== 'checkbox') {
    control.classList?.add('input');
  }
  const row = h('div', { class: wide ? 'field gpu-field gpu-form-wide' : 'field gpu-field' },
    h('label', { for: id }, labelText), control);
  if (name) fieldData(control, name);
  if (required) {
    control.setAttribute('required', '');
    control.setAttribute('aria-required', 'true');
  }
  if (help) {
    const helpId = id + '-help';
    control.setAttribute('aria-describedby', helpId);
    row.append(h('p', { class: 'hint', id: helpId }, help));
  }
  return row;
}

// --- form helpers: collect + validate, mirroring the backend's refusals -------------------

function textValue(form, name) {
  return asString(form.querySelector('[data-field="' + name + '"]')?.value).trim();
}

function kaggleSpecFromForm(form, accountNames) {
  const deadlineRaw = textValue(form, 'deadline_secs');
  const spec = {
    account: accountNames.length === 1 ? accountNames[0] : textValue(form, 'account'),
    username: textValue(form, 'username'),
    model: textValue(form, 'model'),
    script: asString(form.querySelector('[data-field="script"]')?.value),
    dataset_sources: textValue(form, 'dataset_sources')
      .split(',').map((s) => s.trim()).filter(Boolean),
    language: 'python',
    enable_internet: form.querySelector('[data-field="enable_internet"]')?.checked !== false,
  };
  const accelerator = textValue(form, 'accelerator');
  if (accelerator) spec.accelerator = accelerator;
  if (deadlineRaw) spec.deadline_secs = Number(deadlineRaw);
  return spec;
}

/** Wrap field problems in the error-envelope shape applyFieldErrors reads. */
function fieldProblems(problems) {
  return { message: 'Check the marked fields.', details: problems };
}

/** The same refusals the lane makes, so the operator sees them before a 400 does. */
function kaggleValidate(spec) {
  const problems = [];
  const add = (field, message) => problems.push({ field, message });
  if (!spec.account) add('account', 'choose or name the kaggle account the run bills to');
  if (!spec.username) add('username', 'the profile read cannot supply the username');
  if (!spec.model) add('model', 'name the model to fine-tune');
  if (!spec.script.trim()) add('script', 'the training script is uploaded verbatim; it is required');
  if (!spec.dataset_sources.length) add('dataset_sources', 'at least one dataset source is required');
  const dl = spec.deadline_secs;
  if (dl !== undefined) {
    if (!Number.isFinite(dl) || dl < 1) add('deadline_secs', 'deadline must be a positive number of seconds');
    else if (dl > KAGGLE_DEADLINE_CAP_SECS) add('deadline_secs', 'above the lane\u2019s 12 h cap (43200); the backend refuses, it never clamps');
  }
  return problems;
}

function colabRequestFromForm(form) {
  const workload = textValue(form, 'workload');
  const request = {
    workload,
    runtime: textValue(form, 'runtime'),
    output_paths: textValue(form, 'output_paths')
      .split(',').map((s) => s.trim()).filter(Boolean),
  };
  const finetuneId = textValue(form, 'finetune_id');
  const script = asString(form.querySelector('[data-field="script"]')?.value);
  if (workload === 'finetune') request.finetune_id = finetuneId;
  if (workload === 'custom') request.script = script;
  const label = textValue(form, 'label');
  if (label) request.label = label;
  return request;
}

/** The same refusals validate_session_request makes, surfaced before the 400 is. */
function colabValidate(request) {
  const problems = [];
  const add = (field, message) => problems.push({ field, message });
  if (request.workload !== 'finetune' && request.workload !== 'custom') add('workload', 'pick a workload the lane names');
  if (!request.runtime) add('runtime', 'the Google runtime resource name is required');
  if (request.workload === 'finetune' && !request.finetune_id) add('finetune_id', 'finetune requires a recipe id');
  if (request.workload === 'custom' && !request.script.trim()) add('script', 'custom requires a script');
  if (request.output_paths.length > 32) add('output_paths', 'capped at 32 entries');
  for (const path of request.output_paths) {
    if (path.startsWith('/') || path.split('/').some((seg) => seg === '..')) {
      add('output_paths', 'entries must be relative to the runtime home, not ' + path);
      break;
    }
  }
  return problems;
}

export async function render(mount, ctx, param = null) {
  navigateFromView = (hash) => ctx.navigate(hash);
  mount.classList?.add('gpu-rentals');
  const parts = asString(param).split('/').filter(Boolean);
  const head = (parts[0] ?? '').toLowerCase();
  if (head === 'new') {
    await renderSetup(mount, ctx, parts[1] ?? null);
    return;
  }
  // Inventory is not the setup flow: a draft kept from a previous visit must not look like it
  // belongs to the table the operator is now looking at.
  setupSession = null;
  await renderInventory(mount, ctx);
}

function normaliseAccount(raw) {
  const id = asString(pick(raw, 'id', 'account_id', 'slug')).trim();
  const token = asString(pick(raw, 'secret_ref', 'credential_ref')).trim();
  const usage = objectOf(pick(raw, 'usage'));
  return {
    id,
    label: asString(pick(raw, 'label', 'name')).trim() || id || '(unnamed account)',
    platform: asString(pick(raw, 'platform', 'platform_id')).trim(),
    plan: asString(pick(raw, 'plan', 'plan_id')).trim(),
    // The non-secret Modal workspace the account's apps deploy into: half of the derived endpoint URL.
    workspace: asString(pick(raw, 'workspace')).trim(),
    // The conductor reports whether the plan was actually recorded, as distinct from the plan
    // string it defaults to. Keep that distinction so an unknown plan is not read as a paid one.
    planKnown: asBool(pick(raw, 'plan_is_known', 'planKnown')),
    effectivePlan: asString(pick(raw, 'effective_plan', 'effectivePlan')).trim(),
    tokenRef: token,
    fingerprint: asString(pick(raw, 'credential_fingerprint', 'secret_fingerprint', 'fingerprint',
      'token_fingerprint', 'secret_ref_fingerprint')).trim(),
    // A token is no longer account state; these two read only a legacy account that still carries
    // one (`hf_secret_ref`), so an older configuration keeps showing what it holds.
    hfFingerprint: asString(pick(raw, 'hf_token_fingerprint', 'hfFingerprint')).trim(),
    hasCredential: asBool(pick(raw, 'has_credential', 'credential_present')),
    hasHfToken: asBool(pick(raw, 'has_hf_token', 'hasHfToken')),
    maxContainers: asNumber(pick(raw, 'max_concurrent_containers', 'container_ceiling', 'max_containers')),
    note: asString(pick(raw, 'note')).trim(),
    gpuRequests: asNumber(pick(raw, 'gpu_requests', 'requests')) ?? asNumber(pick(usage, 'gpu_requests')),
    gpuSeconds: asNumber(pick(raw, 'gpu_seconds')) ?? asNumber(pick(usage, 'gpu_seconds')),
    costUsd: asNumber(pick(raw, 'cost_usd', 'cost')) ?? asNumber(pick(usage, 'cost_usd')),
    usageUnavailable: asString(pick(raw, 'usage_unavailable', 'usageUnavailable')).trim(),
    raw,
  };
}

/**
 * One recorded HuggingFace token.
 *
 * Its own entity, not a field of an account: `id` is what a deployment names, `hasSecret` says
 * whether the vault entry is present, and `problems` is the conductor's list of what is wrong with
 * it. The value itself is never in this object — the API only ever sends a fingerprint.
 */
function normaliseHfToken(raw) {
  const id = asString(pick(raw, 'id', 'token_id')).trim();
  return {
    id,
    label: asString(pick(raw, 'label', 'name')).trim() || id || '(unnamed token)',
    secretRef: asString(pick(raw, 'secret_ref', 'vault_id')).trim(),
    fingerprint: asString(pick(raw, 'fingerprint')).trim(),
    hasSecret: asBool(pick(raw, 'has_secret', 'hasSecret')),
    note: asString(pick(raw, 'note')).trim(),
    problems: listOf(pick(raw, 'problems')).map((entry) => asString(entry)).filter(Boolean),
    raw,
  };
}

/**
 * A batch's fill policy in one short line. "Batch" on its own does not say whether a half-full batch
 * may go out, and that difference changes the latency a caller sees, so the table states it. A
 * handed-down record that predates the shape says so instead of guessing either policy.
 */
function modeFillHint(batch) {
  const shape = objectOf(batch);
  if (!shape) return h('span', { class: 'hint' }, ' · fill policy not recorded');
  const size = asNumber(pick(shape, 'size'));
  const fill = asString(pick(shape, 'fill')).trim() || 'full';
  const secs = asNumber(pick(shape, 'timeout_secs'));
  const sizeText = size === null ? 'a batch' : `batches of ${size}`;
  if (fill === 'timeout') {
    return h('span', { class: 'hint' }, ` · ${sizeText}, ships after ${secs === null ? 'a timeout' : `${secs}s`} if not full`);
  }
  return h('span', { class: 'hint' }, ` · ${sizeText}, waits until full`);
}

function normaliseDeployment(raw) {
  const deployment = objectOf(pick(raw, 'deployment', 'rental')) ?? raw;
  const sizing = objectOf(pick(raw, 'sizing', 'derived_sizing')) ?? objectOf(pick(deployment, 'sizing'));
  return {
    providerId: asString(pick(raw, 'provider_id', 'providerId', 'id')).trim(),
    accountId: asString(pick(raw, 'account_id', 'account', 'accountId')).trim(),
    // The token this deployment named, or empty for a public repository.
    hfToken: asString(pick(raw, 'hf_token', 'hfToken')).trim(),
    repo: asString(pick(deployment, 'repo', 'repository')).trim(),
    gpu: asString(pick(deployment, 'gpu', 'gpu_id')).trim(),
    gpuCount: asNumber(pick(deployment, 'gpu_count', 'gpuCount')),
    weightQuant: asString(pick(deployment, 'weight_quant', 'quant')).trim(),
    kvCacheDtype: asString(pick(deployment, 'kv_cache_dtype', 'kv_dtype')).trim(),
    mode: asString(pick(deployment, 'mode')).trim(),
    // How a batch fills: `size`, `fill` ('full' or 'timeout') and, only for a timed batch, the
    // seconds it waits. Absent on a streaming deployment and on a legacy batch record that
    // predates the shape — which is what `problems` then reports.
    batch: objectOf(pick(deployment, 'batch')),
    maxModelLen: asNumber(pick(deployment, 'max_model_len')),
    maxNumSeqs: asNumber(pick(deployment, 'max_num_seqs')),
    shutdownCooldownSecs: asNumber(pick(deployment, 'shutdown_cooldown_secs')),
    baseUrl: asString(pick(raw, 'base_url', 'baseUrl')).trim(),
    startupFlags: listOf(pick(deployment, 'startup_flags')).map(asString),
    accounts: listOf(pick(raw, 'accounts'))
      .map(objectOf)
      .filter(Boolean)
      .map((entry) => ({
        id: asString(pick(entry, 'id')).trim(),
        enabled: asBool(pick(entry, 'enabled')) !== false,
      }))
      .filter((entry) => entry.id),
    enabled: asBool(pick(raw, 'enabled')),
    sizing,
    problems: listOf(pick(raw, 'problems')).map(objectOf).filter(Boolean),
    hardwareProblems: listOf(pick(raw, 'hardware_problems', 'hardwareProblems')).map(objectOf).filter(Boolean),
    bundle: pick(raw, 'bundle', 'bundle_text'),
    bundleFilename: asString(pick(raw, 'bundle_filename')).trim(),
    command: asString(pick(raw, 'command', 'deploy_command')).trim(),
    raw,
  };
}

async function renderInventory(mount, ctx) {
  const view = {
    alive: true,
    rentals: null,
    catalog: null,
    lanes: null,
    rentalsError: null,
    catalogError: null,
    lanesError: null,
    platformId: null,
    selectedDeploymentId: null,
    updatedAt: null,
    quietFailed: false,
    laneStatuses: null,
    planBusy: false,
    planResult: null,
    // The lane workbench (former #/gpu-jobs): lane statuses for the three platforms, the Kaggle
    // run registry, Colab's runtimes and job registry, and the Colab serving refusal document.
    // A lane that is down leaves the others untouched, the same independence the lane cards give
    // each other.
    laneStatus: {},        // platform -> lane status body
    laneStatusError: {},   // platform -> ApiError from GET status
    runs: null,            // GET /api/gpu/lanes/kaggle/runs body
    runsError: null,
    sessions: null,       // GET /api/gpu/lanes/colab/sessions body
    sessionsError: null,
    runtimes: null,       // GET /api/gpu/lanes/colab/runtimes body
    runtimesError: null,
    servingFacts: null,   // GET /api/gpu/lanes/colab/serving — the documented refusal
    servingFactsError: null,
    pollBusy: {},         // run or job id -> true while its poll/cancel request is in flight
    lifecycleBusy: {},    // provider id -> true while its deploy/stop/restart request is in flight
    deploymentOutcomes: {}, // provider id -> the last lifecycle answer, rendered under its row
    drafts: {},           // form name -> { field: value }, so a 15 s repaint never wipes typing
    guardArmed: false,
    guardFn: null,
  };

  const countEl = h('span', { class: 'count gpu-count', 'aria-live': 'polite' }, 'GPU');
  const statusEl = h('p', { class: 'hint gpu-status', role: 'status' }, 'Loading GPU rentals…');
  const usageEl = h('span', { class: 'gpu-usage' });
  const plansBox = h('div', { class: 'gpu-plans' });
  const accountsBox = h('div', { class: 'gpu-accounts' });
  const catalogBox = h('div', { class: 'gpu-catalog' });
  // The lane workbench (merged from the former #/gpu-jobs route): the three compact lane cards
  // up top, and the Modal card's own surface — its deployment records, the generated bundle with
  // its honesty line, and the launch-plan preview.
  const laneTilesBox = h('div', { class: 'gpu-lane-tiles' });
  const modalRecordsBox = h('div', { class: 'gpu-modal-records' });
  const bundleBox = h('div', { class: 'gpu-bundle-panel' });
  const planBox = h('div', { class: 'gpu-plan' });

  // One toolbar for the whole page: the rentals page used to carry its own state lines and the
  // jobs page its own counts — now the counts read both halves, and the single Refresh re-reads
  // every surface. The verbs stay on the right: records are added by windows, not by a verb here.
  const jobStatsEl = h('span', { class: 'gpu-job-stats' });
  const toolbar = h('div', { class: 'toolbar gpu-toolbar' },
    h('span', { class: 'gpu-toolbar-title' }, 'GPU'),
    countEl,
    jobStatsEl,
    h('span', { class: 'spacer' }),
    ghostButton('Refresh', () => refresh(false),
      'Re-read the rentals, the lane statuses and every registry'),
    ghostButton('Add HuggingFace token', () => openHfTokenDialog(view, ctx),
      'Record a HuggingFace token; a gated repository names one token, and one token may serve every account'),
    button('Deploy model', () => openDeployDialog(view, ctx),
      { className: 'btn btn-primary', title: 'Choose a model, stream or batch, a card and a quantisation; the window checks that it fits before recording it' }));

  // What is rented comes first, then the lane workbench, then what a rental can be attached to,
  // then what is available. The lane workbench (merged from the former #/gpu-jobs route) is three
  // cards: one compact tile per platform lane, and the Kaggle, Colab and Modal section cards that
  // hold the work each lane drives — the Kaggle submit form and runs, the Colab runtimes, jobs,
  // start form and Inference block, and the Modal deployment records with their bundle and
  // honesty lines.
  const lanesCard = h('section', { class: 'card gpu-section gpu-lanes-card' },
    cardHead('Lanes'),
    hint('One card per lane: its live status, the workloads it drives, the counts the toolbar '
      + 'quotes, and what the host is allowed to be used for. A refusal is the platform\'s rule '
      + 'quoted back, not this router\'s preference — and not a live quota, which only the '
      + 'platform counts.'),
    laneTilesBox);
  const kaggleCard = section('Kaggle');
  const colabCard = section('Colab');
  const modalCard = section('Modal');
  modalCard.append(modalRecordsBox, bundleBox, planBox);

  // Plan limits are reference material — the tiers each host publishes — so they stay one
  // collapsed disclosure at the foot of the page, the way the rentals page had them. The
  // generated deploy command and the launch preview moved up with the Modal card they belong to.
  const advanced = h('details', { class: 'gpu-advanced' },
    h('summary', {}, 'Platform details'),
    hint('Plan tiers, quoted with their sources. The deploy command and the lane policy live on '
      + 'their own cards above; nothing here is needed to rent a GPU.'),
    plansBox);

  // The toolbar is the head of the first frame, not a strip floating above three boxes: on the
  // providers page the counts and the verbs sit inside the same border as the list they describe.
  // One toolbar for the whole page: the counts read both halves (the rentals and the lane
  // registries) and the single Refresh re-reads every surface, so the lane cards carry no button.
  mount.replaceChildren(
    h('section', { class: 'card gpu-list-card' }, toolbar, statusEl),
    lanesCard, kaggleCard, colabCard, modalCard,
    accountsBox, catalogBox, advanced);

  function setStatus(text) {
    statusEl.textContent = text;
    statusEl.hidden = !text;
  }

  async function refresh(quiet) {
    if (!view.alive) return;
    if (!quiet) setStatus('Reading GPU rentals…');
    const [rentals, catalog, lanes, laneStatuses] = await Promise.allSettled([
      api.get('/api/gpu/rentals'),
      api.get('/api/gpu/catalog'),
      api.get('/api/lanes'),
      Promise.allSettled(LANE_PLATFORMS.map((platform) => api.get(laneStatusPath(platform)))),
    ]);
    if (!view.alive) return;
    view.rentals = rentals.status === 'fulfilled' ? rentals.value : null;
    view.rentalsError = rentals.status === 'rejected' ? rentals.reason : null;
    view.catalog = catalog.status === 'fulfilled' ? catalog.value : null;
    view.catalogError = catalog.status === 'rejected' ? catalog.reason : null;
    view.lanes = lanes.status === 'fulfilled' ? lanes.value : null;
    view.lanesError = lanes.status === 'rejected' ? lanes.reason : null;
    // The inner `Promise.allSettled` never rejects, so the only useful signal is whether the
    // wrapper itself settled. When it did not, every lane reports the same reason rather than one
    // card silently disappearing.
    if (laneStatuses.status === 'fulfilled' && Array.isArray(laneStatuses.value)) {
      view.laneStatuses = laneStatuses.value.map((r) => (
        r.status === 'fulfilled'
          ? { ok: true, data: r.value }
          : { ok: false, error: r.reason }
      ));
    } else {
      const reason = laneStatuses.reason instanceof Error
        ? laneStatuses.reason
        : new Error('lane status requests did not settle');
      view.laneStatuses = LANE_PLATFORMS.map(() => ({ ok: false, error: reason }));
    }
    // Mirror the settled lane statuses into the per-platform maps the lane tiles and section cards
    // read. A lane that answers 404 (Modal has no status route) is recorded as an error, not blanked.
    for (let i = 0; i < LANE_PLATFORMS.length; i++) {
      const platform = LANE_PLATFORMS[i];
      const entry = view.laneStatuses[i];
      if (entry && entry.ok) {
        view.laneStatus[platform] = objectOf(entry.data) ?? {};
        delete view.laneStatusError[platform];
      } else {
        view.laneStatusError[platform] = entry ? entry.error : new Error('no data');
        delete view.laneStatus[platform];
      }
    }
    // The lane workbench registries: each read is independent, so one that refuses or 404s leaves
    // the others untouched. Modal has no run/session routes; it answers through the deployments the
    // rentals read above already holds.
    const [runsResult, runtimesResult, sessionsResult, servingResult] = await Promise.allSettled([
      api.get('/api/gpu/lanes/kaggle/runs'),
      api.get('/api/gpu/lanes/colab/runtimes'),
      api.get('/api/gpu/lanes/colab/sessions'),
      api.get('/api/gpu/lanes/colab/serving'),
    ]);
    if (!view.alive) return;
    view.runs = runsResult.status === 'fulfilled' ? (objectOf(runsResult.value) ?? {}) : null;
    view.runsError = runsResult.status === 'fulfilled' ? null : runsResult.reason;
    view.runtimes = runtimesResult.status === 'fulfilled' ? (objectOf(runtimesResult.value) ?? {}) : null;
    view.runtimesError = runtimesResult.status === 'fulfilled' ? null : runtimesResult.reason;
    view.sessions = sessionsResult.status === 'fulfilled' ? (objectOf(sessionsResult.value) ?? {}) : null;
    view.sessionsError = sessionsResult.status === 'fulfilled' ? null : sessionsResult.reason;
    if (servingResult.status === 'fulfilled') {
      view.servingFacts = objectOf(pick(objectOf(servingResult.value) ?? {}, 'serving'));
      view.servingFactsError = null;
    } else {
      view.servingFacts = null;
      view.servingFactsError = servingResult.reason;
    }
    view.updatedAt = new Date();
    if (quiet) view.quietFailed = Boolean(view.rentalsError || view.catalogError);
    paint();
  }

  function platformList() {
    return listOf(pick(view.catalog, 'platforms'));
  }

  function currentPlatform() {
    const platforms = platformList();
    if (!platforms.length) return null;
    const found = platforms.find((p) => asString(pick(p, 'id')) === view.platformId);
    if (found) return found;
    view.platformId = asString(pick(platforms[0], 'id'));
    return platforms[0];
  }

  function platformById(id) {
    return platformList().find((p) => asString(pick(p, 'id')) === id) ?? null;
  }

  function planLimitsFor(platformId) {
    for (const platform of platformList()) {
      if (asString(pick(platform, 'id')) !== platformId) continue;
      return {
        platform,
        limits: listOf(pick(platform, 'plan_limits', 'planLimits')),
        maxConcurrent: objectOf(pick(platform, 'max_concurrent_containers')),
      };
    }
    return { platform: null, limits: [], maxConcurrent: null };
  }

  // -- the lane workbench (merged from the former #/gpu-jobs view) -------------------
  //
  // One compact card per platform lane, up top in the Lanes section: the live status chip, the
  // workload words the lane reports, the counts the toolbar quotes, and the lane's policy row from
  // /api/lanes (shape, inbound, submission, refusals, sources). The platform section cards below
  // hold the work each lane actually drives: Kaggle's submit form and runs, Colab's runtimes,
  // jobs and start form, Modal's deployment records with their bundles and honesty lines. A lane
  // that is down leaves the others untouched, exactly as the old lane cards promised.

  function laneCounts(platform) {
    // Data-backed: a count that has not been read yet is an em dash, never zero.
    const n = (value, one, many) => (value == null ? '—' : `${value} ${value === 1 ? one : many}`);
    if (platform === 'kaggle') {
      return [['runs', n(view.runs ? listOf(pick(view.runs, 'runs')).length : null, 'run', 'runs')]];
    }
    if (platform === 'colab') {
      const runtimes = view.runtimes ? listOf(pick(view.runtimes, 'runtimes')).length : null;
      const jobs = view.sessions ? listOf(pick(view.sessions, 'sessions', 'jobs')).length : null;
      return [
        ['runtimes', n(runtimes, 'runtime', 'runtimes')],
        ['jobs', n(jobs, 'job', 'jobs')],
      ];
    }
    const deployments = view.rentals
      ? listOf(pick(view.rentals, 'deployments')).length
      : null;
    return [['deployments', n(deployments, 'deployment', 'deployments')]];
  }

  /** One lane's policy row from GET /api/lanes: the refusal lines, the sources, the headline. */
  function lanePolicy(platform) {
    if (view.lanesError) return { missing: true, reason: 'GET /api/lanes failed' };
    if (!view.lanes) return { missing: true, reason: 'not read yet' };
    const lanes = listOf(pick(view.lanes, 'lanes'));
    const lane = lanes.find((entry) => asString(pick(entry, 'id')).toLowerCase() === platform) ?? null;
    if (!lane) return { missing: true, reason: 'no row in the lane catalogue' };
    const refusals = objectOf(pick(lane, 'refusals'));
    const reasons = [
      ...listOf(pick(refusals, 'synchronous')).map((r) => ({ r, traffic: 'requests' })),
      ...listOf(pick(refusals, 'batch')).map((r) => ({ r, traffic: 'batch' })),
    ];
    const seen = new Set();
    const lines = [];
    for (const item of reasons) {
      const message = asString(pick(item.r, 'message')).trim();
      const key = `${item.traffic}\u0000${message}`;
      if (!message || seen.has(key)) continue;
      seen.add(key);
      lines.push(item);
    }
    // One link per distinct host, so a lane that cites five pages on one host does not repeat it.
    const hosts = new Map();
    for (const url of listOf(pick(lane, 'sources'))) {
      const href = safeHref(url);
      if (!href) continue;
      let host = href;
      try { host = new URL(href).host.replace(/^www\./, ''); } catch { /* keep the url as the label */ }
      if (!hosts.has(host)) hosts.set(host, href);
    }
    return {
      missing: false,
      display: dashes(pick(lane, 'display') || pick(lane, 'id')),
      shape: asString(pick(lane, 'shape')).trim(),
      inbound: asString(pick(lane, 'inbound')).trim(),
      submission: asString(pick(lane, 'submission')).trim(),
      lines,
      usable: lines.length === 0,
      docs: hosts,
      headline: asString(pick(lane, 'headline')).trim(),
    };
  }

  /** The one live status fact a lane tile may show per platform, in the lane's own vocabulary. */
  function laneTileChip(platform) {
    if (platform === 'kaggle') {
      if (view.laneStatus.kaggle) return readinessChip(view.laneStatus.kaggle);
      return view.laneStatusError.kaggle ? chip('status unknown', 'chip-neutral') : chip('status unknown', 'chip-neutral');
    }
    // Colab has no `ready` word: its credential state is the lane's own oauth state, quoted.
    if (platform === 'colab') {
      const status = view.laneStatus.colab;
      if (view.laneStatusError.colab) return chip('status unknown', 'chip-neutral');
      const oauth = objectOf(pick(status, 'oauth'));
      const state = asString(pick(oauth, 'state')).trim();
      if (state) return chip('oauth: ' + state, state === 'ready' ? 'chip-green' : 'chip-neutral');
      return status ? chip('status known', 'chip-neutral') : chip('status unknown', 'chip-neutral');
    }
    // Modal answers 404 on its status route: say so, in the lane's own shape, not as a failure.
    if (view.laneStatusError.modal) {
      const err = view.laneStatusError.modal;
      if (err?.status === 404 || err?.code === 'http-404') return chip('no lane status route', 'chip-neutral');
      return chip('status unknown', 'chip-neutral');
    }
    return chip('status unknown', 'chip-neutral');
  }

  /** Kaggle's account rows keep the old lane card's shape: label, host, health, failures, probe. */
  function laneAccountRow(acc) {
    if (typeof acc === 'string' || typeof acc === 'number') {
      return h('li', {}, h('span', { class: 'mono' }, asString(acc).trim() || '(unnamed)'));
    }
    const box = objectOf(acc);
    const label = asString(pick(box, 'account', 'label')).trim() || '(unnamed)';
    const host = asString(pick(box, 'host')).trim();
    const health = asString(pick(box, 'health')).trim();
    const probeError = asString(pick(box, 'last_probe_error')).trim();
    const failures = asNumber(pick(box, 'failure_count', 'failures'));
    const parts = [h('span', { class: 'mono' }, label)];
    if (host) parts.push(h('span', { class: 'hint' }, ` · ${host}`));
    if (health) parts.push(h('span', { class: 'hint' }, ` · ${health}`));
    if (failures !== null && failures > 0) parts.push(h('span', { class: 'hint mono' }, `failures: ${failures}`));
    // The lane's own measurement of the last probe, including the sentence a restored account
    // carries before it has been dialled ("restored from the vault; not probed since …").
    if (probeError) parts.push(h('span', { class: 'hint gpu-lane-probe' }, ` · ${probeError}`));
    return h('li', {}, ...parts);
  }

  /**
   * The Lanes section: one compact card per platform lane. Status chip, workload words, the
   * counts the toolbar quotes, the lane's own endpoint, its policy row, and — for Kaggle — the
   * attached accounts and warnings the old lane card carried.
   */
  function paintLanes() {
    laneTilesBox.replaceChildren();
    for (const platform of LANE_PLATFORMS) {
      const title = platform === 'kaggle' ? 'Kaggle' : platform === 'colab' ? 'Colab' : 'Modal';
      const tile = h('div', { class: 'gpu-lane-tile', 'data-lane': platform });
      const head = h('div', { class: 'gpu-lane-tile-head' },
        h('span', { class: 'gpu-lane-tile-name' }, platform.toUpperCase()),
        laneTileChip(platform));
      tile.append(head);

      // Workload words: each lane's own, as its status reports them. Static tags — there is
      // nothing to press, and an inert control that looks pressable is a dead affordance.
      const status = view.laneStatus[platform];
      const labels = [];
      if (platform === 'kaggle') labels.push(asString(pick(status, 'kind')).trim() || 'fine-tune');
      else if (platform === 'colab') {
        const kinds = colabWorkloads(status);
        labels.push(...(kinds.length ? kinds : ['workloads unknown']));
      } else labels.push('serving (deployments)');
      const workloads = h('div', { class: 'gpu-workloads' },
        ...labels.map((label) => chip(label, 'chip-neutral gpu-workload',
          'Workload this platform currently drives, as its lane reports it')));
      tile.append(h('div', { class: 'gpu-workloads-line' },
        h('span', { class: 'gpu-inline-label' }, 'workloads'), workloads));

      // The counts the toolbar quotes: runs, sessions, deployments. Unread stays an em dash.
      tile.append(h('div', { class: 'gpu-lane-counts' },
        ...laneCounts(platform).map(([label, value]) =>
          h('span', { class: 'hint mono gpu-lane-count' }, label + ' ' + value))));

      // The endpoint the lane answers on, quoted in mono the way the old lane card did.
      tile.append(h('p', { class: 'hint mono gpu-lane-endpoint' }, laneStatusPath(platform).replace(/^\//, 'GET ')));

      // The policy row from /api/lanes: shape, inbound, submission, refusals, sources, headline.
      const policy = lanePolicy(platform);
      if (policy.missing) {
        tile.append(h('p', { class: 'hint' },
          policy.reason === 'not read yet'
            ? 'The lane catalogue has not been read yet.'
            : `${policy.reason === 'no row in the lane catalogue' ? 'GET /api/lanes names no row for ' + title.toLowerCase() : title + ': ' + policy.reason}, so nothing is claimed about its policy`));
      } else {
        const rows = [
          ['shape', policy.shape || '—'],
          ['inbound', policy.inbound || '—'],
          ['submission', policy.submission || '—'],
        ];
        const policyBox = h('div', { class: 'gpu-fact-block gpu-lane-policy' },
          h('div', { class: 'gpu-inline-label' }, 'policy'),
          kv(rows));
        tile.append(policyBox);
        if (policy.lines.length) {
          tile.append(h('div', { class: 'gpu-lane-why' },
            ...policy.lines.map(({ r, traffic }) => {
              const clause = asString(pick(r, 'clause')).trim();
              const source = asString(pick(r, 'source')).trim();
              const code = asString(pick(r, 'code')).trim();
              // The code goes in the title, not on the line: it is what the docs and the logs
              // name the refusal by, and it would be noise next to the sentence a human needs.
              return h('p', { class: 'gpu-lane-refusal' },
                h('span', { class: 'gpu-lane-traffic', title: code || null }, traffic),
                ' ',
                asString(pick(r, 'message')),
                clause ? h('q', { class: 'gpu-lane-clause' }, clause) : null,
                source ? h('span', { class: 'hint' }, ' · ', externalLink(source, 'source')) : null);
            })));
        } else {
          tile.append(h('span', { class: 'gpu-lane-ok' }, 'usable'));
        }
        if (policy.docs.size) {
          tile.append(h('div', { class: 'gpu-lane-docs' },
            ...[...policy.docs].map(([host, href]) => externalLink(href, host))));
        }
        if (policy.headline) {
          tile.append(h('p', { class: 'hint gpu-lane-headline' }, `${policy.display}: ${policy.headline}`));
        }

        // Kaggle only: the attached accounts and the lane's own warnings and note, carried over
        // from the old lane card. Colab and Modal keep their live detail in their own section.
        if (platform === 'kaggle') {
          const kStatus = view.laneStatus.kaggle ?? {};
          const kErr = view.laneStatusError.kaggle;
          if (kErr) {
            tile.append(h('p', { class: 'hint' },
              'The kaggle lane status has not been read, so its accounts stay unknown.'));
          } else if (status) {
            const accounts = listOf(pick(status, 'accounts'));
            const warnings = listOf(pick(status, 'warnings')).map(objectOf).filter(Boolean);
            const detail = asString(pick(status, 'detail')).trim();
            const note = asString(pick(status, 'notes', 'note')).trim();
            if (detail) tile.append(h('p', { class: 'hint' }, detail));
            if (note) tile.append(h('p', { class: 'hint' }, note));
            if (warnings.length) {
              const warningLines = [];
              for (const w of warnings) {
                const code = asString(pick(w, 'code')).trim();
                const msg = asString(pick(w, 'message', 'reason', 'text')).trim();
                warningLines.push(code ? `${code}: ${msg}` : msg);
              }
              tile.append(h('ul', { class: 'gpu-warnings' },
                ...warningLines.map((l) => h('li', {}, l))));
            }
            if (accounts.length) {
              tile.append(h('div', { class: 'gpu-fact-block' },
                h('div', { class: 'gpu-inline-label' }, 'accounts'),
                h('ul', { class: 'gpu-lane-accounts' }, ...accounts.map(laneAccountRow))));
            } else {
              tile.append(h('p', { class: 'hint' },
                'The conductor has no account attached for this lane. Attach a kaggle rental '
                + 'account and store its KGAT token in the vault; the lane submits fine-tune '
                + 'jobs through Kaggle\'s hosted MCP API.'));
            }
          }
        }
      }
      laneTilesBox.append(tile);
    }
  }

  // --- draft preservation: the 15 s poll repaints the forms, and a repaint must never wipe a
  // half-written submission. The baseline is captured at render time, so pre-filled values (a
  // readonly account name, a default workload) do not arm the leave guard on their own.
  function wireDraft(form, formName) {
    const readField = (el) => (el.type === 'checkbox' ? Boolean(el.checked) : String(el.value ?? ''));
    const initial = {};
    for (const el of form.querySelectorAll('[data-field]')) {
      initial[el.dataset.field] = readField(el);
    }
    const capture = () => {
      const next = {};
      for (const el of form.querySelectorAll('[data-field]')) {
        next[el.dataset.field] = readField(el);
      }
      const edited = Object.entries(next).some(([field, value]) => value !== initial[field]);
      view.drafts[formName] = edited ? next : null;
      syncLeaveGuard();
    };
    // Listen on the controls as well as the form: events bubble in a real browser, but the
    // panel's no-jsdom tests dispatch on the control itself.
    form.addEventListener('input', capture);
    for (const el of form.querySelectorAll('[data-field]')) {
      el.addEventListener('input', capture);
      el.addEventListener('change', capture);
    }
    const saved = view.drafts[formName];
    if (!saved) return;
    for (const el of form.querySelectorAll('[data-field]')) {
      const value = saved[el.dataset.field];
      if (value === undefined) continue;
      if (el.type === 'checkbox') el.checked = Boolean(value);
      else el.value = String(value);
    }
  }

  function clearDraft(formName) {
    delete view.drafts[formName];
    syncLeaveGuard();
  }

  // The guard arms only while some form carries an edit, and disarms the moment the operator
  // clears the form or a submit succeeds: leaving with typed input asks, leaving without does not.
  function syncLeaveGuard() {
    const hasDraft = Object.values(view.drafts).some((draft) => draft && Object.values(draft)
      .some((value) => value !== '' && value !== false));
    if (hasDraft && !view.guardArmed) {
      view.guardArmed = true;
      view.guardFn = () => ctx.confirm?.({
        title: 'Leave without submitting?',
        message: 'You have unsaved GPU form input. Leaving this page will discard it.',
        confirmLabel: 'Leave and discard',
        cancelLabel: 'Stay on this page',
        danger: true,
      });
      ctx.leaveGuard = view.guardFn;
    } else if (!hasDraft && view.guardArmed) {
      view.guardArmed = false;
      if (ctx.leaveGuard === view.guardFn) ctx.leaveGuard = null;
      view.guardFn = null;
    }
  }

  // --- kaggle section --------------------------------------------------------------------

  function paintKaggle() {
    kaggleCard.replaceChildren(h('h2', {}, 'Kaggle'));
    const status = view.laneStatus.kaggle;
    const err = view.laneStatusError.kaggle;

    if (err) {
      kaggleCard.append(hint('GET ' + laneStatusPath('kaggle') + ' failed. Everything else this card '
        + 'could say stays unknown: nothing is assumed from the failure.'));
      kaggleCard.append(errorBlock(err));
    } else if (status) {
      const accountNames = listOf(pick(status, 'accounts'))
        .map((a) => (objectOf(a) ? asString(pick(a, 'account', 'id')) : asString(a)).trim())
        .filter(Boolean);
      // One structured readout: the credential beside the endpoint it came from. Readiness is
      // the tile's chip; the card carries the credential and the lane's note, not a second copy.
      const credential = pick(status, 'credential_configured');
      const credentialWord = credential === true ? 'yes' : credential === false ? 'no' : dashes(credential);
      const note = asString(pick(status, 'notes')).trim();
      if (credentialWord !== '—' || note !== '—') {
        const rows = [];
        if (note !== '—') rows.push(['note', note]);
        if (credentialWord !== '—') rows.push(['credential', credentialWord]);
        if (rows.length) kaggleCard.append(h('div', { class: 'gpu-fact-block' },
          h('div', { class: 'gpu-inline-label' }, 'lane'), kv(rows)));
      }

      // The job contract is the lane's own list of what a run needs, quoted as it was sent.
      const contract = objectOf(pick(status, 'job_contract'));
      const entries = Object.entries(contract ?? {});
      if (entries.length) {
        kaggleCard.append(h('div', { class: 'gpu-kaggle-contract' },
          h('div', { class: 'gpu-inline-label' }, 'run contract'),
          kv(entries.map(([k, v]) => [k, dashes(v)]))));
      }

      const sources = objectOf(pick(status, 'sources'));
      if (sources) {
        const docs = Object.entries(sources)
          .map(([label, url]) => externalLink(url, label))
          .filter(Boolean);
        if (docs.length) kaggleCard.append(h('div', { class: 'gpu-lane-docs' }, ...docs));
      }

      // The submit form exists only because POST /api/gpu/lanes/kaggle/run exists. When the lane
      // says no credential is configured it still renders: the backend refuses a submit with its
      // own sentence, which this page quotes rather than pre-empts.
      paintKaggleForm(accountNames);
    } else {
      // No status body and no error: an unknown state, never a verdict.
      kaggleCard.append(h('p', { class: 'hint' }, 'No status reported. Nothing is assumed.'));
    }

    paintKaggleRuns();
  }

  function paintKaggleForm(accountNames) {
    kaggleCard.append(h('h3', {}, 'Submit a fine-tune run'));

    const errorsBox = h('div', { class: 'form-errors' });
    errorsBox.setAttribute('role', 'alert');
    errorsBox.hidden = true;

    let accountControl = null;
    if (accountNames.length === 1) {
      accountControl = h('input', { type: 'text', value: accountNames[0] });
      accountControl.setAttribute('readonly', '');
    } else if (accountNames.length > 1) {
      accountControl = h('select', {},
        ...accountNames.map((name) => h('option', { value: name }, name)));
    } else {
      accountControl = h('input', { type: 'text', placeholder: 'kaggle account name' });
    }
    fieldData(accountControl, 'account');

    // Identity on one grid row, the long fields on their own, the two optional knobs on the last:
    // the same .grid-fields rhythm the provider and key forms use, instead of one column of
    // full-width boxes with a sentence under each.
    const account = jobFieldRow('Account', accountControl, null, 'account');
    const username = jobFieldRow('Kaggle username', h('input', { type: 'text', placeholder: 'your kaggle username' }), null, 'username');
    const model = jobFieldRow('Model', h('input', { type: 'text', placeholder: 'e.g. Qwen/Qwen3-32B' }), null, 'model');
    const accelerator = jobFieldRow('Accelerator', h('input', { type: 'text', placeholder: 'e.g. NVIDIA_TESLA_T4, empty is CPU' }),
      null, 'accelerator');
    const datasets = jobFieldRow('Dataset sources', h('input', { type: 'text', placeholder: 'owner/dataset, owner/other' }),
      'At least one; an empty list is refused.', 'dataset_sources', { wide: true });
    const script = jobFieldRow('Training script', h('textarea', { rows: 4, placeholder: 'python source, uploaded verbatim' }),
      'Uploaded verbatim; mount these datasets and write checkpoints under /kaggle/working.', 'script', { wide: true });
    const deadline = jobFieldRow('Deadline (seconds)', h('input', { type: 'number', min: 1, max: String(KAGGLE_DEADLINE_CAP_SECS) }),
      'Empty means the 12 h default (43200); more is refused, never clamped.', 'deadline_secs');

    const internet = h('input', { type: 'checkbox' });
    internet.checked = true;
    fieldData(internet, 'enable_internet');
    const internetRow = h('div', { class: 'field gpu-field gpu-check-field' },
      h('label', {}, internet, ' enable internet'),
      h('p', { class: 'hint' }, 'Sent as set here.'));

    const submitBtn = button('Submit run', () => void submitKaggle(),
      { className: 'btn btn-primary', title: 'POST /api/gpu/lanes/kaggle/run' });
    const form = h('form', { class: 'gpu-kaggle-form' },
      h('div', { class: 'grid-fields' },
        account, username, model, accelerator, datasets, script),
      h('div', { class: 'gpu-knobs' }, deadline, internetRow),
      errorsBox,
      h('div', { class: 'form-actions' }, submitBtn));
    form.addEventListener('submit', (event) => {
      event?.preventDefault?.();
      void submitKaggle();
    });
    wireDraft(form, 'kaggle');
    kaggleCard.append(form);

    async function submitKaggle() {
      clearFieldErrors(form);
      const spec = kaggleSpecFromForm(form, accountNames);
      const problems = kaggleValidate(spec);
      if (problems.length) {
        applyFieldErrors(form, fieldProblems(problems));
        return;
      }
      submitBtn.disabled = true;
      try {
        const reply = objectOf(await api.post('/api/gpu/lanes/kaggle/run', spec)) ?? {};
        const runId = asString(pick(reply, 'run_id', 'runId')).trim();
        const state = asString(pick(reply, 'state')).trim();
        const slug = asString(pick(reply, 'slug')).trim();
        ctx.toast?.success?.('Submitted kaggle run ' + (runId || '(no id)') + ' — state '
          + (state || 'unknown') + (slug ? ', slug ' + slug : ''));
        await refresh(true);
        if (runId) void pollRun(runId);
        clearDraft('kaggle');
      } catch (err) {
        ctx.toast?.error?.(errorMessage(err), err);
      } finally {
        submitBtn.disabled = false;
      }
    }
  }

  function paintKaggleRuns() {
    kaggleCard.append(h('h3', {}, 'Kaggle runs'));

    if (view.runsError) {
      kaggleCard.append(hint('GET /api/gpu/lanes/kaggle/runs failed.'));
      kaggleCard.append(errorBlock(view.runsError));
      return;
    }
    if (!view.runs) {
      kaggleCard.append(hint('The runs list has not been read yet.'));
      return;
    }
    const runs = listOf(pick(view.runs, 'runs')).map(objectOf).filter(Boolean);
    if (!runs.length) {
      // An empty registry is an answer, not an error: the lane has been asked and holds nothing.
      kaggleCard.append(h('div', { class: 'gpu-blank' },
        emptyState('No kaggle runs', 'Nothing has been submitted through this conductor yet. '
          + 'The list only shows runs this process knows about.')));
      return;
    }
    kaggleCard.append(dataTable([
      { label: 'Run' },
      { label: 'State' },
      { label: 'Model' },
      { label: 'Slug' },
      { label: 'Submitted', num: true },
      { label: '' },
    ], runs.map((run) => kaggleRunRow(run)), 'tbl-kaggle-runs'));
  }

  function kaggleRunRow(run) {
    const runId = asString(pick(run, 'run_id', 'runId')).trim();
    const state = asString(pick(run, 'state')).trim();
    const model = dashes(pick(run, 'model'));
    const slug = dashes(pick(run, 'slug'));
    const submitted = pick(run, 'submitted_at', 'submittedAt');

    // The list route reports submitted_at as a string; the poll route as epoch seconds. Both
    // render — the epoch value as an age, the string verbatim.
    let submittedLabel = '—';
    let submittedTitle = '';
    const asInt = asNumber(submitted);
    if (asInt !== null) {
      submittedLabel = formatAge(asInt * 1000);
      submittedTitle = String(submitted);
    } else {
      const text = asString(submitted).trim();
      if (text) {
        submittedLabel = text;
        submittedTitle = text;
      }
    }

    const pollBtn = ghostButton('Poll', () => void pollRun(runId),
      'Read the run\u2019s state from the lane (GET /api/gpu/lanes/kaggle/run/{id})');
    const cancelBtn = ghostButton('Cancel', () => void cancelRun(runId),
      'Ask the lane to cancel this run (POST …/run/{id}/cancel; it needs a session id from a poll first)');
    if (runId) {
      pollBtn.setAttribute('aria-label', 'Poll kaggle run ' + runId);
      cancelBtn.setAttribute('aria-label', 'Cancel kaggle run ' + runId);
    }

    const row = h('tr', {},
      h('td', {}, h('span', { class: 'mono', title: runId }, truncateMiddle(runId, 10, 6))),
      h('td', {}, stateChip(state)),
      h('td', {}, h('span', {}, model)),
      h('td', {}, h('span', { class: 'mono' }, slug)),
      h('td', { class: 'num' }, h('span', { title: submittedTitle || null }, submittedLabel)),
      h('td', { class: 'actions' }, pollBtn, cancelBtn));
    if (runId) row.dataset.runId = runId;
    return row;
  }

  async function pollRun(runId) {
    const id = asString(runId).trim();
    if (!id || view.pollBusy[id]) return;
    view.pollBusy[id] = true;
    try {
      const run = objectOf(await api.get('/api/gpu/lanes/kaggle/run/' + encodeURIComponent(id))) ?? {};
      const state = asString(pick(run, 'state')).trim();
      const detail = asString(pick(run, 'detail')).trim();
      const hasSession = asString(pick(run, 'kernel_session_id')).trim() !== '';
      ctx.toast?.info?.('Kaggle run ' + id + ' is ' + (state || 'in an unknown state')
        + (detail ? ' — ' + detail : '')
        + (hasSession ? '' : ' (no session id yet; a cancel before one exists is refused)'));
      await refresh(true);
    } catch (err) {
      ctx.toast?.error?.(errorMessage(err), err);
    } finally {
      delete view.pollBusy[id];
    }
  }

  async function cancelRun(runId) {
    const id = asString(runId).trim();
    if (!id || view.pollBusy[id]) return;
    const ok = await ctx.confirm?.({
      title: 'Cancel kaggle run',
      message: 'Ask the lane to cancel run ' + id + '?',
      warnLines: ['The lane refuses a cancel before the run has a session id; poll the run once first.'],
      confirmLabel: 'Cancel run',
      danger: true,
    });
    if (!ok) return;
    view.pollBusy[id] = true;
    try {
      const reply = objectOf(await api.post('/api/gpu/lanes/kaggle/run/' + encodeURIComponent(id) + '/cancel', {})) ?? {};
      const state = asString(pick(reply, 'state')).trim();
      const cancelled = pick(reply, 'cancelled');
      ctx.toast?.success?.('Cancel answered for run ' + id + ' — state ' + (state || 'unknown')
        + (cancelled === true ? ' (cancelled)' : ''));
      await refresh(true);
    } catch (err) {
      // The 409 before the first poll arrives here as the lane's own sentence, quoted verbatim.
      ctx.toast?.error?.(errorMessage(err), err);
    } finally {
      delete view.pollBusy[id];
    }
  }

  // --- colab section -----------------------------------------------------------------------

  function paintColab() {
    colabCard.replaceChildren(h('h2', {}, 'Colab'));
    const status = view.laneStatus.colab;
    const err = view.laneStatusError.colab;

    if (err) {
      // A missing or failing backend is named for what it is, with the real error attached.
      const missing = err?.status === 404 || err?.code === 'http-404';
      if (missing) {
        colabCard.append(h('div', { class: 'gpu-blank' },
          emptyState('Backend not yet available',
            'GET /api/gpu/lanes/colab answered 404 — the conductor has no Colab lane yet. '
            + 'This card stays here so the gap is visible instead of silent.')));
      } else {
        colabCard.append(hint('GET /api/gpu/lanes/colab failed. Everything else this card could say '
          + 'stays unknown: nothing is assumed from the failure.'));
      }
      colabCard.append(errorBlock(err));
      return;
    }
    if (!status) {
      colabCard.append(h('p', { class: 'hint' }, 'No status reported. Nothing is assumed.'));
      return;
    }

    // --- oauth, billing, capabilities ------------------------------------------------------
    // The lane's fact readout: values in .kv rows. Readiness is the tile's chip; the card
    // carries the credential state and the capabilities, each beside the fact it came from.
    const oauth = objectOf(pick(status, 'oauth'));
    const oauthState = asString(pick(oauth, 'state')).trim();
    const billing = objectOf(pick(status, 'billing'));
    const laneRows = [];
    if (oauthState) laneRows.push(['oauth', chip(oauthState, oauthState === 'ready' ? 'chip-green' : 'chip-neutral')]);
    if (billing) {
      laneRows.push(['billing', h('span', { class: 'mono' }, dashes(pick(billing, 'model')) + ' · compute units remaining '
        + dashes(pick(billing, 'compute_units_remaining')))]);
    }
    const capabilities = objectOf(pick(status, 'capabilities'));
    const capRows = capabilities
      ? Object.entries(capabilities)
        .filter(([k]) => k !== 'serving')
        .map(([k, v]) => [k, v === true ? 'yes' : v === false ? 'no' : dashes(v)])
      : [];
    colabCard.append(h('div', { class: 'gpu-lane-readout' },
      h('div', { class: 'gpu-fact-block' },
        h('div', { class: 'gpu-inline-label' }, 'lane'),
        laneRows.length ? kv(laneRows) : hint('No lane facts reported.')),
      h('div', { class: 'gpu-fact-block' },
        h('div', { class: 'gpu-inline-label' }, 'capabilities'),
        capRows.length ? kv(capRows) : hint('No capabilities reported.'))));

    // --- the one caveat: no credential ------------------------------------------------------
    // The oauth help, the missing-scope line and the lane's own 401 for the two list routes all
    // say the same thing. They are quoted once here, in the panel's amber caveat treatment, and
    // the sections below say what is unlisted rather than repeating the sentence.
    const oauthHelp = asString(pick(oauth, 'help')).trim();
    const requiredScope = asString(pick(oauth, 'required_scope')).trim();
    const oauthDetail = asString(pick(oauth, 'detail')).trim();
    const listProblem = credentialProblem(view.runtimesError) ?? credentialProblem(view.sessionsError);
    const billingNote = asString(pick(billing, 'note')).trim();
    const credentialLine = listProblem
      ? errorMessage(listProblem)
      : [oauthHelp, requiredScope ? 'The credential lacks the scope the lane needs: ' + requiredScope + '.' : '',
        oauthDetail].filter(Boolean).join(' ');
    if (credentialLine || billingNote) {
      const caveat = h('div', { class: 'gpu-caveat' });
      if (credentialLine) caveat.append(h('p', { class: 'hint' }, credentialLine));
      if (billingNote) caveat.append(h('p', { class: 'hint' }, billingNote));
      colabCard.append(caveat);
    }

    // --- inference: a runtime can host a server; the lane itself cannot be routed to ---------
    //
    // The operator's use of Colab is not jobs-only: a GPU runtime can HOST an inference server
    // (vLLM/Ollama in the runtime's own environment). The session-issued URL is reachable only
    // through that session's proxy token, so Manarouter routes to it only after the operator
    // records the endpoint as a provider base_url — the same pattern as the Modal
    // "bundle -> manual deploy -> paste base_url" flow. The refusal line below is read live
    // from the serving document: nothing in this block is hardcoded from the backend's answer.
    paintColabInference();

    // --- runtimes + jobs ---------------------------------------------------------------------
    paintColabRuntimes(Boolean(listProblem));
    paintColabSessions(Boolean(listProblem));
  }

  function paintColabInference() {
    colabCard.append(h('h3', {}, 'Inference'));
    colabCard.append(h('div', { class: 'gpu-inference' },
      h('p', { class: 'hint' },
        'A Colab runtime can host an inference server — vLLM or Ollama running in the runtime\'s '
        + 'own environment — and the session\'s proxy URL is reachable only through that session. '
        + 'The lane itself cannot accept routed traffic: it creates runtimes, it does not serve '
        + 'requests behind one.'),
      servingLine(),
      h('p', { class: 'hint' },
        'To serve through the relay, record the session URL as a provider base_url — the same '
        + 'pattern as a Modal deploy bundle — at ',
        h('a', { href: '#/providers' }, 'Providers'),
        '. The relay routes to it once the endpoint is recorded; nothing here auto-routes.')));
  }

  /** The serving refusal, read live: the reason and explanation come from the backend's document. */
  function servingLine() {
    const serving = view.servingFacts;
    if (serving) {
      const reason = asString(pick(serving, 'reason')).trim();
      const explanation = asString(pick(serving, 'explanation')).trim();
      const wouldChange = asString(pick(serving, 'would_change_when')).trim();
      const supported = pick(serving, 'supported');
      if (supported === false || reason) {
        const parts = [
          'GET /api/gpu/lanes/colab/serving reports ',
          reason ? `${reason}` : 'a refusal',
          explanation ? ' — ' + explanation : '',
        ];
        if (wouldChange) parts.push(' It would change when ' + wouldChange + '.');
        return h('p', { class: 'hint' }, parts.join(''));
      }
      // The document answered and does not refuse: say what it said, in its own words.
      return h('p', { class: 'hint' },
        'GET /api/gpu/lanes/colab/serving reports serving as '
        + (supported === true ? 'supported' : dashes(supported))
        + (explanation ? ': ' + explanation : '. Nothing more is claimed.'));
    }
    if (view.servingFactsError) {
      return h('p', { class: 'hint' },
        'GET /api/gpu/lanes/colab/serving failed, so the lane\'s serving refusal stays unknown: '
        + errorMessage(view.servingFactsError));
    }
    return h('p', { class: 'hint' },
      'The serving document has not been read yet, so the lane\'s refusal stays unknown.');
  }

  function paintColabRuntimes(credentialMissing) {
    colabCard.append(h('h3', {}, 'Runtimes'));
    colabCard.append(hint('Created only by an explicit operator action, never to satisfy a job. This '
      + 'card lists what exists; create and delete stay deliberate REST calls.'));

    if (view.runtimesError) {
      if (credentialMissing && credentialProblem(view.runtimesError)) {
        // Already quoted once in the card's caveat: naming the failed route twice is noise.
        colabCard.append(h('div', { class: 'gpu-blank' },
          emptyState('Runtimes unlisted', 'GET /api/gpu/lanes/colab/runtimes needs the credential above, '
            + 'so no runtime list could be read.')));
      } else {
        colabCard.append(hint('GET /api/gpu/lanes/colab/runtimes failed.'));
        colabCard.append(errorBlock(view.runtimesError));
      }
    } else if (!view.runtimes) {
      colabCard.append(hint('The runtime list has not been read yet.'));
    } else {
      const runtimes = listOf(pick(view.runtimes, 'runtimes')).map(objectOf).filter(Boolean);
      if (!runtimes.length) {
        colabCard.append(h('div', { class: 'gpu-blank' },
          emptyState('No colab runtimes', 'The lane lists none. A runtime is created only by an '
            + 'explicit operator action; nothing here auto-creates one.')));
      } else {
        colabCard.append(dataTable([
          { label: 'Runtime' },
          { label: 'State' },
          { label: 'GPU' },
          { label: 'Connected' },
          { label: '' },
        ], runtimes.map((r) => colabRuntimeRow(r)), 'tbl-colab-runtimes'));
      }
    }
  }

  function colabRuntimeRow(runtime) {
    const id2 = asString(pick(runtime, 'id')).trim();
    const name = dashes(pick(runtime, 'name'));
    const state = asString(pick(runtime, 'state')).trim();
    const connected = pick(runtime, 'connected');
    const spec = objectOf(pick(runtime, 'spec'));
    const gpuWord = spec ? [asString(pick(spec, 'accelerator')), asString(pick(spec, 'shape'))].map((w) => w.trim()).filter(Boolean).join(' ') : '';
    const openBtn = ghostButton('Open', () => void openRuntime(id2),
      'Fetch one runtime (GET /api/gpu/lanes/colab/runtimes/{id})');
    const deleteBtn = ghostButton('Delete', () => void deleteRuntime(id2),
      'Delete the runtime (DELETE /api/gpu/lanes/colab/runtimes/{id})');
    if (id2) {
      openBtn.setAttribute('aria-label', 'Open colab runtime ' + id2);
      deleteBtn.setAttribute('aria-label', 'Delete colab runtime ' + id2);
    }
    const row = h('tr', {},
      h('td', {}, h('span', { class: 'mono', title: name }, truncateMiddle(name, 14, 6))),
      h('td', {}, chip(dashes(state), colabStateClass(state))),
      h('td', {}, gpuWord ? h('span', { class: 'mono' }, gpuWord) : dashes(null)),
      h('td', {}, connected === true ? 'yes' : connected === false ? 'no' : '—'),
      h('td', { class: 'actions' }, openBtn, deleteBtn));
    if (id2) row.dataset.runtimeId = id2;
    return row;
  }

  function paintColabSessions(credentialMissing) {
    colabCard.append(h('h3', {}, 'Colab jobs'));

    if (view.sessionsError) {
      if (credentialMissing && credentialProblem(view.sessionsError)) {
        colabCard.append(h('div', { class: 'gpu-blank' },
          emptyState('Jobs unlisted', 'GET /api/gpu/lanes/colab/sessions needs the credential above, '
            + 'so the registry could not be read.')));
      } else {
        colabCard.append(hint('GET /api/gpu/lanes/colab/sessions failed.'));
        colabCard.append(errorBlock(view.sessionsError));
      }
    } else if (!view.sessions) {
      colabCard.append(hint('The job registry has not been read yet.'));
    } else {
      const sessions = listOf(pick(view.sessions, 'sessions', 'jobs')).map(objectOf).filter(Boolean);
      if (!sessions.length) {
        colabCard.append(h('div', { class: 'gpu-blank' },
          emptyState('No colab jobs', 'Nothing has been submitted through this conductor yet. The '
            + 'registry is this process’s own state only.')));
      } else {
        colabCard.append(dataTable([
          { label: 'Job' },
          { label: 'State' },
          { label: 'Workload' },
          { label: 'Runtime' },
          { label: 'Created', num: true },
          { label: '' },
        ], sessions.map((job) => colabJobRow(job)), 'tbl-colab-jobs'));
      }
    }

    paintColabSubmit();
  }

  function colabJobRow(job) {
    const id = asString(pick(job, 'id')).trim();
    const state = asString(pick(job, 'state')).trim();
    const workload = dashes(pick(job, 'workload'));
    const runtime = dashes(pick(job, 'runtime'));
    const created = pick(job, 'created_at');
    const createdMs = asNumber(created);
    const createdLabel = createdMs !== null ? formatAge(createdMs) : dashes(created);
    const viewBtn = ghostButton('View', () => void openColabJob(id),
      'Fetch one job with its event log (GET /api/gpu/lanes/colab/sessions/{id})');
    const cancelBtn = ghostButton('Cancel', () => void cancelColabJob(id),
      'Forget the job and best-effort interrupt its kernel (DELETE /api/gpu/lanes/colab/sessions/{id})');
    if (id) {
      viewBtn.setAttribute('aria-label', 'View colab job ' + id);
      cancelBtn.setAttribute('aria-label', 'Cancel colab job ' + id);
    }
    const row = h('tr', {},
      h('td', {}, h('span', { class: 'mono', title: id }, truncateMiddle(id, 10, 6))),
      h('td', {}, chip(state === '—' ? '—' : state, colabJobStateClass(state))),
      h('td', {}, h('span', {}, workload)),
      h('td', {}, h('span', { class: 'mono', title: runtime }, truncateMiddle(runtime, 12, 4))),
      h('td', { class: 'num' }, createdLabel),
      h('td', { class: 'actions' }, viewBtn, cancelBtn));
    if (id) row.dataset.jobId = id;
    return row;
  }

  function paintColabSubmit() {
    const status = view.laneStatus.colab;
    const capabilities = objectOf(pick(status, 'capabilities'));
    const kinds = colabWorkloads(status);

    colabCard.append(h('h3', {}, 'Start a colab job'));

    // The submit form renders whenever the lane names a job workload, but only enabled when the
    // lane says a job capability exists. The runtime field stays an honest text input: the panel
    // deliberately has no runtime picker, because a job can only start on a runtime that is
    // already connected, and the lane refuses anything else with its own sentence.
    const jobCapable = capabilities ? capabilities.job_finetune === true || capabilities.job_custom === true : true;
    if (!jobCapable || !kinds.length) {
      colabCard.append(hint('The lane does not name a drivable workload yet, so the form stays inert; '
        + 'nothing is invented.'));
    }

    const errorsBox = h('div', { class: 'form-errors' });
    errorsBox.setAttribute('role', 'alert');
    errorsBox.hidden = true;

    const workloadSel = h('select', {},
      ...kinds.map((kind) => h('option', { value: kind }, kind)));
    if (!kinds.length) {
      workloadSel.disabled = true;
      workloadSel.append(h('option', { value: '' }, 'workloads unknown'));
    }
    fieldData(workloadSel, 'workload');
    const runtimeIn = h('input', { type: 'text', placeholder: 'runtimes/… (a connected runtime id)' });
    fieldData(runtimeIn, 'runtime');
    const runtimeRow = jobFieldRow('Runtime', runtimeIn,
      'An already-connected Google runtime name; anything else is refused.', 'runtime', { wide: true });
    const finetuneId = jobFieldRow('Fine-tune id', h('input', { type: 'text' }), null, 'finetune_id');
    const script = jobFieldRow('Script', h('textarea', { rows: 5, placeholder: 'python source (custom workload only)' }),
      'Required for custom; finetune takes its script from the recipe id.', 'script', { wide: true });
    const outputs = jobFieldRow('Output paths', h('input', { type: 'text', placeholder: 'comma-separated, relative to the runtime home' }),
      'At most 32, relative to the runtime home.', 'output_paths');
    const labelIn = h('input', { type: 'text', placeholder: 'a display name for the registry' });
    fieldData(labelIn, 'label');
    const labelRow = jobFieldRow('Label', labelIn, null, 'label');

    const submitBtn = button('Start job', () => void submitColab(),
      { className: 'btn btn-primary', title: 'POST /api/gpu/lanes/colab/sessions' });
    const form = h('form', { class: 'gpu-colab-form' },
      h('div', { class: 'grid-fields' },
        jobFieldRow('Workload', workloadSel, null, 'workload'),
        finetuneId, labelRow, outputs, runtimeRow, script),
      errorsBox,
      h('div', { class: 'form-actions' }, submitBtn));
    form.addEventListener('submit', (event) => {
      event?.preventDefault?.();
      void submitColab();
    });
    if (!jobCapable || !kinds.length) {
      submitBtn.disabled = true;
      submitBtn.setAttribute('disabled', '');
    }
    wireDraft(form, 'colab');
    colabCard.append(form);

    async function submitColab() {
      if (!jobCapable || !kinds.length) return;
      clearFieldErrors(form);
      const request = colabRequestFromForm(form);
      const problems = colabValidate(request);
      if (problems.length) {
        applyFieldErrors(form, fieldProblems(problems));
        return;
      }
      submitBtn.disabled = true;
      try {
        const reply = objectOf(await api.post('/api/gpu/lanes/colab/sessions', request)) ?? {};
        const jobId = asString(pick(reply, 'id')).trim();
        const state = asString(pick(reply, 'state')).trim();
        ctx.toast?.success?.('Started colab job ' + (jobId || '(no id)') + ' — state ' + (state || 'unknown'));
        await refresh(true);
        if (jobId) void pollColabJob(jobId);
        clearDraft('colab');
      } catch (err) {
        ctx.toast?.error?.(errorMessage(err), err);
      } finally {
        submitBtn.disabled = false;
      }
    }
  }

  async function openRuntime(runtimeId) {
    const id = asString(runtimeId).trim();
    if (!id) return;
    try {
      const runtime = objectOf(await api.get('/api/gpu/lanes/colab/runtimes/' + encodeURIComponent(id))) ?? {};
      const state = asString(pick(runtime, 'state')).trim();
      const connected = pick(runtime, 'connected');
      ctx.toast?.info?.('Runtime ' + id + ' is ' + (state || 'in an unknown state')
        + (connected === true ? ', connected' : connected === false ? ', not connected' : ''));
      await refresh(true);
    } catch (err) {
      ctx.toast?.error?.(errorMessage(err), err);
    }
  }

  async function deleteRuntime(runtimeId) {
    const id = asString(runtimeId).trim();
    if (!id) return;
    const ok = await ctx.confirm?.({
      title: 'Delete colab runtime',
      message: 'Delete runtime ' + id + '?',
      warnLines: ['A runtime bills Colab compute units while it exists; deleting stops that. This lane never auto-creates one.'],
      confirmLabel: 'Delete runtime',
      danger: true,
    });
    if (!ok) return;
    try {
      await api.del('/api/gpu/lanes/colab/runtimes/' + encodeURIComponent(id));
      ctx.toast?.success?.('Runtime ' + id + ' deleted.');
      await refresh(true);
    } catch (err) {
      ctx.toast?.error?.(errorMessage(err), err);
    }
  }

  async function openColabJob(jobId) {
    const id = asString(jobId).trim();
    if (!id) return;
    try {
      const job = objectOf(await api.get('/api/gpu/lanes/colab/sessions/' + encodeURIComponent(id))) ?? {};
      const state = asString(pick(job, 'state')).trim();
      const error = asString(pick(job, 'error')).trim();
      ctx.toast?.info?.('Colab job ' + id + ' is ' + (state || 'in an unknown state')
        + (error ? ' — ' + error : ''));
      await refresh(true);
    } catch (err) {
      ctx.toast?.error?.(errorMessage(err), err);
    }
  }

  async function cancelColabJob(jobId) {
    const id = asString(jobId).trim();
    if (!id || view.pollBusy['colab:' + id]) return;
    const ok = await ctx.confirm?.({
      title: 'Cancel colab job',
      message: 'Forget job ' + id + '?',
      warnLines: ['This deletes the registry record and best-effort interrupts the kernel; outputs already fetched stay.'],
      confirmLabel: 'Cancel job',
      danger: true,
    });
    if (!ok) return;
    view.pollBusy['colab:' + id] = true;
    try {
      await api.del('/api/gpu/lanes/colab/sessions/' + encodeURIComponent(id));
      ctx.toast?.success?.('Colab job ' + id + ' cancelled.');
      await refresh(true);
    } catch (err) {
      ctx.toast?.error?.(errorMessage(err), err);
    } finally {
      delete view.pollBusy['colab:' + id];
    }
  }

  async function pollColabJob(jobId) {
    const id = asString(jobId).trim();
    if (!id || view.pollBusy['colab:' + id]) return;
    view.pollBusy['colab:' + id] = true;
    try {
      const job = objectOf(await api.get('/api/gpu/lanes/colab/sessions/' + encodeURIComponent(id))) ?? {};
      const state = asString(pick(job, 'state')).trim();
      const error = asString(pick(job, 'error')).trim();
      ctx.toast?.info?.('Colab job ' + id + ' is ' + (state || 'in an unknown state')
        + (error ? ' — ' + error : ''));
      await refresh(true);
    } catch (err) {
      ctx.toast?.error?.(errorMessage(err), err);
    } finally {
      delete view.pollBusy['colab:' + id];
    }
  }

  /**
   * Preview a launch plan: POST /api/gpu/launch-plan with { schedule } and render the answer.
   * This is a PREVIEW ONLY — it does not start any deployment.
   */
  async function planLaunch() {
    if (view.planBusy) return;
    const select = planBox.querySelector('select');
    const schedule = select ? asString(select.value).trim() : 'sequential';
    if (!schedule) return;
    view.planBusy = true;
    view.planResult = null;
    paintPlan();
    try {
      const result = await api.post('/api/gpu/launch-plan', { schedule });
      view.planResult = objectOf(result) ?? result;
    } catch (err) {
      // Show the error in the plan box
      view.planResult = { error: err };
    } finally {
      view.planBusy = false;
      paintPlan();
    }
  }

  /**
   * Render the launch-plan preview result.
   *
   * Response shape (from gpu_api.rs launch_plan_body):
   *   schedule (string), max_live (number), waves [{cards, deployments:[indices]}],
   *   problems [{field, message}], malformed [{provider, message}], deployments[{index,provider,repo,gpu,gpu_count,account}]
   */
  function paintPlan() {
    const controls = planBox.querySelector('.gpu-plan-controls');
    if (controls) {
      const btn = controls.querySelector('button');
      if (btn) {
        btn.disabled = view.planBusy;
        btn.textContent = view.planBusy ? 'Planning…' : 'Plan launch';
      }
    }

    if (!view.planResult) return;

    // Clear previous result (keep controls)
    const existingResult = planBox.querySelector('.gpu-plan-result');
    if (existingResult) existingResult.remove();

    const box = h('div', { class: 'gpu-plan-result' });

    // Error case
    if (view.planResult.error) {
      box.append(h('p', { class: 'hint' }, 'The plan request could not be completed.'));
      box.append(errorBlock(view.planResult.error));
      planBox.append(box);
      return;
    }

    const plan = objectOf(view.planResult) ?? {};
    const schedule = asString(pick(plan, 'schedule')).trim();
    const maxLive = asNumber(pick(plan, 'max_live'));
    const note = asString(pick(plan, 'note')).trim();
    const waves = listOf(pick(plan, 'waves')).map(objectOf).filter(Boolean);
    const problems = listOf(pick(plan, 'problems')).map(objectOf).filter(Boolean);
    const malformed = listOf(pick(plan, 'malformed')).map(objectOf).filter(Boolean);
    const deployments = listOf(pick(plan, 'deployments')).map(objectOf).filter(Boolean);

    // Build a map: index → deployment
    const depMap = new Map();
    for (const d of deployments) {
      const idx = asNumber(pick(d, 'index'));
      if (idx !== null) depMap.set(idx, d);
    }

    // Summary line: schedule, max_live, note
    const summaryParts = [];
    if (schedule) summaryParts.push(`schedule: ${schedule}`);
    if (maxLive !== null) summaryParts.push(`max live: ${maxLive}`);
    if (note) summaryParts.push(note);
    if (summaryParts.length) {
      box.append(h('p', { class: 'hint' }, summaryParts.join(' · ')));
    }

    // Malformed deployments
    if (malformed.length) {
      const parts = [];
      for (const m of malformed) {
        const provider = asString(pick(m, 'provider')).trim();
        const msg = asString(pick(m, 'message')).trim();
        parts.push(h('p', { class: 'hint' }, `Deployment "${provider}": ${msg}`));
      }
      box.append(h('div', { class: 'gpu-plan-malformed' }, ...parts));
    }

    // Problems as amber warnings: "field: message"
    if (problems.length) {
      for (const p of problems) {
        const field = asString(pick(p, 'field')).trim();
        const message = asString(pick(p, 'message', 'reason', 'text')).trim();
        box.append(h('p', { class: 'hint gpu-plan-result-line' }, field ? `${field}: ${message}` : message));
      }
    }

    // Waves table
    if (waves.length === 0 && problems.length === 0 && !malformed.length) {
      box.append(h('p', { class: 'hint' }, 'No deployments are configured to launch.'));
    } else if (waves.length === 0 && !malformed.length) {
      // Problems exist but no waves — that's valid, no deployments planned
      // (already shown problems above)
    } else {
      const waveRows = waves.map((wave) => {
        const cardCount = asNumber(pick(wave, 'cards'));
        const depIndices = listOf(pick(wave, 'deployments'));
        const depNames = [];
        for (const rawIdx of depIndices) {
          const idx = asNumber(rawIdx);
          const dep = idx !== null ? depMap.get(idx) : null;
          if (dep) {
            const provider = asString(pick(dep, 'provider')).trim();
            const repo = asString(pick(dep, 'repo')).trim();
            const gpu = asString(pick(dep, 'gpu')).trim();
            const gpuCount = asNumber(pick(dep, 'gpu_count'));
            const account = asString(pick(dep, 'account')).trim();
            const name = [provider, repo, gpu].filter(Boolean).join(' / ');
            depNames.push(name || `index ${idx}`);
          } else {
            depNames.push(`index ${rawIdx}`);
          }
        }
        return h('tr', {},
          h('td', { class: 'num' }, asString(cardCount === null ? cardCount : cardCount)),
          h('td', {}, h('span', { class: 'mono' }, depNames.join(', '))));
      });
      box.append(h('h4', {}, 'Launch waves'));
      box.append(dataTable(
        [{ label: 'Cards', num: true }, { label: 'Deployments' }],
        waveRows));
    }

    planBox.append(box);
  }

  function paintPlans() {
    plansBox.replaceChildren();
    if (view.catalogError) {
      plansBox.append(section('Plan limits', failedEndpoint('GET /api/gpu/catalog', view.catalogError)));
      return;
    }
    const platforms = platformList();
    if (!platforms.length) {
      plansBox.append(section('Plan limits',
        emptyState('No platform catalogue to read.',
          'GET /api/gpu/catalog returned no platforms, so there is nothing to say about plan limits. '
          + 'The panel will not invent a price or a concurrency number.')));
      return;
    }
    const cards = [];
    for (const platform of platforms) {
      const { limits, maxConcurrent } = planLimitsFor(asString(pick(platform, 'id')));
      const platformLabel = dashes(pick(platform, 'label') || pick(platform, 'id'));
      const body = [];
      body.push(h('p', { class: 'hint gpu-plan-note' },
        `The plan boundary that matters is concurrency and included credits, not which cards exist. `
        + `Every number below is quoted from the platform's own documentation, with its source next to it.`));
      const ceiling = maxConcurrent ? asNumber(pick(maxConcurrent, 'free')) : null;
      if (!limits.length) {
        // No plan rows: the free-plan ceiling is the only documented constraint left to quote.
        if (ceiling !== null) {
          const src = asString(pick(maxConcurrent, 'source')).trim();
          body.push(h('p', { class: 'gpu-ceiling' },
            'Free-plan container concurrency: ',
            h('strong', { class: 'num' }, String(ceiling)),
            h('span', { class: 'hint' }, src ? ` · source: ${src}` : '')));
        }
        body.push(emptyState('No documented plan limits for this platform.',
          'The catalogue reported the platform without plan_limits, so the plan table is left out '
          + 'rather than filled with guesses.'));
      } else {
        const rows = limits.map((limit) => {
          const seats = asNumber(pick(limit, 'seats'));
          const concurrency = asNumber(pick(limit, 'gpu_concurrency'));
          const perMonth = asNumber(pick(limit, 'usd_per_month'));
          const credits = asNumber(pick(limit, 'included_credits_usd'));
          return h('tr', {},
            h('td', {}, h('span', { class: 'mono' }, dashes(pick(limit, 'label') || pick(limit, 'id')))),
            h('td', { class: 'num' }, perMonth === null ? '—' : `${usd(perMonth)}/mo`),
            h('td', { class: 'num' }, credits === null ? '—' : usd(credits)),
            h('td', { class: 'num' }, concurrency === null ? '—' : `${concurrency} GPU${concurrency === 1 ? '' : 's'}`),
            h('td', { class: 'num' }, seats === null ? '—' : String(seats)),
            h('td', {}, provenanceCell(limit)));
        });
        body.push(dataTable([
          { label: 'Plan' },
          { label: '$/month', num: true },
          { label: 'Included credits', num: true },
          { label: 'GPU concurrency', num: true },
          { label: 'Seats', num: true },
          { label: 'Source' },
        ], rows));
      }
      cards.push(section(`Plan limits — ${platformLabel}`, ...body));
    }
    plansBox.append(...cards);
  }

  // -- the numbers -------------------------------------------------------------

  // The conductor reports one instance-wide total and no per-account column. The accounts are
  // separate, so the figure is the sum of them, stated once rather than pretending to be a shared
  // ledger.
  function paintNumbers() {
    if (view.rentalsError) {
      countEl.textContent = '—';
      usageEl.textContent = '';
      return;
    }
    const deployments = listOf(pick(view.rentals, 'deployments')).map(normaliseDeployment);
    const accounts = listOf(pick(view.rentals, 'accounts')).map(normaliseAccount);
    const usage = objectOf(pick(view.rentals, 'usage')) ?? {};
    const usageError = asString(pick(usage, 'error')).trim();
    const requests = asNumber(pick(usage, 'gpu_requests', 'requests'));
    const seconds = asNumber(pick(usage, 'gpu_seconds'));
    const cost = asNumber(pick(usage, 'cost_usd', 'cost'));
    const gpus = platformList().flatMap((p) => listOf(pick(p, 'gpus')));
    const count = (n, one, many) => `${n} ${n === 1 ? one : many}`;

    // The card count belongs to the catalogue, which prints it on its own head; repeating it here
    // made the toolbar count a sentence nobody reads twice.
    countEl.textContent = `${count(accounts.length, 'account', 'accounts')} · `
      + `${count(deployments.length, 'rental', 'rentals')}`;

    const requestsPart = requests === null
      ? null
      : `across ${count(requests, 'request', 'requests')}`;
    usageEl.textContent = `Instance usage ${cost === null ? '—' : usd(cost)}`
      + (requestsPart ? ` ${requestsPart}` : '')
      + ` · GPU time ${seconds === null ? '—' : formatUptime(seconds)}`;
    usageEl.title = usageError
      || 'One total for this instance: the sum of every rental\'s own account, not a shared ledger.';
  }

  // -- rental accounts ---------------------------------------------------------

  function paintAccounts() {
    accountsBox.replaceChildren();
    const card = h('section', { class: 'card gpu-section' },
      cardHead('Rental accounts', h('div', { class: 'gpu-head-extras' },
        usageEl,
        ghostButton('Add Modal account', () => openAccountDialog(view, ctx),
          'Record an account and its credential; the deployment window names it by id'))));
    if (view.rentalsError) {
      card.append(failedEndpoint('GET /api/gpu/rentals', view.rentalsError));
      accountsBox.append(card);
      return;
    }
    const accounts = listOf(pick(view.rentals, 'accounts')).map(normaliseAccount);
    card.append(hint(
      'An account is one platform credential under one vault id. An account can host several '
      + 'rentals — the same credential, the same vault entry and the same billing account pay for '
      + 'each — and a rental always names the one account it bills through. A HuggingFace token is '
      + 'not part of an account: it is its own record, named only by the rentals whose repository is '
      + 'gated, so one token can serve every account. The secret is never rendered, only a '
      + 'fingerprint, which is what tells two keys apart.'));
    if (!accounts.length) {
      card.append(emptyState('No rental accounts yet.',
        'A rental account is a platform credential (Modal: a token id and its secret) plus the Modal '
        + 'workspace its apps deploy into. Record it once, then point as many rentals at it as you '
        + 'like: the credential is shared by reference, never copied into a rental.'));
      accountsBox.append(card);
      return;
    }
    // The conductor reports usage as one instance-wide total with no per-account filter. Four
    // columns of em dashes are noise, so they appear only when an account actually carries a
    // number; otherwise one line says where the total lives.
    const perAccount = accounts.some((a) => a.gpuRequests !== null || a.gpuSeconds !== null
      || a.costUsd !== null);
    const rows = accounts.map((account) => {
      const plan = planLimitsFor(account.platform);
      const planLimit = plan.limits.find((l) => asString(pick(l, 'id')) === account.plan);
      // An account records `free | paid | unknown`, which is a billing classification, not a plan
      // tier id. A tier row is matched only when the ids happen to agree; otherwise the honest note
      // is that no tier was recorded, not that the catalogue failed to report one.
      const planNote = planLimit
        ? `${asNumber(pick(planLimit, 'gpu_concurrency')) ?? '—'} GPU concurrency · source: ${dashes(pick(planLimit, 'source'))}`
        : plan.limits.length
          ? 'plan tier not recorded; see Platform details'
          : 'plan limits not reported for this platform';
      const credential = [];
      if (account.fingerprint) {
        credential.push(h('span', { class: 'mono', title: 'Credential fingerprint (never the value)' },
          truncateMiddle(account.fingerprint, 10, 6)));
      } else if (account.hasCredential === true) {
        credential.push(h('span', { class: 'hint' }, 'credential stored'));
      } else if (account.tokenRef) {
        credential.push(h('span', { class: 'mono' }, account.tokenRef));
      } else {
        credential.push(h('span', { class: 'hint' }, 'no credential fingerprint reported'));
      }
      const editBtn = h('button', {
        class: 'btn btn-sm btn-ghost', type: 'button',
        'aria-label': `Edit rental account ${account.id}`,
        title: 'Edit account',
      }, 'Edit');
      editBtn.addEventListener('click', () => { void editAccountDialog(view, ctx, account); });
      const deleteBtn = h('button', {
        class: 'btn btn-sm btn-ghost btn-quiet-danger', type: 'button',
        'aria-label': `Delete rental account ${account.id}`,
        title: 'Delete account',
      }, 'Delete');
      deleteBtn.addEventListener('click', () => { void deleteAccountFlow(view, ctx, account); });
      // The shortcut that saves a scroll: open the deploy window with this account already chosen.
      // It is the same window the toolbar opens, only one pick further along, so nothing about the
      // flow is duplicated here.
      const deployBtn = h('button', {
        class: 'btn btn-sm btn-ghost', type: 'button',
        'aria-label': `New deployment on account ${account.id}`,
        title: 'Open the deploy window with this account already chosen',
      }, 'New deployment');
      deployBtn.addEventListener('click', () => { void openDeployDialog(view, ctx, account.id); });
      const cells = [
        h('td', {},
          h('div', {}, account.label),
          account.id && account.id !== account.label ? h('span', { class: 'hint mono' }, account.id) : null),
        h('td', {}, mono(account.platform)),
        h('td', {}, h('span', {}, dashes(account.plan)), h('span', { class: 'hint', title: planNote }, ` · ${planNote}`)),
        h('td', {}, mono(account.workspace)),
        h('td', {}, ...credential),
        h('td', { class: 'num' },
          account.maxContainers === null ? '—' : String(account.maxContainers)),
        h('td', { class: 'actions' }, editBtn, deleteBtn, deployBtn),
      ];
      if (perAccount) {
        cells.push(
          h('td', { class: 'num' }, account.gpuRequests === null ? '—' : String(account.gpuRequests)),
          h('td', { class: 'num' }, account.gpuSeconds === null ? '—' : formatUptime(account.gpuSeconds)),
          h('td', { class: 'num' }, account.costUsd === null ? '—' : usd(account.costUsd)));
      }
      return h('tr', {}, ...cells);
    });
    card.append(dataTable([
      { label: 'Account' },
      { label: 'Platform' },
      { label: 'Plan' },
      { label: 'Workspace' },
      { label: 'Credential' },
      { label: 'Container ceiling', num: true },
      { label: '' },
      ...(perAccount ? [
        { label: 'GPU requests', num: true },
        { label: 'GPU time', num: true },
        { label: 'Cost', num: true },
      ] : []),
    ], rows));
    if (!perAccount) {
      card.append(hint('Usage is reported as one instance-wide total: the sum of each rental\'s own '
        + 'account. The accounts are separate; only the reading beside the title above adds them up.'));
    }
    accountsBox.append(card);
  }

  // -- deployments -------------------------------------------------------------

  function selectedDeployment(deployments) {
    if (!deployments.length) return null;
    const found = deployments.find((d) => d.providerId === view.selectedDeploymentId);
    if (found) return found;
    view.selectedDeploymentId = deployments[0].providerId;
    return deployments[0];
  }

  // The three lifecycle verbs, one row each. `Deploy now` runs the recorded bundle again; `Stop`
  // releases the card (and its billing) by terminating every container; `Restart` rolls containers
  // from the same deployed app version. Busy is tracked per deployment so a second press is
  // refused while one runs, and the answer is parked on the view keyed by provider so the
  // repaint after refresh renders it under the row that produced it.
  function lifecycleButtons(view, ctx, dep) {
    const busy = Boolean(view.lifecycleBusy[dep.providerId]);
    const mk = (label, action, title, danger) => {
      const el = h('button', {
        class: `btn btn-sm btn-ghost${danger ? ' btn-quiet-danger' : ''}`,
        type: 'button',
        'aria-label': `${label} deployment ${dep.providerId}`,
        title: busy ? `${title} — an action for this deployment is already running` : title,
        onclick: (ev) => {
          ev.stopPropagation();
          void lifecycleFlow(view, ctx, dep, action, label);
        },
      }, label);
      el.disabled = Boolean(busy);
      if (busy) el.setAttribute('disabled', '');
      return el;
    };
    return [
      mk('Deploy now', 'deploy-deployment', 'Deploy the recorded bundle now'),
      mk('Stop', 'stop-deployment', 'Terminate every container and release the card', true),
      mk('Restart', 'restart-deployment', 'Roll new containers from the same deployed app version'),
    ];
  }

  // The Modal card's record list. Modal has no lane status route (its 404 is named in the lane
  // tile), and it owns no job-submission route: the only write is /api/gpu/apply, which records a
  // deployment, and the full flow lives behind the deploy window on this same page. The card
  // summarises what is already recorded — the records table, the bundle and its honesty line,
  // and the launch preview — and invents no submit/cancel verbs.
  function paintModalRecords() {
    modalRecordsBox.replaceChildren();
    if (view.laneStatusError.modal && !(view.laneStatusError.modal?.status === 404
      || view.laneStatusError.modal?.code === 'http-404')) {
      modalRecordsBox.append(errorBlock(view.laneStatusError.modal));
    }
    if (view.rentalsError) {
      modalRecordsBox.append(failedEndpoint('GET /api/gpu/rentals', view.rentalsError));
      return;
    }
    const deployments = listOf(pick(view.rentals, 'deployments')).map(normaliseDeployment);
    if (!deployments.length) {
      modalRecordsBox.append(emptyState('No GPU rentals yet.',
        'A rental is a GPU on a host, configured as a provider so the relay can route to it. Pick '
        + 'the platform, the account, the model and the card, and the panel writes the app file '
        + 'and the command that deploys it.'));
      return;
    }
    const problemText = (entry) => {
      const field = asString(pick(entry, 'field', 'gpu')).trim();
      const message = asString(pick(entry, 'message', 'reason')).trim() || 'problem not described';
      return field ? `${field}: ${message}` : message;
    };
    const rows = deployments.map((dep) => {
      const sizing = dep.sizing ?? {};
      const confidence = asString(pick(sizing, 'confidence')).toLowerCase();
      const sessions = asNumber(pick(sizing, 'simultaneous_sessions_at_max_len'));
      const poolTokens = asNumber(pick(sizing, 'kv_pool_tokens'));
      const isSelected = dep.providerId === view.selectedDeploymentId;
      const row = h('tr', {
        class: `row-click${isSelected ? ' row-selected' : ''}`,
        tabindex: '0',
        'data-deployment-id': dep.providerId,
        title: 'Show this deployment\'s bundle',
        onclick: () => select(dep.providerId),
        onkeydown: (ev) => {
          if (ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); select(dep.providerId); }
        },
      },
      h('td', {}, h('span', { class: 'mono' }, dashes(dep.providerId))),
      h('td', {}, (() => {
        const accts = Array.isArray(dep.accounts) && dep.accounts.length ? dep.accounts : [{ id: dep.accountId, enabled: true }];
        return h('div', { class: 'gpu-dep-accounts' },
          ...accts.map((entry) => {
            const chip = h('button', {
              type: 'button',
              class: 'gpu-dep-account' + (entry.enabled ? ' is-on' : ' is-off'),
              title: `${entry.id} — ${entry.enabled ? 'enabled for this model (click to disable)' : 'disabled for this model (click to enable)'}`,
              'aria-label': `${entry.enabled ? 'Disable' : 'Enable'} account ${entry.id} for this deployment`,
              onclick: (ev) => {
                ev.stopPropagation();
                void toggleDeploymentAccount(view, ctx, dep, entry.id);
              },
            }, h('span', { class: 'mono' }, entry.id), h('span', { class: 'gpu-dep-account-state' }, entry.enabled ? 'on' : 'off'));
            return chip;
          }));
      })()),
      h('td', {}, h('span', { class: 'mono' }, dashes(dep.repo)),
        dep.maxModelLen === null ? null : h('span', { class: 'hint' }, ` · ${formatCompact(dep.maxModelLen)} ctx`)),
      h('td', {},
        h('span', { class: 'mono' }, dashes(dep.gpu)),
        dep.gpuCount && dep.gpuCount !== 1 ? h('span', { class: 'hint' }, ` ×${dep.gpuCount}`) : null),
      h('td', {}, chip(dashes(dep.mode), 'chip-neutral'),
        dep.mode === 'batch' ? modeFillHint(dep.batch) : null),
      h('td', {}, mono(dep.weightQuant)),
      h('td', {}, mono(dep.kvCacheDtype)),
      h('td', { class: 'num', title: 'Derived from the sizing estimate; the vLLM startup line is authoritative' },
        sessions === null ? '—' : `~${sessions}`,
        dep.maxNumSeqs === null ? null : h('span', { class: 'hint' }, ` of ${dep.maxNumSeqs}`)),
      h('td', { class: 'num' },
        poolTokens === null
          ? (confidence === 'unavailable' ? h('span', { class: 'hint' }, 'unavailable') : '—')
          : h('span', { class: 'mono' }, formatCompact(poolTokens))),
      h('td', {},
        dep.enabled === false
          ? chip('disabled', 'chip-neutral', 'Switched off on purpose: not a failure')
          : dep.enabled === true
            ? chip('enabled', 'chip-green', 'This provider is routable')
            : chip('state not reported', 'chip-neutral')),
      h('td', {}, (() => {
        const entries = [...dep.problems, ...dep.hardwareProblems];
        if (!entries.length) return h('span', { class: 'hint' }, 'none');
        const title = entries.map(problemText).join(' · ');
        return chip(entries.length === 1 ? '1 problem' : `${entries.length} problems`, 'chip-red', title);
      })()),
      h('td', { class: 'actions' },
        ...lifecycleButtons(view, ctx, dep),
        h('button', {
          class: 'btn btn-sm btn-ghost', type: 'button',
          'aria-label': `Edit deployment ${dep.providerId}`,
          title: 'Edit deployment',
          onclick: (ev) => { ev.stopPropagation(); void editDeploymentDialog(view, ctx, dep); },
        }, 'Edit'),
        h('button', {
          class: 'btn btn-sm btn-ghost btn-quiet-danger', type: 'button',
          'aria-label': `Delete deployment ${dep.providerId}`,
          title: 'Delete deployment',
          onclick: (ev) => { ev.stopPropagation(); void deleteDeploymentFlow(view, ctx, dep); },
        }, 'Delete')));

      // The answer of the last lifecycle action on this row, if one ran since the last paint: what
      // the conductor printed per account, right where the buttons that produced it are.
      const outcome = view.deploymentOutcomes?.[dep.providerId];
      if (outcome) {
        row.append(h('td', { class: 'lifecycle-outcome', colSpan: row.children.length },
          outcomeBlock(outcome)));
      }
      return row;
    });
    modalRecordsBox.append(hint('One row per rental: one model on its own card, with its own mode and sizing. '
      + 'The card belongs to that row, never to the page. Select a row to see the app file and the '
      + 'command that deploys it; changing a card means a new deployment record, not a page-wide setting.'));
    modalRecordsBox.append(dataTable([
      { label: 'Provider' },
      { label: 'Account' },
      { label: 'Model' },
      { label: 'Card' },
      { label: 'Mode' },
      { label: 'Quant' },
      { label: 'KV dtype' },
      { label: 'Sessions', num: true },
      { label: 'KV pool', num: true },
      { label: 'State' },
      { label: 'Problems' },
      { label: '' },
    ], rows));
    const recordErrors = listOf(pick(view.rentals, 'errors'))
      .map((entry) => (typeof entry === 'string' ? entry.trim() : messageOf(entry)))
      .filter((entry) => entry && entry !== '—');
    if (recordErrors.length) {
      modalRecordsBox.append(h('div', { class: 'gpu-failed gpu-record-errors' },
        h('h3', {}, 'Deployment records that could not be read'),
        h('ul', {}, ...recordErrors.map((entry) => h('li', {}, entry)))));
    }
    modalRecordsBox.append(hint('Sessions and KV pool are estimates, marked with ~. The vLLM startup line '
      + '("GPU KV cache size: N tokens") is authoritative; these are the defaults written into the '
      + 'provider and can be overridden.'));

    // Plan-launch preview control (PREVIEW ONLY: does not start anything)
    const planControls = h('div', { class: 'gpu-plan-controls' });
    const planSchedule = h('select', {
      class: 'input',
      'aria-label': 'Launch schedule mode',
      onchange: () => { paintPlan(); },
    });
    for (const opt of ['sequential', 'batched:2', 'batched:4', 'batched:8']) {
      planSchedule.append(h('option', { value: opt }, opt));
    }
    planSchedule.value = 'sequential';
    const planBtn = h('button', {
      class: 'btn btn-primary',
      type: 'button',
      disabled: view.planBusy,
      title: 'Preview: shows how the deployments would be ordered into waves; does not start anything.',
      onclick: () => planLaunch(),
    }, view.planBusy ? 'Planning…' : 'Plan launch');
    planControls.append(planSchedule, h('span', { class: 'spacer' }), planBtn);
    planBox.replaceChildren(h('p', { class: 'hint' },
      'Preview only: shows how the configured deployments would be ordered into launch waves. '
      + 'Does not start any deployment.'));
    planBox.append(planControls);
  }

  function select(providerId) {
    view.selectedDeploymentId = providerId;
    paintModalRecords();
    paintBundle();
  }

  /** The toolbar's job counts: one line, the same numbers the lane tiles quote. */
  function paintJobStats() {
    const n = (v) => (v == null ? '—' : String(v));
    const runCount = view.runs ? listOf(pick(view.runs, 'runs')).length : null;
    const jobCount = view.sessions ? listOf(pick(view.sessions, 'sessions', 'jobs')).length : null;
    const deployCount = view.rentals ? listOf(pick(view.rentals, 'deployments')).length : null;
    jobStatsEl.replaceChildren(
      h('span', { class: 'hint mono gpu-job-stat' }, 'kaggle runs ' + n(runCount)),
      h('span', { class: 'hint mono gpu-job-stat' }, 'colab jobs ' + n(jobCount)),
      h('span', { class: 'hint mono gpu-job-stat' }, 'modal deployments ' + n(deployCount)));
  }

  function paintBundle() {
    bundleBox.replaceChildren();
    if (view.rentalsError || view.catalogError) return;
    const deployments = listOf(pick(view.rentals, 'deployments')).map(normaliseDeployment);
    const dep = selectedDeployment(deployments);
    const platform = dep ? platformById(platformIdOfAccount(dep.accountId)) : currentPlatform();
    const fallbackPlatform = platform ?? currentPlatform();
    const title = dep ? `Deployment bundle — ${dep.providerId}` : 'Deployment bundle';
    if (!dep) {
      bundleBox.append(section(title,
        bundlePanel(
          { filename: 'modal_app.py', command: asString(pick(objectOf(pick(fallbackPlatform, 'deployment')) ?? {}, 'cli')).trim() },
          fallbackPlatform,
          { emptyNote: 'No deployment yet, so there is no generated app file to show. The setup flow '
            + 'writes one at the review step, and the command below is what deploys it.' })));
      return;
    }
    const bundle = {
      filename: dep.bundleFilename || 'modal_app.py',
      text: typeof dep.bundle === 'string' ? dep.bundle : asString(pick(objectOf(dep.bundle) ?? {}, 'text')),
      command: dep.command || asString(pick(objectOf(dep.bundle) ?? {}, 'command')),
      notes: listOf(pick(objectOf(dep.bundle) ?? {}, 'notes')),
    };
    bundleBox.append(section(title,
      bundlePanel(bundle, fallbackPlatform, {
        emptyNote: 'The deployment record does not carry its generated app text, so the panel shows '
          + 'the command only rather than reconstructing a file it cannot see. Re-run the setup flow '
          + 'to regenerate the bundle.',
      })));
  }

  function platformIdOfAccount(accountId) {
    const accounts = listOf(pick(view.rentals, 'accounts')).map(normaliseAccount);
    const found = accounts.find((a) => a.id === accountId);
    return found ? found.platform : null;
  }

  // -- catalogue ---------------------------------------------------------------

  function paintCatalog() {
    catalogBox.replaceChildren();
    const cardCount = h('span', { class: 'hint' });
    const card = h('section', { class: 'card gpu-section' },
      cardHead('GPU catalogue', cardCount));
    if (view.catalogError) {
      card.append(failedEndpoint('GET /api/gpu/catalog', view.catalogError));
      catalogBox.append(card);
      return;
    }
    const platforms = platformList();
    if (!platforms.length) {
      card.append(emptyState('No GPU catalogue yet.',
        'GET /api/gpu/catalog reported no platforms, so there are no cards, prices or free-plan '
        + 'facts to show. The panel leaves the table out rather than inventing a card.'));
      catalogBox.append(card);
      return;
    }
    const platform = currentPlatform();
    const select = h('select', {
      class: 'input',
      'data-field': 'platform',
      'aria-label': 'GPU platform',
      onchange: (ev) => { view.platformId = ev.target.value; paintCatalog(); },
    });
    for (const p of platforms) {
      select.append(h('option', { value: asString(pick(p, 'id')) }, dashes(pick(p, 'label') || pick(p, 'id'))));
    }
    select.value = asString(pick(platform, 'id'));
    card.append(h('div', { class: 'gpu-catalog-head' },
      h('label', { class: 'gpu-inline-label' }, 'Platform', select),
      safeHref(pick(platform, 'docs_url'))
        ? h('span', { class: 'hint' }, ' · ', externalLink(pick(platform, 'docs_url'), 'pricing documentation'))
        : null));
    card.append(hint('Prices are per card. The free-plan column is what the platform states about '
      + 'renting that card for nothing, with its source beside it.'));

    const gpus = listOf(pick(platform, 'gpus'));
    cardCount.textContent = `${gpus.length} card${gpus.length === 1 ? '' : 's'}`;
    if (!gpus.length) {
      card.append(emptyState('No cards reported for this platform.',
        'The catalogue knows the platform but not its cards, so no price or VRAM is shown.'));
      catalogBox.append(card);
      return;
    }
    const rows = gpus.map((gpu) => {
      const vramGib = asNumber(pick(gpu, 'vram_gib'));
      const vramBytes = pick(gpu, 'vram_bytes');
      // The id and the label are the same card under two spellings ("T4", "RTX PRO 6000"); print
      // the readable one, and the id only when it says something the label does not.
      const id = asString(pick(gpu, 'id')).trim();
      const label = asString(pick(gpu, 'label')).trim();
      const sameName = normalName(id) === normalName(label);
      return h('tr', {},
        h('td', {},
          sameName
            ? h('span', {}, dashes(label || id))
            : h('span', {}, dashes(label || id), h('span', { class: 'hint mono' }, ` ${id}`))),
        h('td', { class: 'num', title: vramBytes ? asString(vramBytes) + ' bytes' : null },
          vramGib === null ? gibFromBytes(vramBytes) : `${vramGib} GiB`),
        h('td', { class: 'num', title: secondsTitle(gpu) }, usd(pick(gpu, 'price_usd_per_hour'))),
        h('td', {}, markerChip(gpu)),
        h('td', {}, provenanceCell(gpu)));
    });
    card.append(dataTable([
      { label: 'Card' },
      { label: 'VRAM', num: true },
      { label: '$/hour', num: true },
      { label: 'Free plan' },
      { label: 'Source' },
    ], rows));
    catalogBox.append(card);
  }

  function paint() {
    paintNumbers();
    if (view.rentalsError || view.catalogError) {
      const which = [view.rentalsError ? 'GET /api/gpu/rentals' : null,
        view.catalogError ? 'GET /api/gpu/catalog' : null].filter(Boolean).join(' and ');
      setStatus(`${which} failed. What is shown below comes from whichever endpoint answered.`);
    } else {
      // Nothing to report. A line saying "Updated 7:06:23 PM" was the first thing under the toolbar
      // on every visit, reporting that the page had worked. The refresh button carries the same
      // answer when it is asked for, so the line exists only when an endpoint failed.
      setStatus('');
    }
    paintJobStats();
    paintPlans();
    // A failure inside the disclosure must not be hidden behind a closed summary.
    if (view.catalogError || view.lanesError) advanced.open = true;
    paintAccounts();
    paintModalRecords();
    paintBundle();
    paintCatalog();
    paintLanes();
    paintKaggle();
    paintColab();
    paintPlan();
  }

  // The dialogs re-read the page after they record something, through the same function the
  // Refresh button uses: one fetch path, so a record made in a window cannot leave the list showing
  // a state the next refresh would contradict.
  view.refresh = refresh;
  await refresh(false);

  // Live counters. start() fires one tick immediately, which the first fetch has already covered,
  // so the first tick is skipped; after that the table is re-read on the interval.
  let firstTick = true;
  const poller = createPoller({
    intervalMs: USAGE_POLL_MS,
    tick: async () => {
      if (!view.alive) return;
      if (typeof mount.isConnected === 'boolean' && !mount.isConnected) { poller.stop(); return; }
      if (firstTick) { firstTick = false; return; }
      await refresh(true);
    },
  });
  poller.start();
}

// ---------------------------------------------------------------------------
// Setup mode.
//
// The view is a renderer, not a rulebook. panel/gpu-setup-model.js owns the step order, the
// fields each step shows, validation, the probe merge, the sizing arithmetic and the generated
// app text. This half resolves the descriptor's `optionsSource`, draws the control, and posts the
// payload the model returns. When the model says a field is disabled or invisible, the view does
// not enable it to make the form look fuller.
//
// The draft survives a step change because the router re-renders the whole route on every hash
// change: `setupSession` is module-level, and every paint reads from it rather than from the
// discarded DOM. It is still only in memory — there is no localStorage draft to go stale against
// a new catalog.
// ---------------------------------------------------------------------------

const STEP_FALLBACK_ORDER = Object.freeze(['platform', 'account', 'model', 'card', 'sizing', 'review']);

const PLAN_LABELS = Object.freeze({ free: 'Free', paid: 'Paid', unknown: 'Unknown' });

const VIEW_OWNED_READOUTS = new Set([
  'platformDeployment', 'planMarker', 'accountCredentialNote',
  'probeGated', 'probeParams', 'probeArch', 'probeQuants', 'probeWarnings',
  'gpuPrice', 'cardPlanMarker',
  'sizingKvBasis', 'sizingKvPool', 'sizingMeasured', 'sizingCalibration', 'sizingAssumptions',
  'sizingUnavailable', 'sizingWarnings',
  'bundleFilename', 'bundleCommand', 'bundleNotes', 'bundleWarnings', 'sizingDelta',
]);

/** The live draft for this tab's setup flow. Deliberately not persisted: see the header. */
let setupSession = null;

function setupPlatform(catalog, id) {
  const wanted = asString(id).trim();
  if (!wanted) return null;
  return listOf(pick(catalog, 'platforms')).map(objectOf).filter(Boolean)
    .find((p) => sameText(pick(p, 'id'), wanted)) ?? null;
}

function setupGpu(catalog, platformId, gpuId) {
  const platform = setupPlatform(catalog, platformId);
  const wanted = asString(gpuId).trim();
  if (!platform || !wanted) return null;
  return listOf(pick(platform, 'gpus')).map(objectOf).filter(Boolean)
    .find((g) => sameText(pick(g, 'id'), wanted)) ?? null;
}

function summaryRow(label, value, { title = null } = {}) {
  const text = asString(value).trim();
  return h('div', { class: 'gpu-sum-row' },
    h('span', { class: 'gpu-sum-label' }, label),
    h('span', { class: `gpu-sum-value${text ? '' : ' gpu-sum-empty'}`, title: title ?? (text || null) },
      text || 'Not chosen'));
}

/**
 * The running record of the rental being built, beside the step that is building it.
 *
 * A six-step flow that only ever shows one step leaves the operator holding the other five in their
 * head — which platform, which card, whether the model was ever named. This is the same record the
 * review step prints in full, at a glance, and it fills the empty right-hand side that the 980px
 * column left on every step. It reads the draft, never writes it.
 */
function setupAside(wizard) {
  const draft = objectOf(wizard.draft) ?? {};
  const platformId = asString(pick(draft, 'platform')).trim();
  const platform = setupPlatform(wizard.catalog, platformId);
  const gpuId = asString(pick(draft, 'gpu')).trim();
  const gpu = setupGpu(wizard.catalog, platformId, gpuId);
  const accountId = asString(pick(draft, 'accountId', 'account_id')).trim();
  const account = listOf(wizard.accounts).find((a) => sameText(a.id, accountId)) ?? null;
  const repo = asString(pick(draft, 'repo')).trim();
  const revision = asString(pick(draft, 'revision')).trim();
  const count = Math.max(1, asNumber(pick(draft, 'gpuCount')) ?? 1);
  const sizing = objectOf(wizard.sizing) ?? objectOf(pick(draft, 'sizing')) ?? {};
  const tokens = asNumber(pick(sizing, 'max_model_len')) ?? asNumber(pick(draft, 'maxModelLen'));

  const gpuLabel = gpu
    ? asString(pick(gpu, 'label', 'name')) || gpuId
    : gpuId || '';
  const rows = [
    summaryRow('Platform', platform ? (asString(pick(platform, 'label')) || platformId) : platformId),
    summaryRow('Account', account ? account.label : accountId || ''),
    summaryRow('Model', repo ? `${repo}${revision ? `@${revision}` : ''}` : ''),
    summaryRow('Card', gpuLabel ? `${gpuLabel}${count > 1 ? ` × ${count}` : ''}` : ''),
    summaryRow('Context', tokens ? `${tokens.toLocaleString("en-US")} tokens` : ''),
  ];

  const perSecond = gpu ? asNumber(pick(gpu, 'price_usd_per_second')) : null;
  const price = perSecond === null ? null : perSecond * 3600;

  return h('aside', { class: 'gpu-setup-aside' },
    h('div', { class: 'card gpu-summary' },
      h('div', { class: 'card-head' }, h('h2', {}, 'This rental')),
      ...rows,
      price === null ? null : h('div', { class: 'gpu-sum-row gpu-sum-total' },
        h('span', { class: 'gpu-sum-label' }, 'Card price'),
        h('span', { class: 'gpu-sum-value mono', title: secondsTitle(gpu) }, `${dollarsShort(price)}/hour`)),
      h('p', { class: 'hint gpu-sum-note' },
        'Billed by the platform to the account above. Nothing here starts a container.')));
}

function firstPlatformId(catalog) {
  const platforms = listOf(pick(catalog, 'platforms'));
  for (const p of platforms) {
    const id = asString(pick(objectOf(p) ?? {}, 'id')).trim();
    if (id) return id;
  }
  return '';
}

function stepIdOf(value) {
  if (typeof value === 'string') return value.trim();
  if (value && typeof value === 'object') return asString(pick(value, 'id', 'step', 'stepId')).trim();
  return '';
}

function stepIndexOf(steps, id) {
  return steps.findIndex((s) => asString(pick(s, 'id')).trim() === id);
}

function sameText(a, b) {
  return asString(a).trim() === asString(b).trim();
}

function boolOf(value, fallback = false) {
  if (typeof value === 'boolean') return value;
  if (value === 'true' || value === 1) return true;
  if (value === 'false' || value === 0) return false;
  return fallback;
}

function listOfStrings(value) {
  return listOf(value).map((v) => asString(v).trim()).filter(Boolean);
}

function dollarsShort(value) {
  const n = asNumber(value);
  if (n === null) return '—';
  if (Number.isInteger(n)) return `$${n}`;
  return `$${n.toFixed(2)}`;
}

function bytesShort(value) {
  const n = asNumber(value);
  if (n === null) return '—';
  const gib = n / 1024 ** 3;
  return `${gib >= 10 ? Math.round(gib) : gib.toFixed(1)} GiB`;
}

function minutesShort(value) {
  const n = asNumber(value);
  if (n === null) return '—';
  const total = Math.max(0, Math.round(n));
  if (total < 60) return `${total} min`;
  const hours = Math.floor(total / 60);
  const mins = total % 60;
  return mins ? `${hours} h ${mins} min` : `${hours} h`;
}

function paramsShort(value) {
  const n = asNumber(value);
  if (n === null) return '—';
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)} B parameters`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)} M parameters`;
  return `${n} parameters`;
}

function minutesRange(range, fallback = null) {
  const pair = listOf(range).map(asNumber).filter((n) => n !== null);
  if (pair.length >= 2) return `${minutesShort(pair[0])}–${minutesShort(pair[1])}`;
  if (pair.length === 1) return minutesShort(pair[0]);
  return fallback === null ? '—' : minutesShort(fallback);
}

function detailsFromErrors(errors) {
  const details = [];
  for (const entry of listOf(errors)) {
    if (typeof entry === 'string' || typeof entry === 'number') {
      details.push({ field: 'error', message: String(entry) });
      continue;
    }
    const box = objectOf(entry) ?? {};
    const code = asString(pick(box, 'code')).trim();
    const message = asString(pick(box, 'message', 'reason', 'detail')).trim() || '—';
    details.push({ field: code || 'error', message });
    for (const inner of listOf(pick(box, 'details', 'problems'))) {
      if (typeof inner === 'string' || typeof inner === 'number') {
        details.push({ field: code || 'detail', message: String(inner) });
      } else {
        const d = objectOf(inner) ?? {};
        details.push({
          field: asString(pick(d, 'field', 'code')).trim() || code || 'detail',
          message: asString(pick(d, 'message', 'reason', 'detail')).trim() || '—',
        });
      }
    }
  }
  return details;
}

/** One call into the setup model, with a visible gap instead of a guessed fallback. */
function callModel(wizard, name, fallback, ...args) {
  const fn = wizard?.mod?.[name];
  if (typeof fn !== 'function') {
    const message = `panel/gpu-setup-model.js does not export ${name}(). Nothing was substituted.`;
    if (!wizard.callProblems.some((p) => p.message === message)) {
      wizard.callProblems.push({ name, message });
    }
    return fallback;
  }
  try {
    return fn(...args);
  } catch (err) {
    const message = `${name}() threw: ${errorMessage(err)}`;
    if (!wizard.callProblems.some((p) => p.message === message)) {
      wizard.callProblems.push({ name, message });
    }
    return fallback;
  }
}

function modelSteps(wizard) {
  const result = callModel(wizard, 'stepList', [], wizard.draft, wizard.catalog);
  const steps = listOf(result).filter((s) => s && typeof s === 'object');
  if (steps.length) return steps;
  // A missing stepList is reported separately; this keeps the shell drawable without inventing
  // the fields or validation rules of the six known steps.
  return STEP_FALLBACK_ORDER.map((id) => ({ id, title: id[0].toUpperCase() + id.slice(1), hint: null, fields: [] }));
}

function refreshSizing(wizard) {
  if (!wizard.probe) {
    const fromDraft = objectOf(wizard.draft?.sizing);
    if (fromDraft) wizard.sizing = fromDraft;
    return;
  }
  const result = callModel(wizard, 'applySizing', null, wizard.draft, wizard.probe, wizard.catalog);
  const box = objectOf(result);
  if (!box) return;
  if (box.draft && typeof box.draft === 'object') wizard.draft = box.draft;
  if (box.sizing && typeof box.sizing === 'object') {
    wizard.sizing = box.sizing;
    draftSet(wizard.draft, 'sizing', box.sizing);
  }
  wizard.sizingWarnings = listOf(box.warnings);
}

function refreshBundle(wizard) {
  if (!wizard.draft) return;
  const result = callModel(wizard, 'deploymentBundle', null, wizard.draft, wizard.sizing, wizard.catalog);
  const box = objectOf(result);
  if (box) {
    wizard.bundle = box;
    wizard.bundleError = null;
  }
}

/* Leaving discards the whole draft, including anything typed into the account fields -- the vault
 * only receives an account when the flow is saved. The wording says that rather than implying the
 * account step survives a departure. */
const LEAVE_CONFIRM = Object.freeze({
  title: 'Discard this setup?',
  message: 'Leaving GPU rentals discards this draft. Nothing typed here is stored, and an account '
    + 'is only written to the vault when the flow is saved; an account stored earlier stays.',
  confirmLabel: 'Leave and discard',
  cancelLabel: 'Keep editing',
  danger: true,
});

function installSetupGuard(wizard, ctx) {
  if (!ctx || typeof ctx !== 'object') return;
  const guard = () => {
    if (wizard.suppressGuard || !wizard.dirty) return true;
    if (typeof ctx.confirm !== 'function') return false;
    return ctx.confirm(LEAVE_CONFIRM);
  };
  wizard.guard = guard;
  ctx.leaveGuard = guard;
}

function retractSetupGuard(wizard, ctx) {
  if (wizard?.guard && ctx?.leaveGuard === wizard.guard) ctx.leaveGuard = null;
  if (wizard) wizard.guard = null;
}

function setupGo(wizard, hash) {
  // ctx.navigate() asks leaveGuard before it changes the hash. Advancing a step is not leaving
  // the flow, so the guard is suppressed for exactly that one call and reset as soon as the
  // router has rendered (or the navigation settles).
  wizard.suppressGuard = true;
  const result = ctxNavigate(hash);
  if (result && typeof result.then === 'function') {
    result.finally(() => { wizard.suppressGuard = false; });
  } else {
    wizard.suppressGuard = false;
  }
}

function setupHref(stepId) {
  return `#/gpu-rentals/new/${encodeURIComponent(stepId)}`;
}

function setupMountBlock(err, onRetry) {
  return h('section', { class: 'card gpu-missing-setup' },
    h('h2', {}, 'The GPU catalog could not be read'),
    failedEndpoint('GET /api/gpu/catalog', err),
    h('p', { class: 'hint' },
      'The setup flow is drawn from the catalog: platforms, cards, prices and the deployment '
      + 'mechanism all come from it. Without that response the view will not invent a platform or '
      + 'a price.'),
    h('div', { class: 'gpu-actions' },
      button('Retry', onRetry, { className: 'btn btn-primary' }),
      ghostButton('Back to GPU rentals', () => ctxNavigate('#/gpu-rentals'))));
}

function refreshSetupCatalog(wizard, mount, ctx, stepParam) {
  return async () => {
    mount.replaceChildren(h('div', { class: 'toolbar' }, spinner(), h('span', { class: 'hint' }, 'Loading the GPU catalogue…')));
    try {
      const catalog = await api.get('/api/gpu/catalog');
      wizard.catalog = objectOf(catalog) ?? {};
      draftSet(wizard.draft, 'platform', asString(wizard.draft?.platform).trim() || firstPlatformId(wizard.catalog));
      wizard.callProblems = [];
      paintSetup(wizard, mount, ctx, stepParam);
    } catch (err) {
      mount.replaceChildren(setupMountBlock(err, refreshSetupCatalog(wizard, mount, ctx, stepParam)));
    }
  };
}

/**
 * The mutable node the flow hangs off. Kept in one place because the step wizard on the page and
 * the deploy window both build one; a second literal copy would drift on the next field.
 */
function freshWizard() {
  return {
    mod: {},
    catalog: {},
    accounts: [],
    // Recorded HuggingFace tokens, independent of the accounts above: the model step names one.
    hfTokens: [],
    rentalsError: null,
    draft: {},
    current: null,
    maxVisited: 0,
    dirty: false,
    busy: false,
    validation: null,
    probe: null,
    sizing: null,
    sizingWarnings: [],
    bundle: null,
    bundleError: null,
    probeError: null,
    accountError: null,
    accountSignature: null,
    accountResult: null,
    applied: null,
    applyError: null,
    callProblems: [],
    suppressGuard: false,
    guard: null,
    quantResult: null,
    root: null,
    mount: null,
  };
}

async function renderSetup(mount, ctx, stepParam) {
  const wizard = setupSession ?? freshWizard();
  setupSession = wizard;
  wizard.mount = mount;
  wizard.suppressGuard = false;

  mount.classList?.add('gpu-rentals');
  mount.replaceChildren(h('div', { class: 'toolbar' }, spinner(), h('span', { class: 'hint' }, 'Loading the GPU setup flow…')));

  let mod = wizard.mod;
  if (!mod || typeof mod.stepList !== 'function') {
    try {
      mod = await import('./gpu-setup-model.js');
    } catch (err) {
      mount.replaceChildren(missingSetupModelBlock(err));
      return;
    }
    wizard.mod = mod;
  }
  const missing = REQUIRED_SETUP_EXPORTS.filter((name) => typeof mod[name] !== 'function');
  if (missing.length) {
    mount.replaceChildren(missingSetupModelBlock(null, missing));
    return;
  }

  const [catalogResult, rentalsResult] = await Promise.allSettled([
    api.get('/api/gpu/catalog'),
    api.get('/api/gpu/rentals'),
  ]);

  if (catalogResult.status === 'rejected') {
    mount.replaceChildren(setupMountBlock(catalogResult.reason, refreshSetupCatalog(wizard, mount, ctx, stepParam)));
    return;
  }
  wizard.catalog = objectOf(catalogResult.value) ?? {};
  wizard.rentalsError = rentalsResult.status === 'rejected' ? rentalsResult.reason : null;
  const rentals = rentalsResult.status === 'fulfilled' ? objectOf(rentalsResult.value) : null;
  wizard.accounts = listOf(pick(rentals ?? {}, 'accounts', 'rental_accounts')).map(normaliseAccount);
  wizard.hfTokens = listOf(pick(rentals ?? {}, 'hf_tokens', 'huggingface_tokens')).map(normaliseHfToken);

  if (!wizard.draft || typeof wizard.draft !== 'object' || !Object.keys(wizard.draft).length) {
    const platformId = firstPlatformId(wizard.catalog);
    const fresh = callModel(wizard, 'emptyDraft', null, platformId);
    wizard.draft = objectOf(fresh) ?? { platform: platformId };
    wizard.current = null;
    wizard.maxVisited = 0;
    wizard.dirty = false;
  }

  wizard.probe = wizard.probe ?? objectOf(wizard.draft.probe);
  wizard.sizing = wizard.sizing ?? objectOf(wizard.draft.sizing);
  installSetupGuard(wizard, ctx);
  paintSetup(wizard, mount, ctx, stepParam);
}

function paintSetup(wizard, mount, ctx, stepParam) {
  // A window owns its own painting. Everything in this flow that wants to be redrawn calls
  // paintSetup, so the hook is honoured here once instead of at every call site — the deploy
  // window sets `repaint` and the step wizard, which never sets it, keeps painting the page.
  if (typeof wizard.repaint === 'function') {
    wizard.repaint();
    return;
  }
  if (wizard.mount !== mount) return; // a newer render owns the route now
  wizard.ctx = ctx;

  let steps = modelSteps(wizard);
  const ids = steps.map((s) => asString(pick(s, 'id')).trim());
  const requested = asString(stepParam).trim();
  let current = requested && ids.includes(requested) ? requested : asString(wizard.current).trim();
  if (!ids.includes(current)) current = ids[0] ?? 'platform';
  wizard.current = current;
  const currentIndex = stepIndexOf(steps, current);
  wizard.maxVisited = Math.max(wizard.maxVisited, currentIndex);

  // Sizing feeds the review bundle and the readouts the model declares; recompute the descriptors
  // afterwards so they see the values applySizing() just wrote back into the draft.
  refreshSizing(wizard);
  if (current === 'review' || wizard.applied) refreshBundle(wizard);
  steps = modelSteps(wizard);
  const step = steps[currentIndex] ?? { id: current, title: current, fields: [] };

  const root = wizard.root && wizard.root.parentNode === mount ? wizard.root : h('div', { class: 'gpu-setup' });
  wizard.root = root;
  if (root.parentNode !== mount) mount.replaceChildren(root);

  // The status line under the rail already says whether this step has unsaved edits, so the head
  // says only where the flow is. Two copies of the same sentence were the page saying everything
  // twice, which is what made it unreadable.
  const dirtyLine = wizard.dirty
    ? 'Draft in this tab; nothing is saved until you use Continue.'
    : 'No unsaved changes in this step.';

  const head = h('div', { class: 'page-head gpu-setup-head' },
    h('div', {},
      h('h1', {}, 'New GPU rental'),
      h('p', { class: 'page-sub' },
        `Step ${currentIndex + 1} of ${steps.length} — ${asString(pick(step, 'title'))}`)),
    h('div', { class: 'gpu-actions' },
      wizard.applied ? null : ghostButton('Discard setup', () => discardSetup(wizard, ctx)),
      ghostButton('Back to GPU rentals', () => leaveSetup(wizard, ctx))));

  const rail = h('ol', { class: 'gpu-steps' }, ...steps.map((s, i) => {
    const id = ids[i];
    const isCurrent = id === current;
    const visited = i <= wizard.maxVisited;
    return h('li', { class: `gpu-step${isCurrent ? ' current' : ''}` },
      h('button', {
        class: `gpu-step-link${isCurrent ? ' gpu-step-current' : ''}${visited && !isCurrent ? ' gpu-step-done' : ''}`,
        type: 'button',
        'aria-current': isCurrent ? 'step' : null,
        disabled: wizard.busy || (!visited && i > currentIndex),
        onclick: () => goToStep(wizard, id),
      },
      h('span', { class: 'gpu-step-count' }, String(i + 1).padStart(2, '0')),
      h('span', {}, asString(pick(s, 'title')))));
  }));

  const stepHint = asString(pick(step, 'hint')).trim();
  // "No unsaved changes in this step." was a sentence printed on every step that had none of them:
  // it said nothing, in the most prominent place under the rail. The line now exists only when it
  // has something to report.
  const statusText = wizard.busy ? 'Working…' : wizard.dirty ? dirtyLine : '';
  const status = statusText
    ? h('p', { class: 'hint gpu-status', role: 'status', 'aria-live': 'polite' }, statusText)
    : null;
  const body = h('div', { class: 'gpu-step-body' });

  for (const desc of listOf(pick(step, 'fields'))) {
    const fieldEl = fieldRow(wizard, desc);
    if (fieldEl) body.append(fieldEl);
  }

  const extras = stepPanels(wizard, current);
  for (const extra of extras) if (extra) body.append(extra);

  const errorBlockEl = validationBlock(wizard, body);
  if (stepHint) body.prepend(richHint(stepHint, 'hint gpu-step-hint'));
  if (errorBlockEl) body.prepend(errorBlockEl);
  if (wizard.callProblems.length) body.append(renderCallProblems(wizard));
  if (wizard.applied) body.append(appliedBlock(wizard, ctx));

  // The account step is the flow's one write before the end, and it has already happened by the
  // time the review step exists. A button that says "Continue" while it stores a credential is a trap.
  const storesAccount = current === 'account'
    && asString(draftGet(wizard.draft, 'accountMode')).trim() !== 'existing'
    && !wizard.accountResult;
  const forwardLabel = wizard.busy ? 'Working…'
    : current === 'review' ? 'Save rental'
      : storesAccount ? 'Save account'
        : 'Continue';
  const actionNote = current === 'review' && !wizard.applied
    ? 'Records the request in Manarouter; it does not start a container.'
    : storesAccount
      ? 'Writes this account to the vault now. The rental itself is saved at the end.'
      : current === 'account'
        ? 'Reuses a recorded account: nothing is written until the rental is saved.'
        : null;

  const actions = h('div', { class: 'gpu-step-actions' },
    currentIndex > 0 ? ghostButton('Back', () => goPrevious(wizard)) : null,
    h('button', {
      class: 'btn btn-primary',
      type: 'button',
      disabled: wizard.busy || Boolean(wizard.applied),
      onclick: () => advance(wizard, ctx),
    }, forwardLabel),
    actionNote ? h('span', { class: 'hint' }, actionNote) : null);

  // The step's verbs belong to the step's card, not to the page: below the card they floated at the
  // page's left edge, reading as a second set of actions for the whole route.
  body.append(actions);
  if (status) body.prepend(status);
  // Rail, step, and the record being built. Narrow viewports stack them in that order.
  const grid = h('div', { class: 'gpu-setup-grid' }, rail, body, setupAside(wizard));
  root.replaceChildren(head, grid);
}

// --- controls -------------------------------------------------------------------------------

function fieldData(el, name) {
  // Both the attribute and the dataset slot: the project's applyFieldErrors reads dataset, while a
  // selector (and the test stub) reads attributes. Keeping the two in step is the view's job.
  el.setAttribute('data-field', name);
  el.dataset.field = name;
  return el;
}

function setDisabled(control, disabled) {
  control.disabled = Boolean(disabled);
  if (disabled) control.setAttribute('disabled', '');
  else control.removeAttribute('disabled');
}

function unitSuffix(unit) {
  const text = asString(unit).trim();
  return text ? h('span', { class: 'hint gpu-unit' }, ` ${text}`) : null;
}

function notesList(notes) {
  const items = listOf(notes).filter((n) => n !== null && n !== undefined && n !== '');
  if (!items.length) return null;
  return h('ul', { class: 'gpu-notes' }, ...items.map((n) => h('li', {}, ...inlineNodes(messageOf(n)))));
}

function blankSelect(reason, name) {
  const select = fieldData(h('select', { class: 'input', 'aria-disabled': 'true' }), name);
  setDisabled(select, true);
  select.value = '';
  return { select, reason };
}

function selectRow(wizard, desc) {
  const name = asString(desc.name);
  const resolution = resolveOptions(wizard, desc);
  const choices = listOf(resolution?.options);
  const current = asString(desc.value ?? draftGet(wizard.draft, name)).trim();

  if (!resolution || !choices.length) {
    const blank = blankSelect(resolution?.reason ?? 'The catalog does not provide a value for this field, so it stays blank.', name);
    const hintText = resolution?.reason
      ?? 'The catalog does not provide a value for this field, so it stays blank rather than guessed.';
    const row = field(asString(desc.label) || name, blank.select, { hint: hintText });
    row.classList.add('gpu-field-off');
    return row;
  }

  const select = fieldData(h('select', { class: 'input' }), name);
  const values = choices.map((c) => asString(c.value));
  if (!values.includes(current)) {
    select.append(h('option', { value: '' }, 'Choose…'));
  }
  for (const choice of choices) {
    select.append(h('option', {
      value: asString(choice.value),
      selected: asString(choice.value) === current ? true : null,
    }, asString(choice.label)));
  }
  select.value = values.includes(current) ? current : '';
  if (desc.required) select.setAttribute('aria-required', 'true');
  if (desc.enabled === false) setDisabled(select, true);

  select.addEventListener('change', () => {
    commitField(wizard, name, select.value);
    paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  });

  const row = field(asString(desc.label) || name, select);
  if (desc.hint) row.append(richHint(desc.hint));
  const notes = notesList(desc.notes);
  if (notes) row.append(notes);
  return row;
}

/**
 * A single-choice control as radio cards, not a select: the two answers to "what does this card
 * do" are a real decision, and a dropdown hides one of them behind a click. The group is a
 * radiogroup so exactly one answer is expressible, which is the point of the axis.
 */
function choiceRow(wizard, desc) {
  const name = asString(desc.name);
  const label = asString(desc.label) || name;
  const choices = listOf(chooseOptions(wizard, desc));
  const current = asString(desc.value ?? draftGet(wizard.draft, name)).trim();

  if (!choices.length) {
    const row = h('div', { class: 'field gpu-field-off' },
      h('div', { class: 'gpu-inline-label' }, label),
      h('p', { class: 'hint' }, 'The setup model offers no choice for this field, so it stays blank rather than guessed.'));
    return row;
  }

  const group = h('div', { class: 'gpu-choices', role: 'radiogroup', 'aria-label': label });
  for (const choice of choices) {
    const value = asString(choice.value);
    const input = fieldData(h('input', {
      class: 'gpu-choice-input',
      type: 'radio',
      name: `gpu-${name}`,
      value,
      checked: value === current ? '' : null,
    }), name);
    if (desc.required) input.setAttribute('aria-required', 'true');
    if (desc.enabled === false) setDisabled(input, true);

    const pick = () => {
      commitField(wizard, name, value);
      paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
    };
    input.addEventListener('change', pick);
    const choiceLabel = h('label', {
      class: `gpu-choice${value === current ? ' gpu-choice-current' : ''}`,
      onclick: (ev) => {
        // A real label click checks the radio before this fires; a test stub fires the click here.
        // Only the unchecked case needs work, which keeps one commit per interaction.
        if (input.checked) return;
        ev.preventDefault();
        input.checked = true;
        pick();
      },
    },
    input,
    h('span', { class: 'gpu-choice-title' }, asString(choice.label) || value),
    asString(choice.hint).trim() ? h('span', { class: 'gpu-choice-hint' }, asString(choice.hint)) : null);
    group.append(choiceLabel);
  }

  const row = h('div', { class: 'field gpu-choice-field' },
    h('div', { class: 'gpu-inline-label' }, label), group);
  if (desc.hint) row.append(richHint(desc.hint));
  const notes = notesList(desc.notes);
  if (notes) row.append(notes);
  return row;
}

function inputRow(wizard, desc) {
  const name = asString(desc.name);
  const raw = desc.value ?? draftGet(wizard.draft, name);
  const kind = asString(desc.kind) || 'text';
  const type = kind === 'number' ? 'number' : kind === 'password' ? 'password' : 'text';
  const attrs = {
    class: `input${type === 'text' || type === 'password' ? ' mono' : ''}`,
    type,
    value: raw === null || raw === undefined ? '' : String(raw),
    placeholder: desc.placeholder || null,
    autocomplete: 'off',
    spellcheck: 'false',
    autocapitalize: 'off',
    min: desc.min ?? null,
    max: desc.max ?? null,
    step: desc.step ?? null,
  };
  if (desc.required) attrs['aria-required'] = 'true';
  const input = fieldData(h('input', attrs), name);
  if (desc.enabled === false) setDisabled(input, true);

  const commit = () => {
    const value = type === 'number'
      ? (input.value === '' ? null : (Number.isFinite(Number(input.value)) ? Number(input.value) : input.value))
      : input.value;
    commitField(wizard, name, value);
    // The paint replaces this input, so put the caret back where the operator left it. Without
    // this every keystroke would lose focus and the field would accept one character.
    const active = typeof document !== 'undefined' && document.activeElement === input;
    const start = active && typeof input.selectionStart === 'number' ? input.selectionStart : null;
    const end = active && typeof input.selectionEnd === 'number' ? input.selectionEnd : null;
    paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
    if (!active) return;
    const next = wizard.mount?.querySelector?.(`[data-field="${name}"]`);
    if (!next || typeof next.focus !== 'function') return;
    next.focus();
    if (start !== null && typeof next.setSelectionRange === 'function') {
      try { next.setSelectionRange(start, end ?? start); } catch { /* type=number refuses a range */ }
    }
  };
  input.addEventListener('change', commit);
  input.addEventListener('input', commit);

  const row = field(asString(desc.label) || name, input);
  if (desc.unit) row.append(unitSuffix(desc.unit));
  if (desc.hint) row.append(richHint(desc.hint));
  const notes = notesList(desc.notes);
  if (notes) row.append(notes);
  return row;
}

function readoutRow(desc) {
  const value = displayValue(desc.value);
  const row = h('div', { class: 'gpu-readout' },
    h('div', { class: 'gpu-inline-label' }, asString(desc.label)),
    h('div', { class: value === '—' ? 'hint' : 'mono' }, value));
  if (desc.hint) row.append(richHint(desc.hint));
  const notes = notesList(desc.notes);
  if (notes) row.append(notes);
  return row;
}

function displayValue(value) {
  if (value === null || value === undefined || value === '') return '—';
  if (typeof value === 'boolean') return value ? 'yes' : 'no';
  if (Array.isArray(value)) {
    const parts = value.map((v) => messageOf(v)).filter((v) => v && v !== '—');
    return parts.length ? parts.join(' · ') : '—';
  }
  if (typeof value === 'object') {
    return asString(pick(value, 'message', 'text', 'reason', 'label', 'state', 'value')).trim() || '—';
  }
  return String(value);
}

function fieldRow(wizard, desc) {
  if (!desc || typeof desc !== 'object') return null;
  const name = asString(desc.name).trim();
  if (!name) return null;
  if (desc.visible === false) return null;
  if (VIEW_OWNED_READOUTS.has(name)) return null;
  if (desc.kind === 'readout') return readoutRow(desc);
  if (desc.kind === 'select') return selectRow(wizard, desc);
  if (desc.kind === 'choice') return choiceRow(wizard, desc);
  if (desc.kind === 'accounts-multi') return accountsMultiRow(wizard, desc);
  return inputRow(wizard, desc);
}

/// Clickable multi-account selector with a per-model enable toggle for each included account.
///
/// Reads/writes `draft[name]` as an array of `{id, enabled}` in the account list's order.
/// Excluded accounts remain unlisted; included but disabled accounts stay in the record and are
/// skipped when the deployment is built or run.
function accountsMultiRow(wizard, desc) {
  const name = asString(desc.name).trim();
  const accounts = listOf(wizard.accounts)
    .map(objectOf)
    .filter(Boolean)
    .map((account) => asString(pick(account, 'id')).trim())
    .filter(Boolean);
  const raw = desc.value ?? draftGet(wizard.draft, name);
  let current = Array.isArray(raw) ? raw : [];
  if (!current.length) {
    // Legacy drafts carry a single `accountId`; show it as the one included account.
    const legacy = asString(draftGet(wizard.draft, 'accountId')).trim();
    if (legacy) current = [{ id: legacy, enabled: true }];
  }
  current = current.map((entry) => ({
    id: asString(pick(entry, 'id')).trim(),
    enabled: asBool(pick(entry, 'enabled')) !== false,
  })).filter((entry) => entry.id);


  const commit = (next) => {
    draftSet(wizard.draft, name, next);
    wizard.dirty = true;
    wizard.validation = null;
    wizard.applyError = null;
    wizard.bundle = null;
    paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  };

  const list = h('div', { class: 'gpu-accounts-multi' });
  for (const id of accounts) {
    const entry = current.find((c) => c.id === id);
    const included = Boolean(entry);
    const enabled = included ? entry.enabled : true;

    const check = h('input', {
      type: 'checkbox',
      'aria-label': `Include account ${id}`,
      onchange: (e) => {
        const next = current.slice();
        if (e.target.checked) {
          next.push({ id, enabled: true });
        } else {
          const idx = next.findIndex((c) => c.id === id);
          if (idx >= 0) next.splice(idx, 1);
        }
        commit(next);
      },
    });
    check.checked = included;
    const toggleBtn = h('button', {
      type: 'button',
      class: 'gpu-account-toggle' + (enabled ? ' is-on' : ' is-off'),
      disabled: !included,
      'aria-label': `${enabled ? 'Disable' : 'Enable'} account ${id} for this model`,
      title: enabled ? 'Enabled for this model — click to disable' : 'Disabled for this model — click to enable',
      onclick: (e) => {
        e.preventDefault();
        const next = current.slice();
        const idx = next.findIndex((c) => c.id === id);
        if (idx >= 0) next[idx] = { id, enabled: !next[idx].enabled };
        commit(next);
      },
    }, enabled ? 'on' : 'off');
    list.append(h('div', { class: 'gpu-account-row' }, check, h('span', { class: 'mono' }, id), toggleBtn));
  }

  const row = h('div', { class: 'gpu-field' },
    h('div', { class: 'gpu-field-label' }, asString(desc.label) || name),
    list);
  if (desc.hint) row.append(richHint(desc.hint));
  return row;
}

function chooseOptions(wizard, desc) {
  const source = asString(desc.optionsSource).trim();
  const catalog = wizard.catalog ?? {};
  if (source === 'catalog.platforms') {
    const platforms = listOf(pick(catalog, 'platforms')).map(objectOf).filter(Boolean);
    return platforms.map((p) => ({
      value: asString(pick(p, 'id')),
      label: asString(pick(p, 'label', 'name')) || asString(pick(p, 'id')),
    }));
  }
  if (source === 'plans') {
    const ids = Array.isArray(wizard.mod?.PLAN_IDS) ? wizard.mod.PLAN_IDS : ['free', 'paid', 'unknown'];
    return ids.map((id) => ({ value: id, label: PLAN_LABELS[id] ?? id }));
  }
  if (source === 'catalog.gpus') {
    return gpuChoices(catalog, asString(draftGet(wizard.draft, 'platform')).trim());
  }
  if (source === 'quantOptions') {
    return quantChoices(wizard);
  }
  if (source === 'kvDtypesForGpu') {
    const gpuId = asString(draftGet(wizard.draft, 'gpu')).trim();
    const entries = callModel(wizard, 'kvDtypesForGpu', [], catalog, gpuId);
    return listOf(entries)
      .map(objectOf)
      .filter((entry) => entry && entry.legal !== false)
      .map((entry) => ({
        value: asString(pick(entry, 'id')),
        label: asString(pick(entry, 'label')) || asString(pick(entry, 'id')),
      }));
  }
  if (source === 'modes') {
    // One axis, one answer. Legacy drafts say `interactive`; the model normalises that to
    // `streaming`, and the wire value is `streaming`, so no path can produce both lanes at once.
    return [
      { value: 'streaming', label: 'Stream — a live endpoint, many sessions at once', hint: 'The relay sends requests here as they arrive, and one vLLM card serves several sessions concurrently. You say how many must fit.' },
      { value: 'batch', label: 'Batch — requests grouped, then worked together', hint: 'Offline jobs. You choose the batch size and whether a half-full batch may ship after a timeout.' },
    ];
  }
  if (source === 'batchFills') {
    return [
      { value: 'full', label: 'Wait until the batch is full', hint: 'Every request waits until enough have arrived to fill the batch. No timeout is applied; a quiet model holds requests until it fills.' },
      { value: 'timeout', label: 'Ship after a timeout, even half full', hint: 'A half-full batch goes out once the timeout passes, so a request never waits longer than that for company.' },
    ];
  }
  if (source === 'accountModes') {
    // One axis, two answers. Reusing an account is the normal case after the first rental: several
    // rentals may bill through one account, and its credential is written once.
    return [
      { value: 'new', label: 'Create an account', hint: 'Records a new account, its credential and its vault entry.' },
      { value: 'existing', label: 'Reuse a recorded account', hint: 'Names an account already recorded; nothing about it is rewritten.' },
    ];
  }
  if (source === 'accounts') {
    const platformId = asString(draftGet(wizard.draft, 'platform')).trim();
    return listOf(wizard.accounts)
      .map(objectOf)
      .filter(Boolean)
      .filter((account) => !platformId || sameText(pick(account, 'platform'), platformId))
      .map((account) => {
        const id = asString(pick(account, 'id')).trim();
        const plan = asString(pick(account, 'plan')).trim() || 'unknown';
        const workspace = asString(pick(account, 'workspace')).trim();
        return {
          value: id,
          label: workspace ? `${id} — ${plan}, ${workspace}` : `${id} — ${plan}`,
        };
      })
      .filter((choice) => choice.value);
  }
  if (source === 'hfTokens') {
    return listOf(wizard.hfTokens)
      .map(objectOf)
      .filter(Boolean)
      .map((token) => {
        const id = asString(pick(token, 'id')).trim();
        const hasSecret = asBool(pick(token, 'hasSecret')) || asBool(pick(token, 'has_secret'));
        const label = asString(pick(token, 'label')).trim();
        const suffix = hasSecret ? 'in the vault' : 'no vault entry yet';
        return {
          value: id,
          label: label && label !== id ? `${id} — ${label} (${suffix})` : `${id} — ${suffix}`,
        };
      })
      .filter((choice) => choice.value);
  }
  if (source === 'catalog.gpus.price_usd_per_second' || source === 'catalog.deployment'
    || source === 'planMarker' || source === 'deploymentBundle.notes' || source === 'deploymentBundle.warnings') {
    return [];
  }
  return [];
}

function resolveOptions(wizard, desc) {
  const source = asString(desc.optionsSource).trim();
  const name = asString(desc.name);
  if (source === 'quantOptions') {
    const state = quantState(wizard);
    if (!state.ready) return { options: [], reason: state.reason };
    if (!state.choices.length) return { options: [], reason: state.reason ?? 'No quant is available for this card.' };
    return { options: state.choices, reason: null };
  }
  if (source === 'requantizeOptions') {
    const state = quantState(wizard);
    if (!state.ready) return { options: [], reason: state.reason };
    // Only quants the repository does not ship are candidates: requantising to an artefact it
    // already contains is not a job, and re-doing one it ships but this card cannot run is still
    // the same illegal artefact. Each remaining entry carries its own recipe.
    const jobs = (wizard.quantResult?.unavailable ?? [])
      .filter((entry) => objectOf(pick(entry, 'requantize')));
    if (!jobs.length) {
      return {
        options: [],
        reason: 'The probe names no other catalog quantisation that requantisation could produce, so there is nothing to choose here.',
      };
    }
    return {
      options: [
        { value: '', label: 'No — serve what the repository ships' },
        ...jobs.map((entry) => ({
          value: asString(pick(entry, 'id')),
          label: `${asString(pick(entry, 'id'))} — ${asString(pick(entry, 'reason'), 'a separate GPU job')}`,
        })),
      ],
      reason: null,
    };
  }
  if (source === 'kvDtypesForGpu') {
    const gpuId = asString(draftGet(wizard.draft, 'gpu')).trim();
    if (!gpuId) return { options: [], reason: 'Choose a card first: the legal KV dtypes are resolved per card.' };
    const options = chooseOptions(wizard, desc);
    if (!options.length) {
      return {
        options: [],
        reason: `The catalog records no KV cache dtype that is legal on ${gpuId}; the selector stays blank rather than offering one the card cannot run.`,
      };
    }
    return { options, reason: null };
  }
  const options = chooseOptions(wizard, desc);
  if (!options.length) {
    if (source === 'accounts') {
      return {
        options: [],
        reason: 'No account is recorded on this platform yet, so there is nothing to reuse. Create one here; the next rental can reuse it.',
      };
    }
    if (source === 'hfTokens') {
      return {
        options: [],
        reason: 'No HuggingFace token is recorded yet. Add one below: it is stored in the vault once and can be named by any rental on any account.',
      };
    }
    const reason = source
      ? `The catalog has no options for this field (${source}); it stays blank rather than guessed.`
      : 'This field has no option source in the setup model; it stays blank rather than guessed.';
    return { options: [], reason };
  }
  return { options, reason: null };
}

function gpuChoices(catalog, platformId) {
  const platforms = listOf(pick(catalog, 'platforms')).map(objectOf).filter(Boolean);
  const scoped = platformId ? platforms.filter((p) => sameText(pick(p, 'id'), platformId)) : platforms;
  const source = scoped.length ? scoped : platforms;
  const out = [];
  for (const platform of source) {
    for (const gpu of listOf(pick(platform, 'gpus')).map(objectOf).filter(Boolean)) {
      const id = asString(pick(gpu, 'id')).trim();
      if (!id) continue;
      const vram = asNumber(pick(gpu, 'vram_bytes')) ?? (asNumber(pick(gpu, 'vram_gib')) !== null
        ? asNumber(pick(gpu, 'vram_gib')) * 1024 ** 3 : null);
      const label = asString(pick(gpu, 'label', 'name')) || id;
      out.push({ value: id, label: `${label} — ${vram === null ? 'VRAM not reported' : bytesShort(vram)}` });
    }
  }
  return out;
}

function quantState(wizard) {
  const gate = quantGate(wizard.draft);
  if (!gate.ready) {
    wizard.quantResult = { available: [], unavailable: [] };
    return { ready: false, choices: [], reason: gate.reason };
  }
  if (!wizard.probe) {
    wizard.quantResult = { available: [], unavailable: [] };
    return {
      ready: false,
      choices: [],
      reason: 'The quant selector stays blank until the repository has been probed. The probe reports '
        + 'which quants the repository actually ships; guessing one would make vLLM refuse the checkpoint. '
        + 'It is one button, just below.',
    };
  }
  const gpuId = asString(draftGet(wizard.draft, 'gpu')).trim();
  if (!gpuId) {
    wizard.quantResult = { available: [], unavailable: [] };
    return { ready: false, choices: [], reason: 'Choose a card on this step first: the quant list is filtered by the card.' };
  }
  const result = objectOf(callModel(wizard, 'quantOptions', null, wizard.probe, gpuId, wizard.catalog)) ?? {};
  wizard.quantResult = {
    available: listOf(pick(result, 'available')).map(objectOf).filter(Boolean),
    unavailable: listOf(pick(result, 'unavailable')).map(objectOf).filter(Boolean),
  };
  const choices = wizard.quantResult.available.map((q) => ({
    value: asString(pick(q, 'id')),
    label: asString(pick(q, 'label')) || asString(pick(q, 'id')),
  }));
  if (!choices.length) {
    return {
      ready: false,
      choices: [],
      reason: 'The probe found no quant this card can serve, and the selector is not given a fake "none" '
        + 'option: vLLM\'s own dtype is chosen by leaving the field unset, which is a different decision.',
    };
  }
  return { ready: true, choices, reason: null };
}

function quantChoices(wizard) {
  const state = quantState(wizard);
  return state.ready ? state.choices : [];
}

function commitField(wizard, name, value) {
  draftSet(wizard.draft, name, value);
  wizard.dirty = true;
  wizard.validation = null;
  wizard.applyError = null;
  wizard.bundle = null;

  if (name === 'platform') {
    draftSet(wizard.draft, 'gpu', '');
    wizard.probe = null;
    wizard.sizing = null;
    wizard.probeError = null;
  }
  if (name === 'repo') {
    const probeRepo = asString(pick(wizard.probe ?? {}, 'repo')).trim();
    if (probeRepo && !sameText(value, probeRepo)) {
      wizard.probe = null;
      wizard.sizing = null;
      wizard.probeError = null;
      draftSet(wizard.draft, 'probe', null);
      draftSet(wizard.draft, 'weightQuant', '');
    }
  }
  if (name === 'gpu') {
    wizard.sizing = null;
  }
  if (name === 'accountMode' && value === 'existing') {
    // Reuse writes nothing, so there is no stored account to be stale; the id it names comes from
    // the recorded list.
    wizard.accountSignature = null;
    wizard.accountResult = null;
  }
  if (name === 'hfTokenId' || name === 'hfTokenNew' || name === 'hfTokenNewLabel') {
    wizard.bundle = null;
  }
  if (name === 'accountId' || name === 'plan' || name === 'workspace' || name === 'tokenId' || name === 'tokenSecret') {
    // The stored result describes the account that was written. Editing an identity field makes it
    // stale, and the next Continue posts again — so the button and the panel must agree with that.
    wizard.accountSignature = null;
    wizard.accountResult = null;
  }
  if (name === 'weightQuant' || name === 'kvCacheDtype' || name === 'gpuCount'
    || name === 'gpuMemoryUtilization') {
    wizard.sizing = null;
  }
  if (name === 'maxModelLen' || name === 'maxNumSeqs') {
    wizard.sizing = null;
  }
}

// --- validation -----------------------------------------------------------------------------

function normalizeValidation(result) {
  if (result === true) return { ok: true, problems: [], errors: [] };
  if (result === false) {
    return { ok: false, problems: [{ field: null, message: 'The step model rejected this step without a reason.' }], errors: [] };
  }
  const box = objectOf(result) ?? {};
  return {
    ok: Boolean(pick(box, 'ok')),
    problems: listOf(pick(box, 'problems')).map((p) => (typeof p === 'string'
      ? { field: null, message: p }
      : {
        field: asString(pick(objectOf(p) ?? {}, 'field')).trim() || null,
        message: asString(pick(objectOf(p) ?? {}, 'message', 'reason', 'detail')).trim() || '—',
      })),
    errors: listOf(pick(box, 'errors')),
  };
}

function validateCurrent(wizard) {
  const result = callModel(wizard, 'validateStep', { ok: false, problems: [], errors: [] }, wizard.draft, wizard.current, wizard.catalog, wizard.accounts);
  wizard.validation = normalizeValidation(result);
  if (!wizard.validation.ok) paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  return Boolean(wizard.validation.ok);
}

function clearPinned(body) {
  for (const control of body.querySelectorAll('[data-field]')) {
    control.removeAttribute('aria-invalid');
    const row = control.closest('.field') ?? control.parentElement ?? control;
    for (const err of [...(row?.children ?? [])]) {
      if (err?.classList?.contains('field-error')) err.remove();
    }
  }
}

function fieldElement(body, fieldName) {
  const wanted = asString(fieldName).trim();
  if (!wanted) return null;
  const controls = [...body.querySelectorAll('[data-field]')];
  const exact = controls.find((c) => c.getAttribute('data-field') === wanted);
  if (exact) return exact;
  const leaf = wanted.split('.').pop();
  return controls.find((c) => c.getAttribute('data-field') === leaf) ?? null;
}

function validationBlock(wizard, body) {
  const validation = wizard.validation;
  if (!validation || validation.ok) return null;
  clearPinned(body);
  const parts = [];
  if (!validation.problems.length && !validation.errors.length) {
    validation.problems.push({
      field: null,
      message: `The ${wizard.current} step is not valid, but the setup model returned no problem text.`,
    });
  }
  for (const problem of validation.problems) {
    const control = fieldElement(body, problem.field);
    if (control) {
      control.setAttribute('aria-invalid', 'true');
      const row = control.closest('.field') ?? control.parentElement ?? control;
      row.after(h('p', { class: 'field-error' }, problem.field ? `${problem.field}: ${problem.message}` : problem.message));
    }
  }
  if (validation.problems.length) {
    parts.push(h('div', { class: 'form-errors', role: 'alert' },
      ...validation.problems.map((p) => h('p', {},
        p.field ? `${p.field}: ${p.message}` : p.message))));
  }
  if (validation.errors.length) {
    parts.push(errorBlock({
      message: `The ${wizard.current} step could not be validated (${validation.errors.length} error${validation.errors.length === 1 ? '' : 's'}).`,
      details: detailsFromErrors(validation.errors),
    }));
  }
  if (!parts.length) return null;
  return h('div', { class: 'gpu-validation' }, ...parts);
}

// --- step panels ----------------------------------------------------------------------------

function stepPanels(wizard, stepId) {
  if (stepId === 'platform') return [platformPanel(wizard)];
  if (stepId === 'account') {
    return [
      wizard.accountError ? failedEndpoint('POST /api/gpu/apply (create-account)', wizard.accountError) : null,
      planLimitsPanel(wizard), accountsReferencePanel(wizard), accountResultPanel(wizard),
    ];
  }
  if (stepId === 'model') return [probePanel(wizard), hfTokensPanel(wizard)];
  if (stepId === 'card') {
    // The quant selector cannot be filled until the repository has been probed, and the probe
    // button is on the model step. Rather than send the operator backwards to find it, the card
    // step carries it whenever the probe is the one thing standing between them and a quant.
    const unprobed = Boolean(asString(draftGet(wizard.draft, 'repo')).trim()) && !objectOf(wizard.probe);
    return unprobed ? [cardPanel(wizard), probePanel(wizard)] : [cardPanel(wizard)];
  }
  if (stepId === 'sizing') return [sizingPanel(wizard, wizard.ctx)];
  if (stepId === 'review') return [reviewPanel(wizard)];
  return [];
}

function selectedPlatform(wizard) {
  const id = asString(draftGet(wizard.draft, 'platform')).trim();
  return listOf(pick(wizard.catalog, 'platforms')).map(objectOf).filter(Boolean)
    .find((p) => sameText(pick(p, 'id'), id)) ?? null;
}

function platformPanel(wizard) {
  const platform = selectedPlatform(wizard);
  if (!platform) {
    return h('div', { class: 'gpu-blank' }, hint('The catalog names no platform, so no deployment mechanism can be shown. Nothing was assumed.'));
  }
  const dep = objectOf(pick(platform, 'deployment'));
  // One sentence states the rule; the catalogue's longer explanation says the same thing again in
  // more detail, so it goes behind a summary instead of standing in front of the first choice the
  // operator has to make.
  const parts = [h('h3', {}, `${asString(pick(platform, 'label', 'id'))} deployment`), modalHonestyLine(platform)];
  if (dep) {
    const rows = [];
    const programmatic = pick(dep, 'programmatic');
    rows.push(['REST deployment API', programmatic === true ? 'yes' : programmatic === false ? 'no' : '—']);
    if (asString(pick(dep, 'cli')).trim()) rows.push(['CLI', asString(pick(dep, 'cli')).trim()]);
    if (asString(pick(dep, 'sdk')).trim()) rows.push(['SDK', asString(pick(dep, 'sdk')).trim()]);
    if (rows.length) parts.push(kv(rows));
  } else {
    parts.push(hint('The catalog does not describe how deployments are created for this platform. The bundle on the review step is still what Manarouter can produce.'));
  }
  const explain = platformExplain(platform);
  if (explain) {
    parts.push(h('details', { class: 'gpu-advanced' },
      h('summary', {}, 'Why the panel cannot run the deploy'), explain));
  }
  return h('div', { class: 'gpu-explain' }, ...parts);
}

function planLimitsPanel(wizard) {
  const platform = selectedPlatform(wizard);
  if (!platform) return null;
  const platformLabel = asString(pick(platform, 'label', 'id')) || 'this platform';
  const limits = listOf(pick(platform, 'plan_limits')).map(objectOf).filter(Boolean);
  if (limits.length) {
    const rows = limits.map((plan) => h('tr', {},
      h('td', {}, h('strong', {}, asString(pick(plan, 'label', 'id')) || '—'),
        h('span', { class: 'hint mono' }, ` ${asString(pick(plan, 'id'))}`)),
      h('td', { class: 'num' }, `${dollarsShort(pick(plan, 'usd_per_month'))}/month`),
      h('td', { class: 'num' }, dollarsShort(pick(plan, 'included_credits_usd'))),
      h('td', { class: 'num' }, dashes(asNumber(pick(plan, 'gpu_concurrency')))),
      h('td', { class: 'num' }, dashes(asNumber(pick(plan, 'seats')))),
      h('td', {}, provenanceCell(plan))));
    return h('div', { class: 'gpu-plans' },
      h('h3', {}, `What ${platformLabel} publishes for its plans`),
      dataTable([
        { label: 'Plan' }, { label: 'Plan price', num: true }, { label: 'Included credits', num: true },
        { label: 'GPU concurrency', num: true }, { label: 'Seats', num: true }, { label: 'Source' },
      ], rows),
      richHint('These are published limits, not enforcement by this panel. Concurrency is counted per account; the account step stores one account at a time.'));
  }

  const ceiling = objectOf(pick(platform, 'max_concurrent_containers'));
  if (ceiling) {
    const free = asNumber(pick(ceiling, 'free'));
    return h('div', { class: 'gpu-plans' },
      h('h3', {}, `What ${platformLabel} publishes for its plans`),
      kv([['Free-plan GPU concurrency', free === null ? '—' : String(free)], ['Source', asString(pick(ceiling, 'source')) || 'not reported']]),
      richHint('The catalog carries no `plan_limits` array for this platform, so only the documented fallback is shown. Plan prices, credits and seats are not invented here.'));
  }
  return h('div', { class: 'gpu-plans' },
    h('h3', {}, `What ${platformLabel} publishes for its plans`),
    hint('The catalog carries no plan limits for this platform. This view does not guess a price, a credit allowance or a concurrency ceiling.'));
}

function accountsReferencePanel(wizard) {
  const platform = asString(draftGet(wizard.draft, 'platform')).trim();
  const accounts = wizard.accounts.filter((a) => !platform || sameText(a.platform, platform));
  if (!accounts.length) {
    return h('div', { class: 'gpu-blank' },
      hint(wizard.rentalsError
        ? `GET /api/gpu/rentals could not be read, so existing accounts are unknown: ${errorMessage(wizard.rentalsError)}`
        : 'No account on this platform has been recorded yet, so there is nothing to reuse. The account you create here is stored in the vault before any model is chosen.'));
  }
  // Reuse is the normal case: several rentals may bill through one account, and its credential is
  // written once. Naming it here writes nothing — it only sets `accountMode` and `accountId`.
  const useAccount = (id) => {
    commitField(wizard, 'accountMode', 'existing');
    commitField(wizard, 'accountId', id);
    commitField(wizard, 'selectedAccounts', [{ id, enabled: true }]);
    paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  };
  const rows = accounts.map((a) => h('tr', {},
    h('td', {}, mono(a.id), a.label && a.label !== a.id ? h('div', { class: 'hint' }, a.label) : null),
    h('td', {}, a.plan || '—'),
    h('td', {}, mono(a.workspace) || h('span', { class: 'hint' }, 'not recorded')),
    h('td', {}, a.fingerprint ? mono(a.fingerprint) : h('span', { class: 'hint' }, a.hasCredential ? 'stored' : 'not reported')),
    h('td', {}, ghostButton('Use this account', () => useAccount(a.id)))));
  return h('div', { class: 'gpu-existing' },
    h('h3', {}, 'Accounts already recorded for this platform'),
    dataTable([
      { label: 'Account' },
      { label: 'Plan' },
      { label: 'Workspace' },
      { label: 'Credential' },
      { label: 'Reuse' },
    ], rows),
    richHint('An account can pay for several rentals: choosing one here names it and writes nothing, '
      + 'so its credential and vault entry stay as they are. Create a new account only when this '
      + 'rental should bill through a different one.'));
}

/**
 * The recorded HuggingFace tokens, shown where one is chosen.
 *
 * They are listed apart from the accounts on purpose: a token belongs to no account, so this table
 * has no account column, and the same row is offered to every rental on every account.
 */
function hfTokensPanel(wizard) {
  const tokens = listOf(wizard.hfTokens).map(objectOf).filter(Boolean);
  if (!tokens.length) {
    return h('div', { class: 'gpu-blank' },
      hint(wizard.rentalsError
        ? `GET /api/gpu/rentals could not be read, so recorded tokens are unknown: ${errorMessage(wizard.rentalsError)}`
        : 'No HuggingFace token is recorded yet. A token is its own record, not part of an account: '
          + 'paste one below and it is stored once, then named by any rental whose repository is gated.'));
  }
  const useToken = (id) => {
    commitField(wizard, 'hfTokenId', id);
    paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  };
  const rows = tokens.map((token) => h('tr', {},
    h('td', {}, mono(token.id), token.label && token.label !== token.id ? h('div', { class: 'hint' }, token.label) : null),
    h('td', {}, token.fingerprint
      ? h('span', { class: 'mono', title: 'Token fingerprint (never the value)' }, truncateMiddle(token.fingerprint, 10, 6))
      : h('span', { class: 'hint' }, token.hasSecret ? 'stored' : 'no vault entry')),
    h('td', {}, token.problems.length
      ? h('span', { class: 'hint' }, token.problems.join(' · '))
      : h('span', { class: 'hint' }, 'none reported')),
    h('td', {}, ghostButton('Use this token', () => useToken(token.id)))));
  return h('div', { class: 'gpu-existing' },
    h('h3', {}, 'HuggingFace tokens recorded in the vault'),
    dataTable([
      { label: 'Token' },
      { label: 'Vault' },
      { label: 'Problems' },
      { label: 'Name it' },
    ], rows),
    richHint('A token can be named by rentals on several accounts, and a rental on a public '
      + 'repository names none. Choosing one here writes nothing; pasting a new one below stores it '
      + 'when you continue, before the deployment is recorded.'));
}

function accountResultPanel(wizard) {
  if (!wizard.accountResult) return null;
  const result = objectOf(wizard.accountResult) ?? {};
  const account = objectOf(pick(result, 'account')) ?? result;
  const id = asString(pick(account, 'id', 'account_id')).trim();
  const fingerprint = asString(pick(account, 'secret_fingerprint', 'fingerprint', 'credential_fingerprint')).trim();
  return h('div', { class: 'gpu-applied' },
    h('h3', {}, 'Account stored'),
    kv([
      ['Account id', id || '—'],
      ['Credential', fingerprint ? truncateMiddle(fingerprint, 10, 6) : 'stored; no fingerprint was returned'],
    ]),
    richHint('The token itself is never rendered or read back. Changing it later means submitting the account step again.'));
}

function probePanel(wizard) {
  const repo = asString(draftGet(wizard.draft, 'repo')).trim();
  const probe = objectOf(wizard.probe);
  const busy = Boolean(wizard.busy);
  const probeButton = h('button', {
    class: 'btn',
    type: 'button',
    disabled: busy || !repo,
    title: repo ? null : 'Paste a model repository first.',
    onclick: () => runProbe(wizard, wizard.ctx),
  }, busy ? 'Probing…' : probe ? 'Probe again' : 'Probe repository');

  const parts = [h('h3', {}, 'Repository probe'),
    h('p', { class: 'hint' }, 'The probe reads the repository and its config. It reports the quants that exist and how large the KV pool can be; neither is guessed from the model name.'),
    h('div', { class: 'gpu-actions' }, probeButton)];

  if (wizard.probeError) parts.push(failedEndpoint('POST /api/gpu/probe', wizard.probeError));
  if (probe) {
    const gated = objectOf(pick(probe, 'gated'));
    const arch = objectOf(pick(probe, 'arch'));
    const params = objectOf(pick(probe, 'params'));
    const sha = asString(pick(probe, 'sha')).trim();
    const gatedState = asString(pick(gated ?? {}, 'state')).trim() || (pick(gated ?? {}, 'needs_token') === true ? 'gated' : '—');
    const gatedExplain = asString(pick(gated ?? {}, 'explain')).trim();
    const quants = listOf(pick(probe, 'quants')).map((q) => asString(pick(objectOf(q) ?? {}, 'id'))).filter(Boolean);
    const total = asNumber(pick(params ?? {}, 'total'));
    const paramsSource = asString(pick(params ?? {}, 'source')).trim();
    const agrees = pick(params ?? {}, 'agrees_with_name');
    const rows = [
      ['Repository', asString(pick(probe, 'repo')).trim() || repo],
      ['Revision', asString(pick(probe, 'revision')).trim() || '—'],
      ['Commit', sha ? truncateMiddle(sha, 10, 6) : '—'],
      ['Gated', gatedState],
      ['Parameters', total === null ? '—' : `${paramsShort(total)}${paramsSource ? ` (${paramsSource})` : ''}`],
      ['Architecture', [
        asNumber(pick(arch ?? {}, 'num_hidden_layers', 'numLayers')) !== null ? `${asNumber(pick(arch ?? {}, 'num_hidden_layers', 'numLayers'))} layers` : null,
        asNumber(pick(arch ?? {}, 'num_key_value_heads', 'numKeyValueHeads', 'num_kv_heads')) !== null ? `${asNumber(pick(arch ?? {}, 'num_key_value_heads', 'numKeyValueHeads', 'num_kv_heads'))} KV heads` : null,
        asNumber(pick(arch ?? {}, 'head_dim')) !== null ? `head dim ${asNumber(pick(arch ?? {}, 'head_dim'))}` : null,
      ].filter(Boolean).join(' · ') || '—'],
      ['Max context', asNumber(pick(arch ?? {}, 'max_position_embeddings')) === null ? '—'
        : String(asNumber(pick(arch ?? {}, 'max_position_embeddings')))],
      ['Quants in the repository', quants.length ? quants.join(' · ') : 'none reported'],
    ];
    parts.push(kv(rows));
    if (gatedExplain) parts.push(richHint(gatedExplain));
    if (agrees === false) parts.push(richHint('The parameter count read from the config does not agree with the repository name. Treat the name as a label, not a fact.'));
    const warnings = listOfStrings(pick(probe, 'warnings'));
    if (warnings.length) parts.push(noteList('Probe warnings', warnings));
    const probeErrors = listOf(pick(probe, 'errors'));
    if (probeErrors.length) {
      parts.push(errorBlock({ message: 'The probe reported errors.', details: detailsFromErrors(probeErrors) }));
    }
  } else if (repo) {
    parts.push(h('p', { class: 'hint' }, 'No probe result yet. The quant and KV selectors stay blank until this repository has been probed.'));
  } else {
    parts.push(h('p', { class: 'hint' }, 'The probe needs a repository in `owner/name` form. Paste it above, then run the probe.'));
  }
  return h('div', { class: 'gpu-probe' }, ...parts);
}

function cardPanel(wizard) {
  const gpuId = asString(draftGet(wizard.draft, 'gpu')).trim();
  const platform = selectedPlatform(wizard);
  const gpu = gpuId && platform
    ? listOf(pick(platform, 'gpus')).map(objectOf).filter(Boolean).find((g) => sameText(pick(g, 'id'), gpuId)) ?? null
    : null;
  const parts = [];
  if (gpu) {
    const vram = asNumber(pick(gpu, 'vram_bytes')) ?? (asNumber(pick(gpu, 'vram_gib')) !== null
      ? asNumber(pick(gpu, 'vram_gib')) * 1024 ** 3 : null);
    const perHour = asNumber(pick(gpu, 'price_usd_per_hour', 'usd_per_hour'));
    const perSecond = asNumber(pick(gpu, 'price_usd_per_second', 'usd_per_second'));
    parts.push(h('h3', {}, `${asString(pick(gpu, 'label', 'id'))} from the catalog`));
    parts.push(kv([
      ['VRAM', vram === null ? '—' : bytesShort(vram)],
      ['Price', `${perHour === null ? '—' : `${usd(perHour)}/hour`} · ${perSecond === null ? 'no per-second rate reported' : `${usd(perSecond)}/second`}`],
      ['Free plan', freePlanMarker(gpu).text],
    ]));
    parts.push(provenanceCell(gpu));
    const marker = objectOf(callModel(wizard, 'planMarker', null, wizard.catalog, asString(pick(platform, 'id')),
      { plan: asString(draftGet(wizard.draft, 'plan')).trim(), gpu: gpuId }));
    if (marker && marker.paid) {
      parts.push(h('p', { class: 'gpu-plan-marker' }, chip('(Paid)', 'chip-amber'), h('span', { class: 'hint' }, ` ${asString(marker.provenance)}`)));
    } else if (marker && asString(marker.provenance).trim()) {
      parts.push(h('p', { class: 'hint' }, asString(marker.provenance)));
    }
  } else if (gpuId) {
    parts.push(h('h3', {}, `${gpuId} is not in the catalog`));
    parts.push(h('p', { class: 'hint' }, 'The catalog has no VRAM or price for this card. Nothing is assumed: Modal will reject an id it does not publish, and the bundle says so too.'));
  } else {
    parts.push(h('p', { class: 'hint' }, 'Choose a card to see its published VRAM, its hourly and per-second rate, and whether it is available on the free plan.'));
  }

  const state = objectOf(wizard.quantResult) ?? {};
  const unavailable = listOf(pick(state, 'unavailable')).map(objectOf).filter(Boolean);
  const shipped = listOf(pick(state, 'available')).map(objectOf).filter(Boolean)
    .map((entry) => asString(pick(entry, 'id'))).filter(Boolean);
  const requested = asString(draftGet(wizard.draft, 'requantizeTo')).trim();
  if (requested) {
    const item = unavailable.find((entry) => asString(pick(entry, 'id')) === requested) ?? null;
    const plan = objectOf(pick(item, 'requantize'));
    if (plan) {
      parts.push(requantizePanel(plan, gpuId, requested));
    } else {
      parts.push(h('p', { class: 'hint' },
        `Requantisation to ${requested} is selected, but the setup model reports no recipe for it on this card. Nothing is run by the wizard either way.`));
    }
  } else if (unavailable.length) {
    // One sentence, not one card per catalog quant: the wall of plans was the defect.
    const jobs = unavailable.filter((entry) => objectOf(pick(entry, 'requantize')));
    const illegal = unavailable.filter((entry) => !objectOf(pick(entry, 'requantize')));
    const shippedText = shipped.length
      ? `The repository ships ${shipped.join(', ')}.`
      : 'The probe has not named a quant the repository ships.';
    const jobText = jobs.length
      ? `The catalog names ${jobs.length} other quantisation${jobs.length === 1 ? '' : 's'} the repository does not ship; each is a separate multi-hour GPU job, not something this flow does. Choose one under "Requantise to (optional)" above to see its recipe.`
      : 'No other catalog quantisation can be produced by requantisation here.';
    parts.push(h('p', { class: 'hint' }, `${shippedText} ${jobText}`));
    if (illegal.length) {
      parts.push(h('p', { class: 'hint' },
        `${illegal.map((entry) => asString(pick(entry, 'id'))).join(', ')} ${illegal.length === 1 ? 'is shipped but cannot run on this card' : 'are shipped but cannot run on this card'}, so requantising to the same id would not help.`));
    }
  }
  if (!parts.length) return null;
  return h('div', { class: 'gpu-card-facts' }, ...parts);
}

function requantizePanel(plan, gpuId, requestedId) {
  const requested = asString(pick(plan, 'requested')).trim() || requestedId || 'the requested quant';
  const reason = asString(pick(plan, 'unavailable_reason', 'reason')).trim();
  const tool = asString(pick(plan, 'tool')).trim();
  const minutes = asNumber(pick(plan, 'estimated_minutes'));
  const range = minutesRange(pick(plan, 'estimated_minutes_range'), minutes);
  const vram = asNumber(pick(plan, 'requires_vram_bytes'));
  const extra = asNumber(pick(plan, 'requires_extra_vram_bytes'));
  const hostRam = asNumber(pick(plan, 'requires_host_ram_bytes'));
  const disk = asNumber(pick(plan, 'requires_disk_bytes'));
  const feasible = pick(plan, 'feasible_on_gpu');
  const paths = listOf(pick(plan, 'paths')).map(objectOf).filter(Boolean);

  const facts = [];
  if (tool) facts.push(['Tool', tool]);
  facts.push(['Estimated time', range]);
  if (vram !== null) facts.push(['VRAM needed', bytesShort(vram)]);
  if (extra !== null && extra > 0) facts.push(['Extra VRAM', bytesShort(extra)]);
  if (hostRam !== null) facts.push(['Host RAM needed', bytesShort(hostRam)]);
  if (disk !== null) facts.push(['Disk needed', bytesShort(disk)]);
  facts.push(['Feasible on this card', feasible === true ? 'yes' : feasible === false ? 'no' : 'not stated']);

  const parts = [
    h('h3', {}, `Requantisation: ${requested} is not in the repository`),
    reason ? richHint(reason) : null,
    kv(facts),
    richHint('This is not free and not instant: it is a separate GPU run that produces a new checkpoint. '
      + 'Manarouter shows the recipe and the command; it does not run the quantiser for you.'),
  ];

  const notes = listOfStrings(pick(plan, 'note'));
  if (!notes.length) {
    const single = asString(pick(plan, 'note')).trim();
    if (single) notes.push(single);
  }
  if (notes.length) parts.push(noteList('What the recipe assumes', notes));

  if (paths.length) {
    parts.push(h('h4', {}, 'Paths the recipe offers'));
    for (const path of paths) {
      const steps = listOfStrings(pick(path, 'steps'));
      const pathParts = [
        h('div', { class: 'gpu-inline-label' }, asString(pick(path, 'label', 'path')) || '—',
          asString(pick(path, 'quality')).trim() ? h('span', { class: 'hint' }, ` · ${asString(pick(path, 'quality'))}`) : null),
        h('p', { class: 'hint' }, asString(pick(path, 'produces_note', 'produces')).trim() || '—'),
        kv([
          ['Estimated time', minutesRange(pick(path, 'estimated_minutes_range'), asNumber(pick(path, 'estimated_minutes')))],
          ['VRAM needed', bytesShort(pick(path, 'requires_vram_bytes'))],
          ['Verified for this architecture', pick(path, 'verified_for_this_architecture') === true ? 'yes'
            : pick(path, 'verified_for_this_architecture') === false ? 'no — the recipe is unverified here' : 'not stated'],
        ]),
      ];
      if (steps.length) pathParts.push(h('ol', { class: 'gpu-requant-steps' }, ...steps.map((s) => h('li', {}, ...inlineNodes(s)))));
      parts.push(h('div', { class: 'gpu-requant-path' }, ...pathParts.filter(Boolean)));
    }
  }

  const serve = asString(pick(plan, 'serve_command')).trim();
  if (serve) parts.push(h('p', { class: 'mono gpu-requant-note' }, serve));
  return h('div', { class: 'gpu-requant' }, ...parts.filter(Boolean));
}

function sizingPanel(wizard, ctx) {
  if (!wizard.probe) {
    return h('div', { class: 'gpu-blank' },
      h('h3', {}, 'Sizing needs a probe'),
      hint('The KV pool is computed from the architecture the probe read. Without a probe there is nothing to compute, so this panel does not show an invented pool size.'),
      h('div', { class: 'gpu-actions' }, ghostButton('Go to the model step', () => goToStep(wizard, 'model'))));
  }
  const sizing = objectOf(wizard.sizing);
  if (!sizing) return h('div', { class: 'gpu-blank' }, hint('The sizing model returned no result. Nothing was substituted.'));

  const method = asString(pick(sizing, 'method')).trim();
  const parts = [h('h3', {}, 'Derived sizing')];
  if (method === 'unavailable') {
    parts.push(h('p', { class: 'gpu-unavailable' }, `The KV pool is not estimated: ${asString(pick(sizing, 'reason')).trim() || 'the model gave no reason.'}`));
    const missing = listOfStrings(pick(sizing, 'missing'));
    if (missing.length) {
      parts.push(h('div', { class: 'gpu-unavailable-list' },
        h('h4', {}, 'What is missing'),
        h('ul', {}, ...missing.map((m) => h('li', {}, ...inlineNodes(m))))));
    }
    parts.push(richHint('Unavailable is not zero. The deployment can still be recorded, but the view will not pretend it knows a pool size.'));
    return h('div', { class: 'gpu-sizing' }, ...parts);
  }

  const pool = asNumber(pick(sizing, 'kv_pool_tokens'));
  const poolSource = asString(pick(sizing, 'kv_pool_tokens_source')).trim();
  const perToken = asNumber(pick(sizing, 'kv_bytes_per_token'));
  const perTokenBasis = asString(pick(sizing, 'kv_bytes_per_token_basis')).trim();
  const effective = asNumber(pick(sizing, 'max_num_seqs_effective'));
  const effectiveBasis = asString(pick(sizing, 'max_num_seqs_effective_basis')).trim();
  const maxLen = asNumber(pick(sizing, 'max_model_len'));
  const confidence = asString(pick(sizing, 'confidence')).trim();
  const delta = asNumber(pick(sizing, 'delta_vs_measurement_pct'));
  const measured = objectOf(pick(sizing, 'measured_reference'));

  parts.push(kv([
    ['KV pool', pool === null ? '—' : `${formatCompact(pool)} tokens`],
    ['Pool source', poolSource || 'not reported'],
    ['KV per token', perToken === null ? '—' : `${formatCompact(perToken)} bytes`],
    ['Per-token basis', perTokenBasis || '—'],
    ['Max model length', maxLen === null ? '—' : String(maxLen)],
    ['Effective simultaneous sessions', effective === null ? '—' : String(effective)],
    ['Basis', effectiveBasis || '—'],
    ['Method', `${method || '—'} · confidence ${confidence || '—'}`],
  ]));
  parts.push(richHint('The analytic pool is an estimate. vLLM\'s startup line "GPU KV cache size: N tokens" is authoritative — read it back and override the provider\'s pool with it.'));

  const sessions = listOf(pick(sizing, 'simultaneous_sessions_at')).map(objectOf).filter(Boolean);
  if (sessions.length) {
    parts.push(h('h4', {}, 'Simultaneous sessions by context length'));
    parts.push(dataTable([{ label: 'Context (tokens)', num: true }, { label: 'Sessions', num: true }],
      sessions.map((s) => h('tr', {},
        h('td', { class: 'num' }, asNumber(pick(s, 'context_len', 'context')) === null ? '—' : String(asNumber(pick(s, 'context_len', 'context')))),
        h('td', { class: 'num' }, asNumber(pick(s, 'sessions')) === null ? '—' : String(asNumber(pick(s, 'sessions'))))))));
  }

  if (measured) {
    parts.push(kv([
      ['Measured reference', `${asString(pick(measured, 'model')).trim() || '—'} on ${asString(pick(measured, 'gpu')).trim() || '—'}`],
      ['Measured tokens', asNumber(pick(measured, 'kv_pool_tokens')) === null ? '—' : `${formatCompact(asNumber(pick(measured, 'kv_pool_tokens')))} tokens`],
      ['Delta vs measurement', delta === null ? '—' : `${delta > 0 ? '+' : ''}${delta.toFixed(1)}%`],
      ['Delta at usable VRAM', asNumber(pick(sizing, 'delta_at_usable_vram_pct')) === null ? '—' : `${asNumber(pick(sizing, 'delta_at_usable_vram_pct'))}%`],
    ]));
  } else {
    parts.push(h('p', { class: 'hint' }, 'No measurement of this model on this card is recorded, so there is no measured delta to check the estimate against. The vLLM startup line remains the authority.'));
  }

  const assumptions = listOfStrings(pick(sizing, 'assumptions'));
  if (assumptions.length) parts.push(noteList('What this estimate assumes', assumptions));
  const warnings = listOfStrings(pick(sizing, 'warnings'));
  if (warnings.length) parts.push(noteList('Warnings', warnings, 'gpu-caveat'));
  return h('div', { class: 'gpu-sizing' }, ...parts);
}

function reviewPanel(wizard) {
  const parts = [];
  if (wizard.bundleError) parts.push(failedEndpoint('panel/gpu-setup-model.js deploymentBundle()', wizard.bundleError));
  if (wizard.applyError) parts.push(failedEndpoint('POST /api/gpu/apply (create-deployment)', wizard.applyError));
  const platform = selectedPlatform(wizard);
  parts.push(h('h3', {}, 'The bundle'));
  if (wizard.bundle) {
    parts.push(bundlePanel(wizard.bundle, platform, { honesty: false }));
  } else {
    parts.push(h('div', { class: 'gpu-blank' }, hint('The deployment bundle has not been generated yet. It is generated from the draft; nothing is posted by rendering it.')));
  }

  const payload = objectOf(callModel(wizard, 'applyPayload', null, wizard.draft, wizard.sizing));
  if (payload) {
    const dep = objectOf(pick(payload, 'deployment')) ?? {};
    parts.push(h('h3', {}, 'The request Manarouter will record'));
    parts.push(kv([
      ['Action', asString(pick(payload, 'action'))],
      ['Account', asString(pick(payload, 'account_id')) || '—'],
      ['Repository', asString(pick(dep, 'repo')) || '—'],
      ['Card', `${asString(pick(dep, 'gpu')) || '—'} × ${asNumber(pick(dep, 'gpu_count')) ?? '—'}`],
      ['Weight quant', asString(pick(dep, 'weight_quant')) || '—'],
      ['KV cache dtype', asString(pick(dep, 'kv_cache_dtype')) || '—'],
      ['Mode', asString(pick(dep, 'mode')) || '—'],
      ['Endpoint URL', asString(pick(dep, 'base_url')) || '—'],
    ]));
    parts.push(richHint('The account token is not part of this request: the account was stored separately before any model was chosen.'));
  }
  return h('div', { class: 'gpu-review' }, ...parts.filter(Boolean));
}

// --- interactions ---------------------------------------------------------------------------

function goToStep(wizard, stepId) {
  if (!stepId || wizard.busy || stepId === wizard.current) return;
  const steps = modelSteps(wizard);
  const target = stepIndexOf(steps, stepId);
  const here = stepIndexOf(steps, wizard.current);
  if (target < 0) return;
  if (target > here) {
    if (!validateCurrent(wizard)) return;
    wizard.maxVisited = Math.max(wizard.maxVisited, target);
  }
  setupGo(wizard, setupHref(stepId));
}

function goPrevious(wizard) {
  const previous = stepIdOf(callModel(wizard, 'prevStep', null, wizard.draft, wizard.current));
  if (previous) setupGo(wizard, setupHref(previous));
}

function nextStepId(wizard) {
  return stepIdOf(callModel(wizard, 'nextStep', null, wizard.draft, wizard.current));
}

async function advance(wizard, ctx) {
  if (wizard.busy) return;
  if (!validateCurrent(wizard)) return;
  if (wizard.current === 'account') {
    const stored = await storeAccount(wizard, ctx);
    if (!stored) return;
  }
  if (wizard.current === 'review') {
    await submitDeployment(wizard, ctx, { alreadyValidated: true });
    return;
  }
  const next = nextStepId(wizard);
  if (!next) {
    wizard.callProblems.push({ name: 'nextStep', message: `nextStep() returned no step after ${wizard.current}; the flow cannot advance.` });
    paintSetup(wizard, wizard.mount, ctx, wizard.current);
    return;
  }
  const steps = modelSteps(wizard);
  wizard.maxVisited = Math.max(wizard.maxVisited, stepIndexOf(steps, next));
  setupGo(wizard, setupHref(next));
}

/**
 * Store a token pasted into the model step, and answer the id a probe or deployment should name.
 *
 * `undefined` means the write failed and the caller must stop; `null` means there is no token to
 * name (a public repository); a string is the id to send. The value is posted once and dropped:
 * it is never put back into the draft, and `hfTokenNew` is cleared so a second Continue cannot
 * write it twice.
 */
async function ensureHfToken(wizard, ctx) {
  const payload = objectOf(callModel(wizard, 'hfTokenApplyPayload', null, wizard.draft));
  const chosen = asString(draftGet(wizard.draft, 'hfTokenId')).trim();
  if (!payload) return chosen || null;
  wizard.busy = true;
  paintSetup(wizard, wizard.mount, ctx, wizard.current);
  try {
    const result = await api.post('/api/gpu/apply', payload);
    const token = objectOf(pick(objectOf(result) ?? {}, 'token')) ?? {};
    const id = asString(pick(token, 'id')).trim()
      || asString(pick(objectOf(pick(payload, 'token')) ?? {}, 'id')).trim();
    draftSet(wizard.draft, 'hfTokenNew', '');
    draftSet(wizard.draft, 'hfTokenNewLabel', '');
    draftSet(wizard.draft, 'hfTokenId', id);
    // The recorded list just changed, so the selector must see the new entry without a reload.
    wizard.hfTokens = [...wizard.hfTokens.filter((t) => t.id !== id), normaliseHfToken({ ...token, id })];
    wizard.dirty = true;
    if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success(`HuggingFace token ${id} stored in the vault.`);
    return id;
  } catch (err) {
    wizard.accountError = err;
    if (ctx && typeof ctx.toast?.error === 'function') ctx.toast.error('The HuggingFace token was not stored', err);
    return undefined;
  } finally {
    wizard.busy = false;
    if (wizard.mount) paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  }
}

async function storeAccount(wizard, ctx) {
  const built = callModel(wizard, 'accountApplyPayload', null, wizard.draft);
  if (built === null) {
    // Reusing a recorded account: the step names one and writes nothing. Posting it again would
    // rewrite a credential the operator already stored.
    wizard.accountError = null;
    return true;
  }
  const payload = objectOf(built);
  if (!payload) {
    wizard.accountError = new Error(
      'panel/gpu-setup-model.js exports no accountApplyPayload(), so the account step cannot be posted. Nothing was sent.');
    paintSetup(wizard, wizard.mount, ctx, wizard.current);
    return false;
  }
  const account = objectOf(pick(payload, 'account')) ?? payload;
  const signature = JSON.stringify([
    asString(pick(account, 'id')).trim(),
    asString(pick(account, 'platform')).trim(),
    asString(pick(account, 'plan')).trim(),
    asString(pick(account, 'token_id')).trim(),
    asString(pick(account, 'token_secret')),
    asString(pick(account, 'workspace')),
  ]);
  if (wizard.accountSignature === signature) return true;

  wizard.busy = true;
  wizard.accountError = null;
  paintSetup(wizard, wizard.mount, ctx, wizard.current);
  try {
    const result = await api.post('/api/gpu/apply', payload);
    wizard.accountSignature = signature;
    wizard.accountResult = objectOf(result) ?? { account };
    wizard.dirty = true;
    if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('Account stored in the vault.');
    return true;
  } catch (err) {
    wizard.accountError = err;
    if (ctx && typeof ctx.toast?.error === 'function') ctx.toast.error('The account was not stored', err);
    return false;
  } finally {
    wizard.busy = false;
    if (wizard.mount) paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  }
}

async function runProbe(wizard, ctx) {
  if (wizard.busy) return;
  const repo = asString(draftGet(wizard.draft, 'repo')).trim();
  if (!repo) {
    if (ctx && typeof ctx.toast?.warning === 'function') ctx.toast.warning('Paste a model repository first.');
    return;
  }
  const tokenId = await ensureHfToken(wizard, ctx);
  if (tokenId === undefined) return;
  const body = {
    repo,
    revision: asString(draftGet(wizard.draft, 'revision')).trim(),
    account_id: asString(draftGet(wizard.draft, 'accountId')).trim(),
    // The token is named by id, not by account: a probe on a gated repo may run before any account
    // exists, and one token can serve every account.
    use_hf_token: !tokenId && boolOf(callModel(wizard, 'requiresHfToken', false, wizard.probe)),
  };
  if (tokenId) body.hf_token_id = tokenId;
  wizard.busy = true;
  wizard.probeError = null;
  paintSetup(wizard, wizard.mount, ctx, wizard.current);
  try {
    const result = await api.post('/api/gpu/probe', body);
    wizard.probe = objectOf(result) ?? {};
    const merged = callModel(wizard, 'applyProbe', wizard.draft, wizard.draft, wizard.probe, wizard.catalog);
    if (merged && typeof merged === 'object') wizard.draft = merged;
    draftSet(wizard.draft, 'probe', wizard.probe);
    wizard.sizing = null;
    wizard.bundle = null;
    wizard.validation = null;
    if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('Repository probed.');
  } catch (err) {
    wizard.probeError = err;
    if (ctx && typeof ctx.toast?.error === 'function') ctx.toast.error('The repository could not be probed', err);
  } finally {
    wizard.busy = false;
    if (wizard.mount) paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  }
}

async function submitDeployment(wizard, ctx, { alreadyValidated = false } = {}) {
  if (wizard.busy) return;
  if (!alreadyValidated && !validateCurrent(wizard)) return;
  wizard.busy = true;
  wizard.applyError = null;
  paintSetup(wizard, wizard.mount, ctx, wizard.current);
  try {
    refreshSizing(wizard);
    const tokenId = await ensureHfToken(wizard, ctx);
    if (tokenId === undefined) return;
    if (tokenId) draftSet(wizard.draft, 'hfTokenId', tokenId);
    refreshBundle(wizard);
    const payload = objectOf(callModel(wizard, 'applyPayload', null, wizard.draft, wizard.sizing));
    if (!payload) {
      throw new Error('panel/gpu-setup-model.js exports no applyPayload(), so no deployment request could be built. Nothing was sent.');
    }
    const result = await api.post('/api/gpu/apply', payload);
    wizard.applied = objectOf(result) ?? { ok: true };
    wizard.dirty = false;
    draftSet(wizard.draft, 'tokenSecret', '');
    draftSet(wizard.draft, 'hfTokenNew', '');
    draftSet(wizard.draft, 'hfTokenNewLabel', '');
    if (ctx && typeof ctx.toast?.success === 'function') {
      ctx.toast.success('Deployment recorded. Run the command below to bring it up.');
    }
  } catch (err) {
    wizard.applyError = err;
    if (ctx && typeof ctx.toast?.error === 'function') ctx.toast.error('The deployment was not recorded', err);
  } finally {
    wizard.busy = false;
    if (wizard.mount) paintSetup(wizard, wizard.mount, wizard.ctx, wizard.current);
  }
}

function renderCallProblems(wizard) {
  return h('div', { class: 'gpu-failed', role: 'status' },
    h('h3', {}, 'The setup model did not answer'),
    h('p', { class: 'hint' }, 'These are gaps in the view-model interface, not operator mistakes. Nothing was substituted.'),
    h('ul', { class: 'gpu-notes' }, ...wizard.callProblems.map((p) => h('li', { class: 'mono' }, p.message))));
}

function appliedBlock(wizard, ctx) {
  const result = objectOf(wizard.applied) ?? {};
  const dep = objectOf(pick(result, 'deployment')) ?? result;
  const providerId = asString(pick(result, 'provider_id', 'providerId', 'id')).trim()
    || asString(pick(dep, 'provider_id', 'providerId', 'id')).trim();
  const parts = [
    h('h3', {}, 'Recorded in Manarouter'),
    kv([
      ['Provider id', providerId || '—'],
      ['Repository', asString(pick(dep, 'repo')).trim() || asString(draftGet(wizard.draft, 'repo'))],
      ['Card', asString(pick(dep, 'gpu')).trim() || asString(draftGet(wizard.draft, 'gpu'))],
    ]),
    richHint('This is a record, not a running container. Run the exact command in the bundle above. Modal publishes no deployment REST API, so that command is the deployment.'),
    h('div', { class: 'gpu-actions' }, button('Back to GPU rentals', () => {
      wizard.dirty = false;
      ctxNavigate('#/gpu-rentals');
    }, { className: 'btn btn-primary' })),
  ];
  if (wizard.applyError) parts.push(failedEndpoint('POST /api/gpu/apply', wizard.applyError));
  return h('div', { class: 'gpu-applied' }, ...parts.filter(Boolean));
}

function setupDestructiveConfirm(ctx, opts) {
  if (typeof ctx?.confirm !== 'function') return Promise.resolve(false);
  return Promise.resolve(ctx.confirm(opts)).then(Boolean, () => false);
}

async function discardSetup(wizard, ctx) {
  const leave = await setupDestructiveConfirm(ctx, {
    title: 'Discard this deployment setup?',
    message: 'The draft is discarded. An account that was already stored stays in the vault; this does not delete it.',
    confirmLabel: 'Discard setup',
    cancelLabel: 'Keep editing',
    danger: true,
  });
  if (!leave) return;
  retractSetupGuard(wizard, ctx);
  setupSession = null;
  if (ctx && typeof ctx.toast?.info === 'function') ctx.toast.info('Setup discarded.');
  ctxNavigate('#/gpu-rentals');
}

async function leaveSetup(wizard, ctx) {
  if (!wizard.dirty) {
    retractSetupGuard(wizard, ctx);
    ctxNavigate('#/gpu-rentals');
    return;
  }
  const leave = await setupDestructiveConfirm(ctx, LEAVE_CONFIRM);
  if (!leave) return;
  retractSetupGuard(wizard, ctx);
  setupSession = null;
  ctxNavigate('#/gpu-rentals');
}

// ---------------------------------------------------------------------------
// The page's three actions.
//
// "Deploy model", "Add Modal account" and "Add HuggingFace token" are the whole page: an account
// and a token are things an operator records once and reuses, and a deployment is the thing they
// record repeatedly. The step wizard still exists behind #/gpu-rentals/new/<step> for a first-time
// operator who wants to be walked through it, but nothing on the page routes through it any more.
//
// The three collections are independent on purpose. One account may host several deployments; one
// model on one card may be recorded under several accounts; a token is not scoped to an account at
// all, and five accounts may share one token. Nothing here assumes counts match.
// ---------------------------------------------------------------------------

/** The root the dialogs are appended to (app.js owns it) — the body is the honest fallback. */
function dialogRoot() {
  return document.getElementById('dialog-root') ?? document.body;
}

/** Read the catalog and the recorded rentals into a wizard, or throw the catalog's failure. */
async function loadWizardSources(wizard) {
  const [catalogResult, rentalsResult] = await Promise.allSettled([
    api.get('/api/gpu/catalog'),
    api.get('/api/gpu/rentals'),
  ]);
  if (catalogResult.status === 'rejected') throw catalogResult.reason;
  wizard.catalog = objectOf(catalogResult.value) ?? {};
  const rentals = rentalsResult.status === 'fulfilled' ? objectOf(rentalsResult.value) : null;
  wizard.rentalsError = rentalsResult.status === 'rejected' ? rentalsResult.reason : null;
  wizard.accounts = listOf(pick(rentals ?? {}, 'accounts', 'rental_accounts')).map(normaliseAccount);
  wizard.hfTokens = listOf(pick(rentals ?? {}, 'hf_tokens', 'huggingface_tokens')).map(normaliseHfToken);
}

/** Load the model module for a dialog wizard, or null when it will not load. */
async function ensureWizardModel(wizard) {
  if (wizard.mod && typeof wizard.mod.stepList === 'function') return wizard.mod;
  try {
    wizard.mod = await import('./gpu-setup-model.js');
  } catch (err) {
    wizard.modelError = err;
    return null;
  }
  return wizard.mod;
}

/** One validated field error list, as the model reports it, for every step at once. */
function wizardProblems(wizard, stepIds) {
  const problems = [];
  for (const stepId of stepIds) {
    const raw = callModel(wizard, 'validateStep', { ok: true, problems: [], errors: [] },
      wizard.draft, stepId, wizard.catalog, wizard.accounts);
    const norm = normalizeValidation(raw);
    for (const p of norm.problems) problems.push({ step: stepId, field: p.field, message: p.message });
    for (const e of norm.errors) {
      problems.push({ step: stepId, field: e?.field ?? null, message: e?.message ?? String(e) });
    }
  }
  return problems;
}

/** The label a field descriptor carries, for naming a problem in the summary list. */
function fieldLabel(wizard, name) {
  if (!name) return null;
  for (const step of modelSteps(wizard)) {
    for (const desc of listOf(step.fields)) {
      if (asString(pick(desc, 'name')) === name) return asString(pick(desc, 'label')) || name;
    }
  }
  return name;
}

/** Apply a fit suggestion to the draft; the caller repaints. */
function applySuggestion(wizard, suggestion) {
  const field = asString(pick(suggestion, 'field')).trim();
  if (!field) return;
  draftSet(wizard.draft, field, pick(suggestion, 'value'));
  wizard.sizing = null;
  wizard.bundle = null;
}

const DEPLOY_STEP_IDS = Object.freeze(['platform', 'account', 'model', 'card', 'sizing']);

/** The account a deployment names is the account it bills through; everything else follows. */
function syncAccountToDraft(wizard) {
  const d = wizard.draft;
  const accounts = listOf(wizard.accounts).map(objectOf).filter(Boolean);
  const platformId = asString(draftGet(d, 'platform')).trim();
  const chosenId = asString(draftGet(d, 'accountId')).trim();
  const chosen = accounts.find((a) => sameText(pick(a, 'id'), chosenId)) ?? null;
  // A recorded account belongs to a platform; naming one on the wrong platform would derive an
  // endpoint URL for a host the account cannot deploy to.
  if (chosen && platformId && !sameText(pick(chosen, 'platform'), platformId)) {
    draftSet(d, 'accountId', '');
    return;
  }
  if (!chosen) return;
  // The workspace is the account's, not the deployment's: it is half of every URL the account
  // publishes, so the form must not ask for it a second time and cannot disagree with it.
  const workspace = asString(pick(chosen, 'workspace')).trim();
  if (workspace) draftSet(d, 'workspace', workspace);
  const plan = asString(pick(chosen, 'plan')).trim();
  if (plan) draftSet(d, 'plan', plan);
}

/** The fit verdict, and what to change when it does not fit. */
function deployFitBlock(wizard) {
  const problems = wizardProblems(wizard, DEPLOY_STEP_IDS);
  if (problems.length) {
    return {
      ok: false,
      el: h('div', { class: 'gpu-deploy-fit' },
        errorBlock({
          message: 'This deployment is not complete yet.',
          details: problems.map((p) => ({ field: fieldLabel(wizard, p.field), message: p.message })),
        })),
    };
  }
  const report = objectOf(callModel(wizard, 'fitReport', null, wizard.draft, wizard.sizing, wizard.catalog));
  if (!report) {
    return {
      ok: false,
      el: h('div', { class: 'gpu-deploy-fit' },
        errorBlock({ message: 'The fit check is unavailable: gpu-setup-model.js did not return a report.' })),
    };
  }
  if (report.ok !== true) {
    const suggestions = listOf(report.suggestions);
    // An unestimated pool is not a refusal: saying "does not fit" would claim a measurement the
    // panel never made, and no suggestion can be proven sufficient without that measurement. The
    // deployment is still not recordable, which is why both verdicts return `ok: false`.
    const known = report.known !== false;
    return {
      ok: false,
      el: h('div', { class: 'gpu-deploy-fit' },
        errorBlock({
          message: known
            ? 'This does not fit on the chosen card.'
            : 'Whether this deployment fits cannot be checked yet.',
          details: listOf(report.blockers).map((b) => ({ field: null, message: asString(pick(objectOf(b) ?? {}, 'message')) })),
        }),
        h('p', { class: 'hint' }, known
          ? 'Each of these changes is one the fit check re-ran and found sufficient; nothing else is suggested.'
          : 'Nothing is recorded until the pool can be estimated; the blocker above names the figure that is missing.'),
        h('div', { class: 'gpu-actions' }, ...suggestions.map((s) => {
          const label = asString(pick(objectOf(s) ?? {}, 'label')) || `Set ${asString(pick(s, 'field'))} to ${asString(pick(s, 'value'))}`;
          const detail = asString(pick(objectOf(s) ?? {}, 'detail'));
          return ghostButton(label, () => { applySuggestion(wizard, s); wizard.repaint(); }, detail || null);
        }))),
    };
  }
  const fit = objectOf(report.fit) ?? {};
  const rows = [
    ['Card', `${asString(pick(fit, 'gpu')) || '—'}${asNumber(pick(fit, 'gpu_count')) > 1 ? ` ×${asNumber(pick(fit, 'gpu_count'))}` : ''}`],
    ['Mode', asString(pick(fit, 'mode')) === 'batch'
      ? `batch of ${asString(pick(wizard.draft, 'batchSize'))} ${pick(wizard.draft, 'batchFill') === 'timeout' ? `(ships after ${asString(pick(wizard.draft, 'batchTimeoutSecs'))}s if not full)` : '(waits until full)'}`
      : `stream, ${asString(pick(wizard.draft, 'sessions'))} session${asNumber(pick(wizard.draft, 'sessions')) === 1 ? '' : 's'}`],
    ['KV pool', asNumber(pick(fit, 'pool')) === null ? '—' : `${formatCompact(asNumber(pick(fit, 'pool')))} tokens`],
    ['Context', asNumber(pick(fit, 'max_model_len')) === null ? '—' : `${asNumber(pick(fit, 'max_model_len'))} tokens`],
    ['Sessions at that context', asNumber(pick(fit, 'sessions_at_max_len')) === null ? '—' : String(asNumber(pick(fit, 'sessions_at_max_len')))],
    ['Endpoint', callModel(wizard, 'modalBaseUrl', '', wizard.draft) || 'derived once a card and account are chosen'],
  ];
  return {
    ok: true,
    el: h('div', { class: 'gpu-deploy-fit gpu-deploy-fit-ok' },
      h('h3', {}, 'It fits'),
      kv(rows),
      h('p', { class: 'hint' },
        'The sizing is an estimate from the probed architecture unless the catalog records a measurement for this card; vLLM’s startup line is the authority.')),
  };
}

/** The body of the deploy window: every step at once, then the verdict and the submit. */
function paintDeployWindow(wizard, body, ctx, close) {
  syncAccountToDraft(wizard);
  refreshSizing(wizard);
  body.replaceChildren();

  if (wizard.modelError) {
    body.append(missingSetupModelBlock(wizard.modelError));
    return;
  }
  if (!wizard.accounts.length) {
    body.append(
      h('p', { class: 'hint' },
        'No Modal account is recorded yet. A deployment bills through an account, so one has to exist before a model can be recorded.'),
      h('div', { class: 'gpu-actions' }, button('Add a Modal account', async () => {
        close(false);
        await openAccountDialog(wizard.view, ctx);
      }, { className: 'btn btn-primary' })));
    return;
  }

  for (const step of modelSteps(wizard)) {
    if (!DEPLOY_STEP_IDS.includes(asString(pick(step, 'id')))) continue;
    const fields = listOf(pick(step, 'fields'))
      .filter((desc) => asString(pick(objectOf(desc) ?? {}, 'name')) !== 'accountMode')
      .map((desc) => fieldRow(wizard, desc))
      .filter(Boolean);
    const extras = [];
    if (asString(pick(step, 'id')) === 'model') {
      extras.push(probePanel(wizard));
      if (asString(draftGet(wizard.draft, 'hfTokenId')).trim() || objectOf(wizard.probe)) {
        extras.push(hfTokensPanel(wizard));
      }
    }
    if (!fields.length && !extras.length) continue;
    body.append(h('section', { class: 'gpu-deploy-section' },
      h('h3', {}, asString(pick(step, 'title')) || asString(pick(step, 'id'))),
      h('p', { class: 'hint' }, asString(pick(step, 'hint'))),
      ...fields, ...extras));
  }

  if (wizard.busy) body.append(h('div', { class: 'toolbar' }, spinner(), h('span', { class: 'hint' }, 'Working…')));
  if (wizard.probeError) body.append(failedEndpoint('POST /api/gpu/probe', wizard.probeError));
  if (wizard.applyError) body.append(failedEndpoint('POST /api/gpu/apply', wizard.applyError));

  const fit = deployFitBlock(wizard);
  body.append(fit.el);
  const ready = fit.ok && !wizard.busy;

  body.append(formActions(
    ghostButton('Cancel', () => close(false)),
    button(wizard.busy ? 'Recording…' : 'Record deployment', () => submitDeployWindow(wizard, ctx, body, close), {
      className: 'btn btn-primary',
      title: ready ? 'Record this deployment and print the command that brings it up' : 'Fix the problems above first',
      disabled: !ready,
    }),
  ));
}

/** POST the deployment, then replace the window with what was recorded and how to deploy it. */
async function submitDeployWindow(wizard, ctx, body, close) {
  if (wizard.busy) return;
  wizard.applyError = null;
  wizard.busy = true;
  wizard.repaint();
  try {
    // A pasted token is written before the deployment that names it, so a failure here leaves no
    // deployment pointing at a token that was never stored.
    const tokenId = await ensureHfToken(wizard, ctx);
    if (tokenId === undefined) return;
    refreshSizing(wizard);
    refreshBundle(wizard);
    const payload = callModel(wizard, 'applyPayload', null, wizard.draft, wizard.sizing);
    const response = await api.post('/api/gpu/apply', payload);
    wizard.applied = objectOf(response) ?? {};
    draftSet(wizard.draft, 'hfTokenNew', '');
    wizard.dirty = false;
    paintDeployResult(wizard, body, ctx, close);
    if (ctx && typeof ctx.toast?.success === 'function') {
      ctx.toast.success('Deployment recorded. Run the command to bring it up.');
    }
    const view = wizard.view;
    if (view && typeof view.refresh === 'function') await view.refresh(true);
  } catch (err) {
    wizard.applyError = err;
  } finally {
    wizard.busy = false;
    if (!wizard.applied) wizard.repaint();
  }
}

/** What the record now is: the provider id, the endpoint, and the command that deploys it. */
function paintDeployResult(wizard, body, ctx, close) {
  body.replaceChildren();
  const applied = objectOf(wizard.applied) ?? {};
  const providerId = asString(pick(applied, 'provider_id')).trim();
  const bundle = objectOf(wizard.bundle);
  const filename = asString(pick(bundle ?? {}, 'filename')).trim();
  const command = asString(pick(bundle ?? {}, 'command')).trim();
  const baseUrl = asString(pick(bundle ?? {}, 'base_url')).trim()
    || callModel(wizard, 'modalBaseUrl', '', wizard.draft) || '';

  body.append(
    h('h3', {}, 'Recorded'),
    h('p', { class: 'hint' },
      'The deployment is in the config. Modal publishes no deployment API, so this window cannot bring it up: the command below is the deployment, and it prints the endpoint when it finishes.'),
    kv([
      ['Provider id', providerId || '—'],
      ['App', callModel(wizard, 'modalAppName', '', wizard.draft.accountId, wizard.draft.repo,
        wizard.draft.mode, wizard.draft.gpu, wizard.draft.gpuCount)],
      ['Endpoint', baseUrl || 'printed by `modal deploy`'],
      ['Account', asString(pick(applied, 'account_id')) || asString(draftGet(wizard.draft, 'accountId'))],
      ['HuggingFace token', asString(draftGet(wizard.draft, 'hfTokenId')) || 'none — the repository is public'],
    ]),
  );
  if (command) {
    body.append(
      h('div', { class: 'gpu-deploy-command' },
        h('div', { class: 'toolbar' }, h('span', { class: 'hint' }, filename || 'modal_app.py'), copyButton(command)),
        h('pre', { class: 'code' }, command)),
    );
  } else if (wizard.bundleError) {
    body.append(failedEndpoint('GET /api/gpu/bundle', wizard.bundleError));
  }
  body.append(h('p', { class: 'hint' },
    'A gated repository also needs its token mounted in the container: `modal deploy` reads the Modal secret named `manarouter-hf`. '
    + 'The recorded token id says which token that secret must hold; this file never carries the secret itself.'));
  body.append(formActions(button('Done', () => close(true), { className: 'btn btn-primary' })));
}

/** Open the deploy window.
 *
 * `presetAccountId`, when given, is the account the window starts from — the per-account "New
 * deployment" shortcut uses it so the operator does not re-pick the account they just clicked
 * from. It only applies when that account is on the platform the window opens with; otherwise the
 * window falls back to the first recorded account, exactly as the toolbar entry does. */
async function openDeployDialog(view, ctx, presetAccountId) {
  const wizard = freshWizard();
  wizard.view = view;
  const root = dialogRoot();
  const done = contentDialog(root, 'Deploy a model', (body, close) => {
    body.append(h('div', { class: 'toolbar' }, spinner(), h('span', { class: 'hint' }, 'Reading the catalog…')));
    wizard.repaint = () => paintDeployWindow(wizard, body, ctx, close);
    wizard.mount = body;
    (async () => {
      const mod = await ensureWizardModel(wizard);
      if (!mod) { wizard.repaint(); return; }
      try {
        await loadWizardSources(wizard);
      } catch (err) {
        body.replaceChildren(errorBlock({
          message: 'The GPU catalog could not be read, so no card or price can be offered.',
          details: [{ field: null, message: String(err?.message ?? err) }],
        }), formActions(ghostButton('Close', () => close(false))));
        return;
      }
      const platformId = firstPlatformId(wizard.catalog);
      wizard.draft = objectOf(callModel(wizard, 'emptyDraft', null, platformId)) ?? { platform: platformId };
      // The window reuses an account: creating one is the page's own action, so doing it here too
      // would be two forms for one record.
      draftSet(wizard.draft, 'accountMode', 'existing');
      const candidates = listOf(wizard.accounts).map(objectOf).filter(Boolean)
        .filter((a) => sameText(pick(a, 'platform'), platformId));
      // The preset wins only when it is platform-consistent; `syncAccountToDraft` would otherwise
      // clear it the moment the account step applies, and a cleared pick is a wrong pick.
      const preset = asString(presetAccountId).trim()
        ? candidates.find((a) => sameText(pick(a, 'id'), asString(presetAccountId).trim()))
        : null;
      const first = preset ?? candidates[0];
      if (first) draftSet(wizard.draft, 'accountId', asString(pick(first, 'id')));
      wizard.repaint();
    })();
  });
  await done;
  view?.refresh?.(true);
}

// -- Add a Modal account --------------------------------------------------------------------
//
// Shaped like the provider form in #/providers: one labelled field per value, its hint under it, a
// secret that is written once and only ever shown back as a fingerprint, and problems pinned to the
// field that caused them.
async function openAccountDialog(view, ctx) {
  const mod = await import('./gpu-setup-model.js').catch(() => null);
  const wizard = freshWizard();
  wizard.mod = mod ?? {};
  wizard.view = view;
  const values = { id: '', label: '', platform: 'modal', plan: 'unknown', workspace: '', tokenId: '', tokenSecret: '', apiTokenId: '', apiTokenSecret: '' };
  const root = dialogRoot();
  const state = { busy: false, error: null, result: null };

  const done = contentDialog(root, 'Add a Modal account', (body, close) => {
    const fields = h('div', { class: 'form-fields' });
    const actions = h('div', { class: 'dialog-actions' });

    function textInput(name, { placeholder = '', type = 'text' } = {}) {
      const input = h('input', {
        class: 'input', type, name, placeholder, autocomplete: 'off', spellcheck: 'false',
        oninput: (e) => { values[name] = e.target.value; },
      });
      // Both slots, for the same reason fieldRow sets both: applyFieldErrors reads dataset, a
      // selector reads the attribute.
      input.dataset.field = name;
      input.setAttribute('data-field', name);
      return input;
    }

    function paint() {
      body.replaceChildren();
      if (state.result) {
        body.append(
          h('h3', {}, 'Recorded'),
          kv([
            ['Account', state.result.id],
            ['Plan', state.result.plan],
            ['Workspace', state.result.workspace],
            ['Vault entry', state.result.vaultId || 'written'],
            ['Fingerprint', state.result.fingerprint || 'not returned'],
            ...(state.result.apiVaultId ? [['API credential', state.result.apiVaultId], ['API fingerprint', state.result.apiFingerprint || 'not returned']] : []),
          ]),
          h('p', { class: 'hint' },
            'The credential is in the vault. It is never rendered back, and no response carries it. Deployments now name this account by id.'),
          formActions(button('Done', () => close(true), { className: 'btn btn-primary' })),
        );
        return;
      }
      fields.replaceChildren(
        field('Account id', textInput('id', { placeholder: 'mana-modal' }), {
          hint: 'A local identifier, and the name of the vault entry. Letters, digits, dashes.',
        }),
        field('Label', textInput('label', { placeholder: 'Modal — mana' }), { hint: 'Optional. Shown on the list so two accounts are told apart by something other than an id.' }),
        field('Platform', h('input', { class: 'input', value: 'modal', readonly: true, disabled: true })),
        field('Modal workspace', textInput('workspace', { placeholder: 'mana' }), {
          hint: 'Not a secret: the first half of every endpoint URL this workspace publishes.',
        }),
        field('Plan', (() => {
          const ids = Array.isArray(mod?.PLAN_IDS) ? mod.PLAN_IDS : ['unknown'];
          const select = h('select', { class: 'input', onchange: (e) => { values.plan = e.target.value; } },
            ...ids.map((id) => h('option', { value: id, selected: id === values.plan }, PLAN_LABELS[id] ?? id)));
          select.dataset.field = 'plan';
          select.setAttribute('data-field', 'plan');
          return select;
        })(), { hint: 'Unknown is a real answer and is never rendered as free or as paid.' }),
        field('Modal proxy token id', textInput('tokenId', { placeholder: 'wk-…', type: 'password' }), {
          hint: 'The `wk-…` half of the proxy token pair, sent as `Modal-Key`. Stored in the vault.',
        }),
        field('Modal proxy token secret', textInput('tokenSecret', { placeholder: 'ws-…', type: 'password' }), {
          hint: 'The `ws-…` half, sent as `Modal-Secret`. Both halves are written as one entry.',
        }),
        field('Modal API key', textInput('apiTokenId', { placeholder: 'ak-…', type: 'password' }), {
          hint: 'Optional. The `ak-…` half of the Modal *API* token pair (the CLI/API credential), a different pair from the proxy tokens above. Written to its own vault entry.',
        }),
        field('Modal API secret', textInput('apiTokenSecret', { placeholder: 'as-…', type: 'password' }), {
          hint: 'Optional. The `as-…` half. Provide both halves or neither.',
        }),
      );
      body.append(
        h('p', { class: 'hint' },
          'An account is what a deployment bills through. Several deployments may name the same account, and the same model and card may be recorded under several accounts.'),
        h('p', { class: 'hint' },
          'The credential is written to the vault once. This window never reads it back and the response carries only a fingerprint.'),
        fields,
      );
      if (state.error) body.append(applyFieldErrors(body, state.error));
      body.append(formActions(
        ghostButton('Cancel', () => close(false)),
        button(state.busy ? 'Saving…' : 'Add account', submit, {
          className: 'btn btn-primary',
          disabled: state.busy,
        }),
      ));
    }
    async function submit() {
      if (state.busy) return;
      const missing = [];
      if (!values.id.trim()) missing.push({ field: 'id', message: 'An account id is required.' });
      else if (!/^[a-z0-9][a-z0-9._-]*$/i.test(values.id.trim())) missing.push({ field: 'id', message: 'Letters, digits, dots, dashes and underscores; it becomes a vault entry name.' });
      if (!values.workspace.trim()) missing.push({ field: 'workspace', message: 'The Modal workspace is required: without it no endpoint URL can be derived.' });
      if (!values.tokenId.trim()) missing.push({ field: 'tokenId', message: 'The proxy token id is required.' });
      if (!values.tokenSecret.trim()) missing.push({ field: 'tokenSecret', message: 'The proxy token secret is required.' });
      if (values.apiTokenId.trim() && !/^ak-/.test(values.apiTokenId.trim())) missing.push({ field: 'apiTokenId', message: 'Modal API keys start with ak-.' });
      if (values.apiTokenSecret.trim() && !/^as-/.test(values.apiTokenSecret.trim())) missing.push({ field: 'apiTokenSecret', message: 'Modal API secrets start with as-.' });
      if (values.apiTokenId.trim() || values.apiTokenSecret.trim()) {
        if (!values.apiTokenId.trim() || !values.apiTokenSecret.trim()) missing.push({ field: 'apiTokenId', message: 'Provide both the API key and the API secret, or neither.' });
      }
      state.error = null;
      if (missing.length) {
        state.error = { message: 'The account is not complete.', details: missing };
        paint();
        return;
      }
      state.busy = true;
      paint();
      try {
        const payload = { accountMode: 'new', accountId: values.id.trim(), accountLabel: values.label.trim(), platform: 'modal', plan: values.plan, workspace: values.workspace.trim(), tokenId: values.tokenId.trim(), tokenSecret: values.tokenSecret, apiTokenId: values.apiTokenId.trim(), apiTokenSecret: values.apiTokenSecret.trim() };
        const wire = {
          action: 'create-account',
          account: {
            id: payload.accountId,
            label: payload.accountLabel,
            platform: payload.platform,
            plan: payload.plan,
            workspace: payload.workspace,
            token_id: payload.tokenId,
            token_secret: payload.tokenSecret,
            api_token_id: payload.apiTokenId || undefined,
            api_token_secret: payload.apiTokenSecret || undefined,
          },
        };
        const response = objectOf(await api.post('/api/gpu/apply', wire)) ?? {};
        state.result = {
          id: asString(pick(response, 'account_id')) || payload.accountId,
          plan: payload.plan,
          workspace: payload.workspace,
          vaultId: asString(pick(objectOf(response.vault) ?? {}, 'secret_id', 'id')),
          fingerprint: asString(pick(objectOf(response.vault) ?? {}, 'fingerprint')),
          apiVaultId: asString(pick(objectOf(response.api_vault) ?? {}, 'credential_id')),
          apiFingerprint: asString(pick(objectOf(response.api_vault) ?? {}, 'fingerprint')),
        };
        values.tokenId = '';
        values.tokenSecret = '';
        values.apiTokenId = '';
        values.apiTokenSecret = '';
        if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('Modal account recorded.');
        await view?.refresh?.(true);
      } catch (err) {
        state.error = err;
      } finally {
        state.busy = false;
        paint();
      }
    }

    paint();
  });
  await done;
}

/// Edit a rental account's non-secret fields and optionally rotate either credential pair.
async function editAccountDialog(view, ctx, existing) {
  const mod = await import('./gpu-setup-model.js').catch(() => null);
  const wizard = freshWizard();
  wizard.mod = mod ?? {};
  wizard.view = view;
  const values = {
    id: existing?.id ?? '',
    label: existing?.label ?? '',
    platform: 'modal',
    plan: existing?.plan ?? 'unknown',
    workspace: existing?.workspace ?? '',
    tokenId: '',
    tokenSecret: '',
    apiTokenId: '',
    apiTokenSecret: '',
  };
  const root = dialogRoot();
  const state = { busy: false, error: null, result: null };

  const done = contentDialog(root, 'Edit Modal account', (body, close) => {
    const fields = h('div', { class: 'form-fields' });
    const actions = h('div', { class: 'dialog-actions' });

    function textInput(name, { placeholder = '', type = 'text', readonly = false } = {}) {
      const input = h('input', {
        class: 'input', type, name, placeholder, autocomplete: 'off', spellcheck: 'false',
        readonly, disabled: readonly,
        oninput: (e) => { values[name] = e.target.value; },
      });
      input.dataset.field = name;
      input.setAttribute('data-field', name);
      return input;
    }

    function paint() {
      body.replaceChildren();
      if (state.result) {
        body.append(
          h('h3', {}, 'Saved'),
          kv([
            ['Account', state.result.id],
            ['Plan', state.result.plan],
            ['Workspace', state.result.workspace || '—'],
            ['Proxy credential', state.result.fingerprint || 'unchanged'],
            ['API credential', state.result.apiFingerprint || 'unchanged'],
          ]),
          h('p', { class: 'hint' },
            'Fields left blank keep their current vault values. The secret is never rendered back.'),
          formActions(button('Done', () => close(true), { className: 'btn btn-primary' })),
        );
        return;
      }
      fields.replaceChildren(
        field('Account id', textInput('id', { readonly: true })),
        field('Label', textInput('label'), { hint: 'Shown on the list.' }),
        field('Platform', h('input', { class: 'input', value: 'modal', readonly: true, disabled: true })),
        field('Modal workspace', textInput('workspace'), { hint: 'Not a secret: the first half of every endpoint URL this workspace publishes.' }),
        field('Plan', (() => {
          const ids = Array.isArray(mod?.PLAN_IDS) ? mod.PLAN_IDS : ['unknown'];
          const select = h('select', { class: 'input', onchange: (e) => { values.plan = e.target.value; } },
            ...ids.map((id) => h('option', { value: id, selected: id === values.plan }, PLAN_LABELS[id] ?? id)));
          select.dataset.field = 'plan';
          select.setAttribute('data-field', 'plan');
          return select;
        })(), { hint: 'Unknown is a real answer and is never rendered as free or as paid.' }),
        field('Modal proxy token id (blank = keep)', textInput('tokenId', { placeholder: 'wk-…', type: 'password' }), {
          hint: 'Only to rotate. Leave blank to keep the stored pair.',
        }),
        field('Modal proxy token secret', textInput('tokenSecret', { placeholder: 'ws-…', type: 'password' }), {
          hint: 'Provide both halves to rotate, or leave both blank.',
        }),
        field('Modal API key (blank = keep)', textInput('apiTokenId', { placeholder: 'ak-…', type: 'password' }), {
          hint: 'Optional, separate pair. Leave blank to keep.',
        }),
        field('Modal API secret', textInput('apiTokenSecret', { placeholder: 'as-…', type: 'password' }), {
          hint: 'Provide both halves to rotate, or leave both blank.',
        }),
      );
      body.append(
        h('p', { class: 'hint' },
          'Editing an account changes what every rental naming it bills through. If you rotate a credential, existing rentals use the new value immediately.'),
        fields,
      );
      if (state.error) body.append(applyFieldErrors(body, state.error));
      body.append(formActions(
        ghostButton('Cancel', () => close(false)),
        button(state.busy ? 'Saving…' : 'Save account', submit, {
          className: 'btn btn-primary',
          disabled: state.busy,
        }),
      ));
    }
    async function submit() {
      if (state.busy) return;
      const missing = [];
      const proxyPair = values.tokenId.trim() || values.tokenSecret.trim();
      const apiPair = values.apiTokenId.trim() || values.apiTokenSecret.trim();
      if (proxyPair && (!values.tokenId.trim() || !values.tokenSecret.trim())) {
        missing.push({ field: 'tokenId', message: 'Provide both proxy-token halves to rotate, or neither.' });
      }
      if (apiPair && (!values.apiTokenId.trim() || !values.apiTokenSecret.trim())) {
        missing.push({ field: 'apiTokenId', message: 'Provide both API halves to rotate, or neither.' });
      }
      if (proxyPair && !/^wk-/.test(values.tokenId.trim())) {
        missing.push({ field: 'tokenId', message: 'Proxy token ids start with wk-.' });
      }
      if (proxyPair && !/^ws-/.test(values.tokenSecret.trim())) {
        missing.push({ field: 'tokenSecret', message: 'Proxy token secrets start with ws-.' });
      }
      if (apiPair && !/^ak-/.test(values.apiTokenId.trim())) {
        missing.push({ field: 'apiTokenId', message: 'Modal API keys start with ak-.' });
      }
      if (apiPair && !/^as-/.test(values.apiTokenSecret.trim())) {
        missing.push({ field: 'apiTokenSecret', message: 'Modal API secrets start with as-.' });
      }
      state.error = null;
      if (missing.length) {
        state.error = { message: 'The account is not complete.', details: missing };
        paint();
        return;
      }
      state.busy = true;
      paint();
      try {
        const payload = {
          action: 'update-account',
          account: {
            id: values.id,
            label: values.label.trim(),
            plan: values.plan,
            workspace: values.workspace.trim(),
          },
        };
        if (proxyPair) {
          payload.account.token_id = values.tokenId.trim();
          payload.account.token_secret = values.tokenSecret.trim();
        }
        if (apiPair) {
          payload.account.api_token_id = values.apiTokenId.trim();
          payload.account.api_token_secret = values.apiTokenSecret.trim();
        }
        const response = objectOf(await api.post('/api/gpu/apply', payload)) ?? {};
        state.result = {
          id: asString(pick(response, 'account_id')) || payload.account.id,
          plan: payload.account.plan,
          workspace: payload.account.workspace,
          fingerprint: asString(pick(objectOf(response.vault) ?? {}, 'fingerprint')),
          apiFingerprint: asString(pick(objectOf(response.api_vault) ?? {}, 'fingerprint')),
        };
        values.tokenId = '';
        values.tokenSecret = '';
        values.apiTokenId = '';
        values.apiTokenSecret = '';
        if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('Modal account updated.');
        await view?.refresh?.(true);
      } catch (err) {
        state.error = err;
      } finally {
        state.busy = false;
        paint();
      }
    }

    paint();
  });
  await done;
}

/// Delete a rental account after confirmation, refusing when deployments still bill through it.
async function deleteAccountFlow(view, ctx, account) {
  const ok = await (ctx.confirm ? ctx.confirm({
    title: `Delete rental account “${account.label || account.id}”?`,
    message: 'The vault entry and credential are removed. Deployments still billing through this '
      + 'account are refused until they are deleted first.',
    confirmLabel: 'Delete account',
  }) : Promise.resolve(true));
  if (!ok) return;
  const mod = await import('./gpu-setup-model.js').catch(() => null);
  const wizard = freshWizard();
  wizard.mod = mod ?? {};
  wizard.view = view;
  try {
    const payload = { action: 'delete-account', account: { id: account.id } };
    await api.post('/api/gpu/apply', payload);
    if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('Rental account deleted.');
    await view?.refresh?.(true);
  } catch (err) {
    if (ctx && typeof ctx.toast?.error === 'function') ctx.toast.error('Could not delete the account', err);
  }
}

/// Edit a deployment's vLLM settings and startup flags, regenerating the bundle.
async function editDeploymentDialog(view, ctx, dep) {
  const mod = await import('./gpu-setup-model.js').catch(() => null);
  const wizard = freshWizard();
  wizard.mod = mod ?? {};
  wizard.view = view;
  const values = {
    providerId: dep?.providerId ?? '',
    repo: dep?.repo ?? '',
    gpu: dep?.gpu ?? '',
    gpuCount: dep?.gpuCount ?? 1,
    weightQuant: dep?.weightQuant ?? 'none',
    kvCacheDtype: dep?.kvCacheDtype ?? 'auto',
    maxModelLen: dep?.maxModelLen ?? '',
    maxNumSeqs: dep?.maxNumSeqs ?? '',
    shutdownCooldown: dep?.shutdownCooldownSecs ?? '',
    baseUrl: dep?.baseUrl ?? '',
    startupFlags: Array.isArray(dep?.startupFlags) ? dep.startupFlags.join('\n') : '',
  };
  const root = dialogRoot();
  const state = { busy: false, error: null, result: null };

  const done = contentDialog(root, 'Edit deployment', (body, close) => {
    const fields = h('div', { class: 'form-fields' });
    const actions = h('div', { class: 'dialog-actions' });

    function textInput(name, { placeholder = '', type = 'text' } = {}) {
      const input = h('input', {
        class: 'input', type, name, placeholder, autocomplete: 'off', spellcheck: 'false',
        oninput: (e) => { values[name] = e.target.value; },
      });
      input.dataset.field = name;
      input.setAttribute('data-field', name);
      return input;
    }
    function numberInput(name, { placeholder = '' } = {}) {
      const input = h('input', {
        class: 'input', type: 'number', name, placeholder, min: '0', step: '1', inputmode: 'numeric',
        oninput: (e) => { values[name] = e.target.value; },
      });
      input.dataset.field = name;
      input.setAttribute('data-field', name);
      return input;
    }

    function paint() {
      body.replaceChildren();
      if (state.result) {
        body.append(
          h('h3', {}, 'Saved'),
          kv([
            ['Provider', state.result.providerId],
            ['Bundle', state.result.bundleId],
            ['Applies', state.result.appliesOn],
          ]),
          h('p', { class: 'hint' },
            'The route stays live while the bundle is regenerated. Redeploy with the command shown in the deployment bundle view.'),
          formActions(button('Done', () => close(true), { className: 'btn btn-primary' })),
        );
        return;
      }
      fields.replaceChildren(
        field('Provider id', textInput('providerId', { readonly: true })),
        field('Model (repo)', textInput('repo')),
        field('GPU', textInput('gpu')),
        field('GPU count', numberInput('gpuCount')),
        field('Weight quant', textInput('weightQuant'), { hint: 'none, fp8, awq, …' }),
        field('KV cache dtype', textInput('kvCacheDtype'), { hint: 'auto, fp8, bfloat16, …' }),
        field('Max model len (blank = auto)', numberInput('maxModelLen')),
        field('Max num seqs (blank = default)', numberInput('maxNumSeqs')),
        field('Shutdown cooldown s (blank = default)', numberInput('shutdownCooldown')),
        field('Endpoint URL override (blank = derive)', textInput('baseUrl'), { hint: 'Only needed when `modal deploy` printed a different URL.' }),
        field('vLLM startup flags (one per line)',
          h('textarea', {
            class: 'input', rows: '5', 'data-field': 'startupFlags',
            'aria-label': 'vLLM startup flags, one per line',
            oninput: (e) => { values.startupFlags = e.target.value; },
          }), { hint: 'Each line becomes one argument passed to `vllm serve` (e.g. --enable-prefix-caching, --gpu-memory-utilization 0.9, --max-num-batched-tokens).' }),
      );
      body.append(
        h('p', { class: 'hint' },
          'Changing the model, GPU or count revalidates against the catalog. Startup flags are passed verbatim after the generated vLLM arguments.'),
        fields,
      );
      if (state.error) body.append(applyFieldErrors(body, state.error));
      body.append(formActions(
        ghostButton('Cancel', () => close(false)),
        button(state.busy ? 'Saving…' : 'Save deployment', submit, {
          className: 'btn btn-primary',
          disabled: state.busy,
        }),
      ));
    }
    async function submit() {
      if (state.busy) return;
      state.error = null;
      state.busy = true;
      paint();
      const deployment = {
        repo: values.repo.trim(),
        gpu: values.gpu.trim(),
        gpu_count: Math.max(1, Math.trunc(Number(values.gpuCount) || 1)),
        weight_quant: values.weightQuant.trim() || 'none',
        kv_cache_dtype: values.kvCacheDtype.trim() || 'auto',
      };
      if (values.maxModelLen !== '') deployment.max_model_len = Math.max(0, Math.trunc(Number(values.maxModelLen) || 0));
      if (values.maxNumSeqs !== '') deployment.max_num_seqs = Math.max(1, Math.trunc(Number(values.maxNumSeqs) || 1));
      if (values.shutdownCooldown !== '') deployment.shutdown_cooldown_secs = Math.max(0, Math.trunc(Number(values.shutdownCooldown) || 0));
      if (values.baseUrl.trim()) deployment.base_url = values.baseUrl.trim();
      const flags = values.startupFlags.split('\n').map((s) => s.trim()).filter(Boolean);
      if (flags.length) deployment.startup_flags = flags;
      const payload = { action: 'update-deployment', provider_id: values.providerId, deployment };
      try {
        const response = objectOf(await api.post('/api/gpu/apply', payload)) ?? {};
        state.result = {
          providerId: asString(pick(response, 'provider_id')) || values.providerId,
          bundleId: asString(pick(objectOf(response.bundle) ?? {}, 'id')),
          appliesOn: asString(pick(response, 'applies_on')),
        };
        if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('Deployment updated.');
        await view?.refresh?.(true);
      } catch (err) {
        state.error = err;
      } finally {
        state.busy = false;
        paint();
      }
    }

    paint();
  });
  await done;
}

/// Toggle one account's per-model enable flag, persisting through update-deployment.
async function toggleDeploymentAccount(view, ctx, dep, accountId) {
  const accts = Array.isArray(dep.accounts) && dep.accounts.length
    ? dep.accounts
    : [{ id: dep.accountId, enabled: true }];
  const next = accts.map((entry) => entry.id === accountId
    ? { id: entry.id, enabled: !entry.enabled }
    : { id: entry.id, enabled: entry.enabled });
  try {
    const payload = { action: 'update-deployment', provider_id: dep.providerId, accounts: next };
    await api.post('/api/gpu/apply', payload);
    if (ctx && typeof ctx.toast?.success === 'function') {
      ctx.toast.success(`Account ${accountId} ${next.find((a) => a.id === accountId).enabled ? 'enabled' : 'disabled'} for this deployment.`);
    }
    await view?.refresh?.(true);
  } catch (err) {
    if (ctx && typeof ctx.toast?.error === 'function') ctx.toast.error('Could not toggle the account', err);
  }
}

/// Delete a deployment after confirmation.
async function deleteDeploymentFlow(view, ctx, dep) {
  const ok = await (ctx.confirm ? ctx.confirm({
    title: `Delete deployment “${dep.providerId}”?`,
    message: 'The provider and route are removed. Any combo still using this provider must drop it '
      + 'first.',
    confirmLabel: 'Delete deployment',
  }) : Promise.resolve(true));
  if (!ok) return;
  try {
    const payload = { action: 'delete-deployment', provider_id: dep.providerId };
    await api.post('/api/gpu/apply', payload);
    if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('Deployment deleted.');
    await view?.refresh?.(true);
  } catch (err) {
    if (ctx && typeof ctx.toast?.error === 'function') ctx.toast.error('Could not delete the deployment', err);
  }
}

/// One lifecycle verb, end to end: press, POST, outcome parked on the view, repaint.
///
/// `deploy-deployment` runs the recorded bundle again; `stop-deployment` and `restart-deployment`
/// target the apps already published for the deployment's enabled accounts. The conductor's answer
/// is stored whole — the panel renders it and names nothing the server did not say.
async function lifecycleFlow(view, ctx, dep, action, label) {
  if (!view) return;
  if (view.lifecycleBusy[dep.providerId]) return;
  view.lifecycleBusy[dep.providerId] = true;
  try {
    const payload = { action, provider_id: dep.providerId };
    const body = await api.post('/api/gpu/apply', payload);
    view.deploymentOutcomes[dep.providerId] = {
      action,
      providerId: dep.providerId,
      body,
    };
    const okCount = Number(body?.ok ?? 0);
    const failed = Number(body?.failed ?? 0);
    if (ctx && typeof ctx.toast?.success === 'function' && failed === 0) {
      ctx.toast.success(`${label} ran for ${okCount} account${okCount === 1 ? '' : 's'}.`);
    } else if (ctx && typeof ctx.toast?.error === 'function' && failed > 0) {
      ctx.toast.error(`${label} finished with ${failed} account${failed === 1 ? '' : 's'} failing; the per-account output is shown at the row.`);
    }
  } catch (err) {
    // A failed request gets the same treatment as a failed account: the block names it at the row,
    // so the operator does not have to hold a toast in mind while they scroll.
    view.deploymentOutcomes[dep.providerId] = {
      action,
      providerId: dep.providerId,
      error: err,
    };
    if (ctx && typeof ctx.toast?.error === 'function') ctx.toast.error(`Could not ${label.toLowerCase()} the deployment`, err);
  } finally {
    view.lifecycleBusy[dep.providerId] = false;
    await view.refresh?.(true);
  }
}

/// The outcome block under a deployment row: one line per account, plus the conductor's own
/// `output_tail` / `error_tail`, which are the CLI's words, not the panel's.
function outcomeBlock(outcome) {
  const label = String(outcome.action ?? '').replace('-deployment', ' deployment');
  const box = h('div', { class: 'gpu-lifecycle-outcome' },
    h('div', { class: 'gpu-inline-label' }, `${label} — last answer`));
  if (outcome.error) {
    box.append(errorBlock(outcome.error));
    return box;
  }
  const rows = listOf(pick(outcome.body ?? {}, 'accounts')).map(objectOf).filter(Boolean);
  if (!rows.length) {
    box.append(hint('The server answered with no per-account detail.'));
    return box;
  }
  for (const r of rows) {
    const account = asString(pick(r, 'account')).trim() || 'unknown account';
    const ok = pick(r, 'ok') === true;
    const app = asString(pick(r, 'app')).trim();
    const exit = pick(r, 'exit');
    const duration = asNumber(pick(r, 'duration_ms'));
    const line = h('div', { class: 'gpu-lifecycle-line' },
      h('span', { class: 'mono' }, account),
      h('span', { class: `chip ${ok ? 'chip-green' : 'chip-red'}` }, ok ? 'ok' : 'failed'),
      app ? h('span', { class: 'hint mono' }, app) : null,
      ok ? null : h('span', { class: 'hint' }, `exit ${exit === null || exit === undefined ? '—' : String(exit)}`),
      duration === null ? null : h('span', { class: 'hint' }, `${(duration / 1000).toFixed(1)} s`));
    box.append(line);
    for (const field of ['output_tail', 'error_tail']) {
      const tail = asString(pick(r, field)).trim();
      if (tail) {
        box.append(h('pre', { class: `gpu-pre gpu-lifecycle-tail${field === 'error_tail' ? ' gpu-lifecycle-tail-error' : ''}`, 'aria-label': `${account} ${field}` }, tail));
      }
    }
  }
  return box;
}

// -- Add a HuggingFace token ----------------------------------------------------------------
//
// Independent of the accounts: a token is a credential a gated repository needs, and one token may
// be named by deployments on every account. Its id is operator-chosen; recording the same id twice
// replaces the vault value in place, which is how a token is rotated.
async function openHfTokenDialog(view, ctx) {
  const mod = await import('./gpu-setup-model.js').catch(() => null);
  const wizard = freshWizard();
  wizard.mod = mod ?? {};
  wizard.view = view;
  const values = { id: '', label: '', secret: '' };
  const state = { busy: false, error: null, result: null };
  const root = dialogRoot();

  const done = contentDialog(root, 'Add a HuggingFace token', (body, close) => {
    function textInput(name, { placeholder = '', type = 'text' } = {}) {
      const input = h('input', {
        class: 'input', type, name, placeholder, autocomplete: 'off', spellcheck: 'false',
        oninput: (e) => { values[name] = e.target.value; },
      });
      // Both slots, for the same reason fieldRow sets both: applyFieldErrors reads dataset, a
      // selector reads the attribute.
      input.dataset.field = name;
      input.setAttribute('data-field', name);
      return input;
    }

    function paint() {
      body.replaceChildren();
      if (state.result) {
        body.append(
          h('h3', {}, 'Recorded'),
          kv([
            ['Token', state.result.id],
            ['Vault entry', state.result.vaultId || `hf:${state.result.id}`],
            ['Fingerprint', state.result.fingerprint || 'not returned'],
          ]),
          h('p', { class: 'hint' },
            'The value is in the vault under its own entry and is never rendered back. A deployment names the token by id, and only a gated repository needs one.'),
          formActions(button('Done', () => close(true), { className: 'btn btn-primary' })),
        );
        return;
      }
      body.append(
        h('p', { class: 'hint' },
          'A HuggingFace token is not tied to a Modal account. One token may be named by deployments on several accounts, and a public repository needs none.'),
        h('p', { class: 'hint' },
          'The token is written to the vault once, under `hf:<id>`. Recording the same id again replaces the stored value, which is how you rotate it.'),
        field('Token id', textInput('id', { placeholder: 'hf-main' }), {
          hint: 'A local identifier chosen here. Deployments name it, so it is what identifies the token.',
        }),
        field('Label', textInput('label', { placeholder: 'Personal — read' }), { hint: 'Optional. Shown beside the id so two tokens are told apart.' }),
        field('Token', textInput('secret', { placeholder: 'hf_…', type: 'password' }), {
          hint: 'Read-only is enough for a gated repository. The value is written once and never read back.',
        }),
      );
      if (state.error) body.append(applyFieldErrors(body, state.error));
      body.append(formActions(
        ghostButton('Cancel', () => close(false)),
        button(state.busy ? 'Saving…' : 'Add token', submit, { className: 'btn btn-primary', disabled: state.busy }),
      ));
    }

    async function submit() {
      if (state.busy) return;
      const missing = [];
      if (!values.id.trim()) missing.push({ field: 'id', message: 'A token id is required: deployments name the token by it.' });
      else if (!/^[a-z0-9][a-z0-9._-]*$/i.test(values.id.trim())) missing.push({ field: 'id', message: 'Letters, digits, dots, dashes and underscores; it becomes a vault entry name.' });
      if (!values.secret.trim()) missing.push({ field: 'secret', message: 'The token value is required.' });
      state.error = null;
      if (missing.length) {
        state.error = { message: 'The token is not complete.', details: missing };
        paint();
        return;
      }
      state.busy = true;
      paint();
      try {
        const wire = callModel(wizard, 'hfTokenApplyPayload', null, {
          hfTokenNew: values.secret.trim(), hfTokenNewLabel: values.id.trim(), hfTokenId: values.id.trim(),
        });
        const response = objectOf(await api.post('/api/gpu/apply', wire)) ?? {};
        const vault = objectOf(response.vault) ?? {};
        state.result = {
          id: values.id.trim(),
          vaultId: asString(pick(vault, 'secret_id', 'id')),
          fingerprint: asString(pick(vault, 'fingerprint')),
        };
        values.secret = '';
        if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('HuggingFace token recorded.');
        await view?.refresh?.(true);
      } catch (err) {
        state.error = err;
      } finally {
        state.busy = false;
        paint();
      }
    }

    paint();
  });
  await done;
}
