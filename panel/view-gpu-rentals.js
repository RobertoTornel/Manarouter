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


/** Only http(s) links are bound to an href: a catalogue string must never become a script URL. */
function safeHref(url) {
  const s = asString(url).trim();
  return /^https?:\/\//i.test(s) ? s : null;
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


// --- form helpers: collect + validate, mirroring the backend's refusals -------------------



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

/**
 * The spend the ledger holds but cannot tie to an account, when any exists: rows written before
 * attribution landed, or a lane that dials no account. Quoted from the API's own unattributed
 * aggregate — the panel never sums the bars and calls the rest a guess.
 */
function unattributedNote(accounts, rentals) {
  const unattributed = asNumber(pick(objectOf(pick(rentals, 'usage_unattributed')) ?? {}, 'cost_usd'));
  if (!Number.isFinite(unattributed) || unattributed <= 0) return null;
  return h('p', { class: 'hint gpu-quota-note' },
    '$' + unattributed.toFixed(2) + ' of the last 30 days\' GPU spend is not attributed to any '
    + 'account (older ledger rows, or a lane that dials none).');
}

/**
 * One account's quota cell: spend this month against the ceiling, as a bar when a ceiling was
 * declared and a plain figure when not. The spend is what the ledger could attribute to this
 * account; rows written before attribution existed land in the unattributed bucket, so the bar
 * can under-report rather than invent.
 */
const PLATFORM_BILLING_TERMS = Object.freeze({
  modal: 'dollars this month',
  kaggle: 'dollars; Kaggle itself rations weekly GPU-hours, which the ledger does not measure',
  colab: 'dollars; Colab itself bills compute units, which the ledger does not measure',
});

function quotaCell(account) {
  // Absent is not zero. The conductor says `usage: null` plus a reason when nothing could be
  // attributed to an account; printing `$0.00` for that states a measurement nobody made, and an
  // operator reading it would conclude the account is free rather than unmeasured. Only a real
  // number is formatted as money.
  const measured = Number.isFinite(account.costUsd);
  const spent = measured ? account.costUsd : 0;
  const terms = PLATFORM_BILLING_TERMS[asString(account.platform).trim().toLowerCase()]
    ?? 'dollars this month';
  const spendText = measured ? '$' + spent.toFixed(2) : 'no spend recorded';
  if (!Number.isFinite(account.quotaUsd) || account.quotaUsd <= 0) {
    return h('div', { class: 'gpu-quota-cell' },
      h('span', { class: measured ? 'mono' : 'mono hint' }, spendText),
      h('span', { class: 'hint' }, 'no ceiling set \u00b7 ' + terms));
  }
  // An unmeasured account draws no fill: a bar at zero is still a claim about spend.
  const share = measured ? Math.min(1, spent / account.quotaUsd) : 0;
  const pct = Math.round(share * 100);
  const cell = h('div', { class: 'gpu-quota-cell' },
    h('div', { class: 'gpu-quota-bar', role: 'progressbar',
      'aria-valuemin': '0', 'aria-valuemax': '100', 'aria-valuenow': String(pct),
      'aria-label': measured
        ? 'Spent $' + spent.toFixed(2) + ' of $' + account.quotaUsd.toFixed(2)
        : 'No spend recorded against a ceiling of $' + account.quotaUsd.toFixed(2) },
      h('div', { class: 'gpu-quota-fill' + (share >= 1 ? ' is-over' : share >= 0.8 ? ' is-near' : ''),
        style: 'width:' + Math.max(2, Math.round(share * 100)) + '%' })),
    h('span', { class: 'mono gpu-quota-figures' },
      (measured ? '$' + spent.toFixed(2) : '\u2014') + ' / $' + account.quotaUsd.toFixed(2)));
  cell.append(h('span', { class: 'hint' }, terms));
  return cell;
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
    // The operator's spend ceiling for this account, in USD per month. Absent means undeclared:
    // the row shows no bar rather than pretending the account is unlimited.
    quotaUsd: asNumber(pick(raw, 'quota_usd', 'quotaUsd')),
    // The operator's preference rank, lowest first. Absent means unranked, which sorts last; the
    // panel shows that as a dash rather than inventing a number.
    priority: asNumber(pick(raw, 'priority')),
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
    comboIds: listOf(pick(raw, 'combo_ids', 'comboIds')).map(asString).filter(Boolean),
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

/**
 * A deployment's endpoint, as something the operator can actually use.
 *
 * The URL is the one fact on this row that gets pasted somewhere else, so it is shown in full,
 * monospaced, and offered as a copy rather than hidden behind a hover. A record that has never been
 * deployed carries a URL derived from a placeholder (`https://{modal_workspace}--…`) that resolves
 * only once an account supplies the workspace; printing that as if it were a live address would
 * send the operator to a host that does not exist, so it is labelled as not-yet-live instead.
 */
function endpointCell(dep) {
  const url = asString(dep.baseUrl).trim();
  if (!url) return h('span', { class: 'hint' }, 'not deployed');
  const derived = /\{[^}]+\}/.test(url);
  const label = h('span', { class: 'mono gpu-endpoint' }, truncateMiddle(url, 42));
  label.title = url;
  if (derived) {
    return h('div', { class: 'gpu-endpoint-wrap' },
      label,
      h('span', { class: 'hint' }, 'resolved from the account at request time'));
  }
  return h('div', { class: 'gpu-endpoint-wrap' }, label, copyButton(url, 'Copy endpoint URL'));
}
async function renderInventory(mount, ctx) {
  const view = {
    alive: true,
    rentals: null,
    rentalsError: null,
    lifecycleBusy: {},      // provider id -> a deploy/stop/restart request is in flight
    deploymentOutcomes: {}, // provider id -> the last lifecycle answer, under its row
  };

  const statusEl = h('p', { class: 'hint gpu-status', role: 'status' }, '');
  const deploymentsBox = h('div', { class: 'gpu-deployments' });
  const accountsBox = h('div', { class: 'gpu-accounts' });

  const toolbar = h('div', { class: 'toolbar gpu-toolbar' },
    h('span', { class: 'gpu-toolbar-title' }, 'GPU'),
    h('span', { class: 'spacer' }),
    ghostButton('Refresh', () => refresh(false), 'Re-read rentals and accounts'),
    button('Deploy model', () => openDeployDialog(view, ctx),
      { className: 'btn btn-primary', title: 'Pick a model, a card and an account; the window checks the fit' }));

  // Two cards, one screen: what is deployed, and what it deploys through. Everything else that
  // used to live here (lane tiles, Kaggle and Colab forms, the bundle panel, the launch planner,
  // the platform catalogue and its plan tiers) was reference material, not work — the deploy
  // window already names the card and its price at the moment of picking, which is the only
  // moment a price is actionable.
  mount.replaceChildren(
    h('section', { class: 'card gpu-list-card' }, toolbar, statusEl),
    deploymentsBox,
    accountsBox);

  function setStatus(text) {
    statusEl.textContent = text;
    statusEl.hidden = !text;
  }

  async function refresh(quiet) {
    if (!view.alive) return;
    if (!quiet) setStatus('Reading rentals…');
    try {
      view.rentals = await api.get('/api/gpu/rentals');
      view.rentalsError = null;
      if (!quiet) setStatus('');
    } catch (err) {
      view.rentals = null;
      view.rentalsError = err;
      if (!quiet) setStatus('GET /api/gpu/rentals failed.');
    }
    paint();
  }

  function paint() {
    paintDeployments();
    paintAccounts();
  }

  function paintDeployments() {
    deploymentsBox.replaceChildren();
    const card = h('section', { class: 'card gpu-section' }, cardHead('Deployments'));
    if (view.rentalsError) {
      card.append(failedEndpoint('GET /api/gpu/rentals', view.rentalsError));
      deploymentsBox.append(card);
      return;
    }
    const deployments = listOf(pick(view.rentals, 'deployments')).map(normaliseDeployment);
    // A record the conductor could not read is named where the table would be: an operator
    // who pasted a broken rental block must not see an empty page and wonder.
    for (const entry of listOf(pick(view.rentals, 'errors'))) {
      const line = typeof entry === 'string' ? entry.trim() : messageOf(entry).trim();
      if (line) card.append(h('p', { class: 'hint gpu-record-error' }, line));
    }
    if (!deployments.length) {
      card.append(emptyState('No deployments yet.',
        'Deploy model writes the app file and the command that runs it on a rented card.'));
      deploymentsBox.append(card);
      return;
    }

    const rows = deployments.map((dep) => {
      const accts = Array.isArray(dep.accounts) && dep.accounts.length
        ? dep.accounts : [{ id: dep.accountId, enabled: true }];
      const row = h('tr', { 'data-deployment-id': dep.providerId },
        h('td', {},
          h('span', { class: 'mono' }, dashes(dep.repo)),
          dep.mode === 'batch' ? h('span', { class: 'hint' }, ' · batch') : null,
          dep.weightQuant ? h('span', { class: 'hint mono' }, ' · ' + dep.weightQuant) : null),
        h('td', {},
          h('span', { class: 'mono' }, dashes(dep.gpu)),
          dep.gpuCount && dep.gpuCount !== 1 ? h('span', { class: 'hint' }, ' ×' + dep.gpuCount) : null),
        h('td', {}, h('div', { class: 'gpu-dep-accounts' },
          ...accts.map((entry) => h('button', {
            type: 'button',
            class: 'gpu-dep-account' + (entry.enabled ? ' is-on' : ' is-off'),
            'aria-pressed': String(entry.enabled),
            title: entry.id + ' — ' + (entry.enabled
              ? 'enabled for this model (click to disable)'
              : 'disabled for this model (click to enable)'),
            onclick: (ev) => {
              ev.stopPropagation();
              void toggleDeploymentAccount(view, ctx, dep, entry.id);
            },
          },
          entry.id)))),
        h('td', { class: 'gpu-endpoint-cell' }, endpointCell(dep)),
        h('td', {},
          dep.enabled === false
            ? chip('disabled', 'chip-neutral', 'Switched off on purpose: not a failure')
            : dep.enabled === true
              ? chip('enabled', 'chip-green', 'Routable')
              : chip('state not reported', 'chip-neutral')),
        h('td', { class: 'actions' },
          ...lifecycleButtons(view, ctx, dep),
          h('button', {
            class: 'btn btn-sm btn-ghost', type: 'button',
            'aria-label': 'Edit deployment ' + dep.providerId,
            onclick: () => { void editDeploymentDialog(view, ctx, dep); },
          }, 'Edit'),
          h('button', {
            class: 'btn btn-sm btn-ghost btn-quiet-danger', type: 'button',
            'aria-label': 'Delete deployment ' + dep.providerId,
            onclick: () => { void deleteDeploymentFlow(view, ctx, dep); },
          }, 'Delete')));

      // The answer of the last lifecycle action, right under the buttons that produced it.
      const outcome = view.deploymentOutcomes?.[dep.providerId];
      if (outcome) {
        row.append(h('td', { class: 'lifecycle-outcome', colSpan: row.children.length },
          outcomeBlock(outcome)));
      }
      return row;
    });

    card.append(dataTable([
      { label: 'Model' },
      { label: 'Card' },
      { label: 'Accounts' },
      { label: 'Endpoint', title: 'Where the model is served. A deployment that has never been started has no live URL yet.' },
      { label: 'State' },
      { label: '' },
    ], rows));
    deploymentsBox.append(card);
  }

  function paintAccounts() {
    accountsBox.replaceChildren();
    const card = h('section', { class: 'card gpu-section' },
      cardHead('Accounts', ghostButton('Add account',
        () => openAccountDialog(view, ctx),
        'Record a platform account and its credential')));
    if (view.rentalsError) return; // the deployments card already names the failure
    const accounts = listOf(pick(view.rentals, 'accounts')).map(normaliseAccount);
    if (!accounts.length) {
      card.append(emptyState('No accounts yet.',
        'An account is one platform credential; a deployment bills through it.'));
      accountsBox.append(card);
      return;
    }
    // Rows are rendered in the order the server sent, which is already priority order. Dragging
    // one above another rewrites the ranks of the whole list: a rank is only meaningful relative
    // to its neighbours, so moving one account has to renumber the rest or two accounts end up
    // sharing a rank and the next render picks an order nobody chose.
    // ---------------------------------------------------------------- priority

    // Which row is mid-drag. Module-scope would leak across renders; this lives for one paint.
    let draggedAccountId = null;

    /// Re-rank every account to match the order the operator just dropped them into.
    ///
    /// Ranks are rewritten for the whole list rather than edited in place: consecutive integers
    /// are the only representation where "sorts by rank" and "sorts by this list" mean the same
    /// thing, and a half-renumbered list is how two accounts quietly end up tied.
    async function persistPriorityOrder(ordered) {
      const changed = ordered
        .map((account, index) => ({ account, index }))
        .filter(({ account, index }) => account.priority !== index);
      if (!changed.length) return;
      try {
        for (const { account, index } of changed) {
          await api.post('/api/gpu/apply', {
            action: 'update-account',
            account: { id: account.id, priority: index },
          });
        }
        if (ctx && typeof ctx.toast?.success === 'function') {
          ctx.toast.success('Account order saved: ' + ordered.map((a) => a.label).join(' \u2192 '));
        }
        await refresh(true);
      } catch (err) {
        // The panel does not know which of the writes landed, so it re-reads rather than guessing;
        // the table then shows what the server actually stored.
        if (ctx && typeof ctx.toast?.error === 'function') {
          ctx.toast.error('The account order was not saved', err);
        }
        await refresh(true);
      }
    }

    /// Make an account row draggable, using the same interaction as the Providers table.
    function attachPriorityDrag(tr, account, index) {
      tr.draggable = true;
      tr.addEventListener('dragstart', (e) => {
        if (e.target.closest('button, a, input, select, textarea')) { e.preventDefault(); return; }
        draggedAccountId = account.id;
        if (e.dataTransfer) {
          e.dataTransfer.effectAllowed = 'move';
          try { e.dataTransfer.setData('text/plain', account.id); } catch { /* Firefox needs this only for external drags. */ }
        }
        tr.classList.add('dragging');
      });
      tr.addEventListener('dragend', () => {
        draggedAccountId = null;
        tr.classList.remove('dragging');
        for (const row of accountsBox.querySelectorAll('tr.drag-over')) row.classList.remove('drag-over');
      });
      tr.addEventListener('dragover', (e) => {
        if (!draggedAccountId || draggedAccountId === account.id) return;
        e.preventDefault();
        if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
        for (const row of accountsBox.querySelectorAll('tr.drag-over')) {
          if (row !== tr) row.classList.remove('drag-over');
        }
        tr.classList.add('drag-over');
      });
      tr.addEventListener('dragleave', (e) => {
        if (e.relatedTarget && tr.contains(e.relatedTarget)) return;
        tr.classList.remove('drag-over');
      });
      tr.addEventListener('drop', (e) => {
        e.preventDefault();
        const sourceId = draggedAccountId;
        draggedAccountId = null;
        tr.classList.remove('drag-over');
        if (!sourceId || sourceId === account.id) return;
        const from = accounts.findIndex((a) => a.id === sourceId);
        if (from < 0) return;
        const next = accounts.slice();
        const [moved] = next.splice(from, 1);
        // Dropping onto a row puts the dragged account where that row was, which is what the
        // insertion line the operator was shown promised.
        const targetAt = next.findIndex((a) => a.id === account.id);
        next.splice(targetAt < 0 ? next.length : targetAt, 0, moved);
        paintAccounts();
        void persistPriorityOrder(next);
      });
    }

    const rows = accounts.map((account, index) => {
      const tr = h('tr', { class: 'row-draggable', 'data-account-id': account.id },
      h('td', { class: 'gpu-priority-cell' },
        h('span', { class: 'gpu-drag-grip', 'aria-hidden': 'true', title: 'Drag to change which account is tried first' }, '\u2261'),
        mono(Number.isFinite(account.priority) ? account.priority : '\u2014')),
      h('td', {}, account.label,
        account.id && account.id !== account.label
          ? h('span', { class: 'hint mono' }, account.id) : null),
      h('td', {}, mono(account.platform)),
      h('td', {}, mono(account.workspace)),
      h('td', {}, quotaCell(account)),
      h('td', { class: 'actions' },
        h('button', {
          class: 'btn btn-sm btn-ghost', type: 'button',
          'aria-label': 'Edit account ' + account.id,
          onclick: () => { void editAccountDialog(view, ctx, account); },
        }, 'Edit'),
        h('button', {
          class: 'btn btn-sm btn-ghost btn-quiet-danger', type: 'button',
          'aria-label': 'Delete account ' + account.id,
          onclick: () => { void deleteAccountFlow(view, ctx, account); },
        }, 'Delete'),
        h('button', {
          class: 'btn btn-sm btn-ghost', type: 'button',
          'aria-label': 'New deployment on account ' + account.id,
          title: 'Open the deploy window with this account already chosen',
          onclick: () => { void openDeployDialog(view, ctx, account.id, account.platform); },
        }, 'Deploy')));
      attachPriorityDrag(tr, account, index);
      return tr;
    });
    card.append(dataTable([
      { label: 'Priority', title: 'Lower numbers are tried first. Drag a row to change the order; accounts without a rank are tried last.' },
      { label: 'Account' },
      { label: 'Platform' },
      { label: 'Workspace' },
      { label: 'Quota (30d)', title: 'Attributed GPU spend this month against the ceiling you set; the spend the ledger could not tie to an account is reported below the table.' },
      { label: '' },
    ], rows));
    const note = unattributedNote(accounts, view.rentals);
    if (note) card.append(note);
    accountsBox.append(card);
  }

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
    // The lane facts each platform's quota panel reads: sourced rules from GET /api/gpu/lanes.
    lanes: [],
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
  // Only this platform's accounts: a recorded account bills through the platform it was recorded
  // for, so offering another platform's would be a click the validator has to refuse.
  const platformId = asString(draftGet(wizard.draft, 'platform')).trim();
  const accounts = listOf(wizard.accounts)
    .map(objectOf)
    .filter(Boolean)
    .filter((account) => !platformId || sameText(pick(account, 'platform'), platformId))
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
    }, id);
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

export function gpuChoices(catalog, platformId) {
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
      // The rate belongs beside the name: an operator picking a card is picking a price.
      // The catalogue records the hour where the platform publishes one; derive only when
      // it does not, so the number the picker shows is the number the platform bills.
      const perHour = asNumber(pick(gpu, 'price_usd_per_hour', 'usd_per_hour'));
      const perSecond = asNumber(pick(gpu, 'price_usd_per_second'));
      const hourly = perHour ?? (perSecond === null ? null : perSecond * 3600);
      const rate = hourly === null ? '' : ` · ${usd(hourly)}/h`;
      out.push({ value: id, label: `${label} — ${vram === null ? 'VRAM not reported' : bytesShort(vram)}${rate}` });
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
    // The account pick belongs to the old platform: a recorded account on one cannot bill a
    // deployment on another, so it is dropped rather than silently kept.
    draftSet(wizard.draft, 'accountId', '');
    draftSet(wizard.draft, 'selectedAccounts', null);
    // The plan default follows the platform: a plan table starts on "unknown" (a plan is never
    // inferred), none starts on "free" - the platform's quota rules describe a free allowance.
    draftSet(wizard.draft, 'plan',
      platformPlanOptions(asString(value).trim(), wizard.catalog) ? 'unknown' : 'free');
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
  const quota = platformQuotaBlock(asString(pick(platform, 'id')), wizard.lanes);
  if (quota) {
    parts.push(h('div', { class: 'gpu-plans' },
      h('h3', {}, `What ${asString(pick(platform, 'label', 'id'))} rations, in its own terms`),
      quota));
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

  // No plan table: the platform is quota-shaped, not plan-shaped (Kaggle's weekly GPU-hours,
  // Colab's compute units). The lane's own quota rules are the honest stand-in - the same
  // sentences the lanes route sources from the platform's documents - and a Modal-style ceiling
  // pair with both numbers at zero is never rendered as a plan statement.
  const quota = platformQuotaBlock(asString(pick(platform, 'id')), wizard.lanes);
  if (quota) {
    return h('div', { class: 'gpu-plans' },
      h('h3', {}, `What ${platformLabel} rations, in its own terms`),
      quota,
      richHint('The catalog carries no monthly plan table for this platform: its quota is not a monthly dollar plan. These rules are sourced facts; the live quota, where the lane can read one, is on the lane status route.'));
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
  // Columns follow the platform: a workspace only exists where the platform has one, and the
  // credential column names the platform's credential kind instead of Modal's word for it.
  const shape = platformAccountShape(platform);
  const hasWorkspace = Boolean(shape?.workspace);
  const credentialLabel = platformCredentialLabel(platform);
  const rows = accounts.map((a) => h('tr', {},
    h('td', {}, mono(a.id), a.label && a.label !== a.id ? h('div', { class: 'hint' }, a.label) : null),
    h('td', {}, a.plan || '—'),
    ...(hasWorkspace ? [h('td', {}, mono(a.workspace) || h('span', { class: 'hint' }, 'not recorded'))] : []),
    h('td', {}, a.fingerprint ? mono(a.fingerprint) : h('span', { class: 'hint' }, a.hasCredential ? 'stored' : 'not reported')),
    h('td', {}, ghostButton('Use this account', () => useAccount(a.id)))));
  return h('div', { class: 'gpu-existing' },
    h('h3', {}, 'Accounts already recorded for this platform'),
    dataTable([
      { label: 'Account' },
      { label: 'Plan' },
      ...(hasWorkspace ? [{ label: 'Workspace' }] : []),
      { label: credentialLabel },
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
  const [catalogResult, rentalsResult, lanesResult] = await Promise.allSettled([
    api.get('/api/gpu/catalog'),
    api.get('/api/gpu/rentals'),
    api.get('/api/lanes'),
  ]);
  if (catalogResult.status === 'rejected') throw catalogResult.reason;
  wizard.catalog = objectOf(catalogResult.value) ?? {};
  // Best-effort: the lane facts feed the quota panels; a failed read only removes them, it never
  // blocks the wizard.
  wizard.lanes = lanesResult.status === 'fulfilled'
    ? listOf(pick(objectOf(lanesResult.value) ?? {}, 'lanes')) : [];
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
    // The empty state names the platform the window is on, and the button records *that*
    // platform's credential shape - the account window reads the same platform id, so a Kaggle or
    // Colab operator is never handed Modal's form here.
    const platformId = asString(draftGet(wizard.draft, 'platform')).trim();
    const platform = setupPlatform(wizard.catalog, platformId);
    const label = asString(pick(platform, 'label')) || platformId || 'this platform';
    body.append(
      h('p', { class: 'hint' },
        'No ' + label + ' account is recorded yet. A deployment bills through an account, so one has to exist before a model can be recorded.'),
      h('div', { class: 'gpu-actions' }, button('Add a ' + label + ' account', async () => {
        close(false);
        await openAccountDialog(wizard.view, ctx, platformId);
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
async function openDeployDialog(view, ctx, presetAccountId, presetPlatformId = 'modal') {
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
      const platformId = asString(presetPlatformId).trim() || firstPlatformId(wizard.catalog);
      wizard.draft = objectOf(callModel(wizard, 'emptyDraft', null, platformId)) ?? { platform: platformId };
      // The plan default follows the platform: a plan table means "unknown" until the operator
      // says otherwise (a plan is never inferred); no table means "free", which is what the
      // platform's own quota rules describe.
      if (!asString(draftGet(wizard.draft, 'plan')).trim()) {
        draftSet(wizard.draft, 'plan', platformPlanOptions(platformId, wizard.catalog) ? 'unknown' : 'free');
      }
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

const PLATFORM_ACCOUNT_SHAPES = Object.freeze({
  modal: {
    credentialLabel: 'Credential',
    workspace: {
      label: 'Modal workspace', placeholder: 'mana', required: true,
      hint: 'Not a secret: the first half of every endpoint URL this workspace publishes.',
    },
    credential: [
      { name: 'tokenId', label: 'Modal proxy token id', placeholder: 'wk-...', secret: true,
        required: true, wire: 'token_id', pattern: { re: '^wk-', message: 'Proxy token ids start with wk-.' },
        hint: "The 'wk-...' half of the proxy token pair, sent as 'Modal-Key'. Stored in the vault." },
      { name: 'tokenSecret', label: 'Modal proxy token secret', placeholder: 'ws-...', secret: true,
        required: true, wire: 'token_secret', pattern: { re: '^ws-', message: 'Proxy token secrets start with ws-.' },
        hint: "The 'ws-...' half, sent as 'Modal-Secret'. Both halves are written as one entry." },
      { name: 'apiTokenId', label: 'Modal API key', placeholder: 'ak-...', secret: true,
        required: false, wire: 'api_token_id', pattern: { re: '^ak-', message: 'Modal API keys start with ak-.' },
        hint: "Optional. The 'ak-...' half of the Modal *API* token pair (the CLI/API credential), a different pair from the proxy tokens above. Written to its own vault entry." },
      { name: 'apiTokenSecret', label: 'Modal API secret', placeholder: 'as-...', secret: true,
        required: false, wire: 'api_token_secret', pattern: { re: '^as-', message: 'Modal API secrets start with as-.' },
        hint: "Optional. The 'as-...' half. Provide both halves or neither." },
    ],
    planSource: 'planLimits',
    quotaNote: "A Modal account is metered in dollars. The ceiling below is yours, not Modal's.",
    pairRule: { a: 'tokenId', b: 'tokenSecret', message: 'Provide both the API key and the API secret, or neither.' },
  },
  kaggle: {
    credentialLabel: 'KGAT token',
    workspace: null,
    credential: [
      { name: 'token', label: 'Kaggle KGAT token', placeholder: '...', secret: true,
        required: true, wire: 'token',
        hint: 'One opaque token: kaggle.json "key" value. Stored whole in the vault.' },
    ],
    planSource: 'laneQuota',
    quotaNote: "Kaggle has no dollar bill: free accounts carry a weekly GPU-hours allowance (30 h or sometimes higher), so the ceiling below is optional and off by default.",
    pairRule: null,
  },
  colab: {
    credentialLabel: 'OAuth grant',
    workspace: null,
    credential: [
      // Not required: Sign in with Google below stores the whole grant at colab:oauth, and the
      // Add account button then only records the account that names it. Requiring a token here
      // would make the button useless — the one path that can mint a renewable grant would end
      // at a form that refuses to be submitted without a hand-pasted, hour-long token.
      { name: 'accessToken', label: 'Colab OAuth access token', placeholder: 'ya29....', secret: true,
        required: false, hint: 'Optional when you sign in below: the sign-in stores the whole grant at colab:oauth. Fill it only to paste a grant by hand, in which case the lane cannot renew it unless you also give a refresh token.' },
      { name: 'refreshToken', label: 'Refresh token', placeholder: '1//...', secret: true,
        required: false, hint: 'Optional. Lets the lane renew the access token after it expires.' },
      { name: 'clientId', label: 'Client id', placeholder: '...-apps.googleusercontent.com', secret: false,
        required: false, hint: 'Optional. Only needed when the lane has to refresh the token itself.' },
      { name: 'clientSecret', label: 'Client secret', placeholder: '...', secret: true,
        required: false, hint: 'Optional. Only needed together with the client id, for a refresh.' },
      { name: 'scopes', label: 'Scopes', placeholder: 'https://www.googleapis.com/auth/colaboratory, https://www.googleapis.com/auth/colaboratory.readonly', secret: false,
        required: false, hint: 'Optional. Comma-separated scope URLs this grant holds. Leave blank if you do not know them: the lane pre-flights its write calls and reports a missing scope by name.' },
      { name: 'quotaProject', label: 'Quota project', placeholder: 'my-gcp-project', secret: false,
        required: false, hint: 'Optional. The Google Cloud project Colab API calls are billed against, sent as x-goog-user-project. Blank uses the published colab-cli project.' },
    ],
    planSource: 'laneQuota',
    quotaNote: 'Colab bills compute units, not dollars; the balance is not readable through the consumer API. The ceiling below is optional and off by default.',
    pairRule: { a: 'clientSecret', b: 'clientId', message: 'A client secret is only used to refresh, and a refresh needs the client id with it.' },
    laneLogin: true,
    // The grant is one document on the wire, not separate vault halves. Optional fields are sent
    // only when the operator typed them: an absent field is the lane's "I do not know this"
    // state, and an empty string would claim the grant holds an empty value.
    grant: (values) => ({
      ...(String(values.accessToken ?? '').trim() ? { access_token: String(values.accessToken ?? '').trim() } : {}),
      ...(String(values.refreshToken ?? '').trim() ? { refresh_token: String(values.refreshToken ?? '').trim() } : {}),
      ...(String(values.clientId ?? '').trim() ? { client_id: String(values.clientId ?? '').trim() } : {}),
      ...(String(values.clientSecret ?? '').trim() ? { client_secret: String(values.clientSecret ?? '').trim() } : {}),
      ...(String(values.scopes ?? '').trim()
        ? { scopes: String(values.scopes ?? '').split(',').map((scope) => scope.trim()).filter(Boolean) }
        : {}),
      ...(String(values.quotaProject ?? '').trim() ? { quota_project: String(values.quotaProject ?? '').trim() } : {}),
    }),
    // The lane answers with its own verdict about the grant just written: state, scopes,
    // can_refresh. That verdict is the difference between "recorded" and "the lane can use it".
    laneVerdict: true,
  },
});

/** The platform's own word for its credential, for column headers and result cards. */
function platformCredentialLabel(platformId) {
  return platformAccountShape(platformId)?.credentialLabel ?? 'Credential';
}

function platformAccountShape(platformId) {
  const key = asString(platformId).trim().toLowerCase();
  return Object.prototype.hasOwnProperty.call(PLATFORM_ACCOUNT_SHAPES, key)
    ? PLATFORM_ACCOUNT_SHAPES[key] : null;
}

function platformPlanOptions(platformId, catalog) {
  const platform = setupPlatform(objectOf(catalog) ?? {}, platformId);
  const plans = listOf(pick(platform, 'plans')).map(objectOf).filter(Boolean);
  if (plans.length) {
    return plans.map((plan) => ({
      value: asString(pick(plan, 'id')),
      label: asString(pick(plan, 'label')) || asString(pick(plan, 'id')),
    }));
  }
  // A catalog that carries no plan table for a platform this window knows is plan-shaped (the
  // live conductor always sends one) falls back to the model's own id list rather than turning
  // the operator's one answer into prose. A platform with no plans and no model entry stays
  // quota-shaped, which is the honest reading of an empty table.
  if (platformAccountShape(platformId)?.planSource === 'planLimits') {
    const ids = Object.keys(PLAN_LABELS);
    return ids.map((id) => ({ value: id, label: PLAN_LABELS[id] ?? id }));
  }
  return null;
}

function platformPlanRow(platformId, values, { catalog = null, lanes = null } = {}) {
  const shape = platformAccountShape(platformId);
  const plans = shape?.planSource === 'planLimits' ? platformPlanOptions(platformId, catalog) : null;
  if (plans) {
    // Unknown joins the catalog's own plans: an account's plan is never inferred, so the operator
    // must always be able to answer "I do not know which plan this is" and have it recorded as
    // that, not rendered as free or as paid.
    const options = plans.slice();
    if (!options.some((option) => option.value === 'unknown')) {
      options.push({ value: 'unknown', label: PLAN_LABELS.unknown ?? 'Unknown' });
    }
    if (!options.some((option) => option.value === values.plan)) values.plan = 'unknown';
    const select = h('select', { class: 'input', onchange: (e) => { values.plan = e.target.value; } },
      ...options.map((plan) => h('option', { value: plan.value, selected: plan.value === values.plan }, plan.label)));
    select.dataset.field = 'plan';
    select.setAttribute('data-field', 'plan');
    return field('Plan', select, {
      hint: 'The plan the account bills on. Unknown is a real answer and is never rendered as free or as paid.',
    });
  }
  const quota = platformQuotaBlock(platformId, lanes);
  return h('div', { class: 'field' },
    h('label', {}, 'Billing'),
    quota ?? h('p', { class: 'hint' },
      'This platform publishes no plan table and no quota rule was recorded; the account is recorded with plan "free".'),
  );
}

function platformQuotaBlock(platformId, lanes) {
  const wanted = asString(platformId).trim().toLowerCase();
  const lane = listOf(lanes).map(objectOf).filter(Boolean)
    .find((row) => sameText(pick(row, 'id'), wanted));
  const parts = [];
  for (const rule of listOf(pick(lane, 'quota')).map(objectOf).filter(Boolean)) {
    const what = asString(pick(rule, 'what'));
    const limit = asString(pick(rule, 'limit'));
    const reset = asString(pick(rule, 'reset'));
    if (!limit) continue;
    const href = safeHref(pick(rule, 'source'));
    const label = reset ? what + ' \u00b7 resets ' + reset : what;
    parts.push(h('li', { class: 'gpu-quota-rule' },
      h('strong', {}, label ? label + ': ' : ''),
      ...inlineNodes(limit),
      href ? h('a', { class: 'mono gpu-prov-src', href, target: '_blank', rel: 'noopener noreferrer' }, 'source') : null,
    ));
  }
  return parts.length ? h('ul', { class: 'gpu-quota-rules' }, ...parts) : null;
}

// -- Add an account -------------------------------------------------------------------------
//
// Shaped like the provider form in #/providers: one labelled field per value, its hint under it, a
// secret that is written once and only ever shown back as a fingerprint, and problems pinned to the
// field that caused them. The platform decides which fields exist: Modal needs a workspace and the
// two-half proxy pair; Kaggle needs one opaque KGAT token and no workspace.
/**
 * The Colab browser-login block inside the Add account window.
 *
 * One button. Clicking it starts the conductor's loopback OAuth flow, opens Google's consent
 * page in a new tab, and waits for the completion call to resolve — the same single-click
 * shape the provider page's OAuth sign-ins use. When it resolves, the grant is already in the
 * vault and the window closes; the account fields the operator was filling in stay untouched,
 * because the login stores the grant under the lane's own vault id and the operator still
 * names the account record themselves.
 */
function colabLoginSection() {
  const progress = h('div', { class: 'hint', style: 'margin-top:4px;' });
  const signIn = h('button', { class: 'btn btn-ghost', type: 'button' }, 'Sign in with Google');
  signIn.addEventListener('click', async () => {
    if (signIn.disabled) return;
    signIn.disabled = true;
    progress.replaceChildren(spinner(), ' Starting the sign-in…');
    try {
      const start = await api.post('/api/gpu/lanes/colab/login', {});
      const url = start.authorization_url;
      if (!url) throw new Error('The conductor returned no authorization URL.');
      window.open(url, '_blank', 'noopener,noreferrer');
      progress.replaceChildren(
        spinner(),
        ' Waiting for you to finish in the Google tab… ',
        h('a', { href: url, target: '_blank', rel: 'noopener noreferrer' }, 'Reopen the page'),
      );
      // Name the attempt: the conductor answers exactly this session, so a stray or retried
      // completion from another window can never consume this sign-in.
      const done = await api.post('/api/gpu/lanes/colab/login/complete', {
        session_id: start.session_id,
      });
      const lane = done.lane ?? {};
      progress.replaceChildren(
        h('span', {}, 'Signed in as '),
        h('strong', {}, done.account?.label || done.account?.email || done.account?.id || 'your Google account'),
        h('span', {}, ' — lane state: ' + (lane.state ?? 'unknown') + '. Close this window and add the account record to name it.'),
      );
      signIn.textContent = 'Signed in';
      // The window stays open on purpose: the sign-in wrote the grant, and the account record
      // that names it is the form the operator is already looking at. Closing here would send
      // them back to the list to start a second Add account window for the same sign-in.
    } catch (error) {
      const message = error?.message ?? String(error);
      progress.replaceChildren(errorBlock(message));
      signIn.disabled = false;
      signIn.textContent = 'Sign in with Google';
    }
  });
  return h('div', { style: 'margin-top:10px;' },
    h('p', { class: 'hint' },
      'Sign in first: Google\'s consent page opens in a new tab and the whole grant — access token, refresh token and the client it was minted for — is stored at colab:oauth. Then press Add account: the fields above can stay empty, and this is the only path that stores a grant the lane can renew by itself.'),
    h('div', { class: 'toolbar' }, signIn),
    progress,
  );
}

async function openAccountDialog(view, ctx, presetPlatformId = 'modal') {
  const mod = await import('./gpu-setup-model.js').catch(() => null);
  const wizard = freshWizard();
  wizard.mod = mod ?? {};
  wizard.view = view;
  // The per-platform facts the form is drawn from. Both reads are best-effort: a catalog or lane
  // route that fails degrades the window to the credential table below, never to a Modal-shaped
  // guess about some other platform's billing.
  const [catalogResult, lanesResult] = await Promise.allSettled([
    api.get('/api/gpu/catalog'),
    api.get('/api/lanes'),
  ]);
  wizard.catalog = catalogResult.status === 'fulfilled' ? objectOf(catalogResult.value) ?? {} : {};
  const laneRows = lanesResult.status === 'fulfilled'
    ? listOf(pick(objectOf(lanesResult.value) ?? {}, 'lanes')) : [];
  // One value per field. The platform starts from the preset - a per-account or per-empty-state
  // call lands on the platform it came from - and the plan default follows it: a plan table means
  // "unknown" until the operator says otherwise (a plan is never inferred); no table means "free".
  // A token is never echoed back into this window after a save.
  const startPlatform = asString(presetPlatformId).trim() || 'modal';
  const values = {
    id: '', label: '', platform: startPlatform,
    plan: platformPlanOptions(startPlatform, wizard.catalog) ? 'unknown' : 'free',
    workspace: '', token: '', tokenId: '', tokenSecret: '', apiTokenId: '', apiTokenSecret: '',
    quotaUsd: '', accessToken: '', refreshToken: '', clientId: '', clientSecret: '', scopes: '',
    quotaProject: '',
  };
  const root = dialogRoot();
  const state = { busy: false, error: null, result: null };

  const done = contentDialog(root, 'Add an account', (body, close) => {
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

    function platformSelect() {
      // Three platforms, three credential shapes: Modal's two-half proxy pair, Kaggle's one opaque
      // KGAT token, and Colab's OAuth grant. The hint is the platform's own contract, not a
      // description of the form below it.
      const options = [
        { value: 'modal', label: 'Modal', hint: 'Serving: deployments run Modal apps and bill per second.' },
        { value: 'kaggle', label: 'Kaggle', hint: 'Fine-tune lane: notebook runs bill Kaggle\'s weekly GPU quota.' },
        { value: 'colab', label: 'Colab', hint: 'Consumer Google Colab: the credential is one OAuth grant, stored at the lane\'s fixed vault entry (colab:oauth).' },
      ];
      const select = h('select', {
        class: 'input', name: 'platform',
        onchange: (e) => {
          values.platform = e.target.value;
          // The plan default follows the platform: a plan table starts on "unknown" (a plan is
          // never inferred), none starts on "free" - its quota rules describe a free allowance.
          values.plan = platformPlanOptions(values.platform, wizard.catalog) ? 'unknown' : 'free';
          state.error = null;
          paint();
        },
      }, ...options.map((o) => h('option', { value: o.value, selected: o.value === values.platform }, o.label)));
      // Same dual slot as the other controls: applyFieldErrors reads the dataset, a selector the
      // attribute.
      select.dataset.field = 'platform';
      select.setAttribute('data-field', 'platform');
      return select;
    }

    /**
     * The lane's verdict, worded for an operator. `ready` says the lane can act; the refusal
     * states name themselves because the conductor's message is the honest one and quoting it
     * beats paraphrasing it.
     */
    function laneStateText(result) {
      if (result.laneState === 'ready') return 'ready';
      if (result.laneState === 'scope_insufficient') return 'scope_insufficient';
      if (result.laneState === 'needs_oauth') return 'needs_oauth';
      return result.laneState || 'unknown';
    }

    function paint() {
      body.replaceChildren();
      // The platform's own row drives everything below: which fields exist, which are required,
      // what the billing block says. A platform with no row gets the shared fields only.
      const shape = platformAccountShape(values.platform);
      const platformRow = setupPlatform(wizard.catalog, values.platform);
      if (state.result) {
        // A lane-backed grant is only "recorded" when the lane can use it: the verdict below is
        // the lane's own answer (the same document the lane status route reports), so a grant the
        // lane cannot use is never dressed up as a success.
        const laneLine = state.result.laneState
          ? [
              ['Lane verdict', laneStateText(state.result)],
              ...(state.result.laneScopes.length ? [['Scopes', state.result.laneScopes.join(', ')]] : []),
              ...(state.result.laneCanRefresh == null ? [] : [['Can refresh', state.result.laneCanRefresh ? 'yes' : 'no']]),
            ]
          : [];
        body.append(
          h('h3', {}, 'Recorded'),
          kv([
            ['Account', state.result.id],
            ['Plan', state.result.plan],
            ...(state.result.workspace ? [['Workspace', state.result.workspace]] : []),
            ['Vault entry', state.result.vaultId || 'written'],
            ['Fingerprint', state.result.fingerprint || 'not returned'],
            ...laneLine,
            ...(state.result.apiVaultId ? [['API credential', state.result.apiVaultId], ['API fingerprint', state.result.apiFingerprint || 'not returned']] : []),
          ]),
          h('p', { class: 'hint' },
            'The credential is in the vault. It is never rendered back, and no response carries it. Deployments now name this account by id.'),
          ...(state.result.laneState === 'needs_oauth' || state.result.laneState === 'credential_error'
            ? [h('p', { class: 'hint' },
                'The lane reports it cannot use this credential yet — check the fields above, then see the lane status route for the exact reason.'),]
            : []),
          formActions(button('Done', () => close(true), { className: 'btn btn-primary' })),
        );
        return;
      }
      fields.replaceChildren(
        field('Account id', textInput('id', { placeholder: 'mana-modal' }), {
          hint: 'A local identifier, and the name of the vault entry. Letters, digits, dashes.',
        }),
        field('Label', textInput('label', {
          placeholder: (asString(pick(platformRow, 'label')) || values.platform) + ' — main',
        }), { hint: 'Optional. Shown on the list so two accounts are told apart by something other than an id.' }),
        field('Platform', platformSelect(), {
          hint: asString(pick(platformRow, 'deployment', 'explain'))
            || 'This platform has no catalog row, so its deployment mechanism is unknown here.',
        }),
        ...(shape?.workspace ? [
          field(shape.workspace.label, textInput('workspace', { placeholder: shape.workspace.placeholder }), {
            hint: shape.workspace.hint,
          }),
        ] : []),
        platformPlanRow(values.platform, values, { catalog: wizard.catalog, lanes: laneRows }),
        // The dollar ceiling is Modal's measurement. A platform that rations in GPU-hours or
        // compute units gets its own terms stated instead of a field that would misrepresent it.
        ...(shape?.planSource === 'planLimits' ? [
          field('Monthly quota (USD)', textInput('quotaUsd', { placeholder: '30', type: 'text' }), {
            hint: shape.quotaNote
              ?? 'Optional ceiling you are willing to spend on this account per month. The Accounts table measures attributed GPU spend against it. Empty means no ceiling.',
          }),
        ] : [
          field('Quota', h('div', { class: 'hint' }, shape?.quotaNote
            ?? 'This platform has no dollar ceiling in the catalogue.'), {
            hint: 'Stated by the platform, not converted into dollars here.',
          }),
        ]),
        ...(shape?.credential ?? []).map((cred) => field(cred.label, textInput(cred.name, {
          placeholder: cred.placeholder, type: cred.secret ? 'password' : 'text',
        }), { hint: cred.hint })),
        ...(!shape ? [
          h('p', { class: 'hint' },
            'No credential shape is recorded for platform "' + values.platform + '". The account is still recordable: fill in whatever the platform gave you under "Label", and the conductor validates it on submit.'),
        ] : []),
      );
      body.append(
        h('p', { class: 'hint' },
          'An account is what a deployment bills through. Several deployments may name the same account, and the same model and card may be recorded under several accounts.'),
        h('p', { class: 'hint' },
          'The credential is written to the vault once. This window never reads it back and the response carries only a fingerprint.'),
        fields,
      );
      if (shape?.laneLogin) {
        body.append(colabLoginSection());
      }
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
      const shape = platformAccountShape(values.platform);
      const missing = [];
      if (!values.id.trim()) missing.push({ field: 'id', message: 'An account id is required.' });
      else if (!/^[a-z0-9][a-z0-9._-]*$/i.test(values.id.trim())) missing.push({ field: 'id', message: 'Letters, digits, dots, dashes and underscores; it becomes a vault entry name.' });
      // Required fields, prefixes and pair rules all come from the platform's own row: a platform
      // that needs only one token never inherits Modal's two-half rule, and adding a platform
      // means adding a row rather than a branch here.
      if (!shape) {
        // No row for this platform: say so rather than guess a shape for it.
        missing.push({ field: 'platform', message: 'No credential shape is recorded for platform "' + values.platform + '". Record it through the conductor, which validates the platform directly.' });
      } else {
        for (const cred of shape.credential) {
          const value = String(values[cred.name] ?? '').trim();
          if (cred.required && !value) {
            missing.push({ field: cred.name, message: cred.label + ' is required.' });
          } else if (cred.pattern && value && !new RegExp(cred.pattern.re).test(value)) {
            missing.push({ field: cred.name, message: cred.pattern.message });
          }
        }
        if (shape.workspace?.required && !values.workspace.trim()) {
          missing.push({ field: 'workspace', message: 'The Modal workspace is required: without it no endpoint URL can be derived.' });
        }
        if (shape.pairRule) {
          const a = String(values[shape.pairRule.a] ?? '').trim();
          const b = String(values[shape.pairRule.b] ?? '').trim();
          if (a && !b) missing.push({ field: shape.pairRule.a, message: shape.pairRule.message });
        }
      }
      // The dollar ceiling is the plan-shaped platform's measurement. Nothing is sent for a
      // platform that rations in GPU-hours or compute units, so a value typed before switching
      // platform cannot ride along as a dollar figure the operator never meant.
      const quotaRaw = shape?.planSource === 'planLimits' ? values.quotaUsd.trim() : '';
      let quotaValue;
      if (quotaRaw) {
        quotaValue = Number(quotaRaw);
        if (!Number.isFinite(quotaValue) || quotaValue < 0) missing.push({ field: 'quotaUsd', message: 'The quota must be a non-negative number of dollars, or empty for no ceiling.' });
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
          accountMode: 'new',
          accountId: values.id.trim(),
          accountLabel: values.label.trim(),
          platform: values.platform,
          // A platform with no plan table records "free": that is what its quota rules describe,
          // and "unknown" would claim the platform might have a paid tier nobody has seen.
          plan: values.plan || (platformPlanOptions(values.platform, wizard.catalog) ? 'unknown' : 'free'),
          workspace: values.workspace.trim(),
          quotaUsd: quotaRaw ? quotaValue : undefined,
        };
        // The credential fields on the wire are exactly the platform's shape: each row names the
        // wire field the conductor validates for it (or builds its own grant document), so a
        // platform's fields are never sent beside another platform's.
        const wireAccount = {
          id: payload.accountId,
          label: payload.accountLabel,
          platform: payload.platform,
          plan: payload.plan,
          workspace: payload.workspace || undefined,
          quota_usd: payload.quotaUsd,
        };
        if (shape?.grant) {
          // Only send a grant the operator actually filled in. An empty document would claim a
          // pasted credential and be refused by the conductor, when the real answer is that the
          // sign-in above already stored one at the lane's vault id.
          const grant = shape.grant(values);
          if (Object.keys(grant).length) wireAccount.oauth_grant = grant;
        } else if (shape) {
          for (const cred of shape.credential) {
            const value = String(values[cred.name] ?? '').trim();
            if (value && cred.wire) wireAccount[cred.wire] = value;
          }
        }
        const wire = { action: 'create-account', account: wireAccount };
        const response = objectOf(await api.post('/api/gpu/apply', wire)) ?? {};
        // The lane's verdict about the grant just written: state, scopes, can_refresh. For
        // Colab this is the difference between "recorded" and "the lane can use it", and the
        // recorded card says which one happened.
        const lane = objectOf(response.colab_lane) ?? {};
        const platformLabel = asString(pick(setupPlatform(wizard.catalog, values.platform), 'label')) || values.platform;
        state.result = {
          id: asString(pick(response, 'account_id')) || payload.accountId,
          plan: payload.plan,
          workspace: payload.workspace,
          vaultId: asString(pick(objectOf(response.vault) ?? {}, 'secret_id', 'id'))
            || asString(pick(objectOf(response.lane_vault) ?? {}, 'credential_id')),
          fingerprint: asString(pick(objectOf(response.vault) ?? {}, 'fingerprint'))
            || asString(pick(objectOf(response.lane_vault) ?? {}, 'fingerprint')),
          apiVaultId: asString(pick(objectOf(response.api_vault) ?? {}, 'credential_id')),
          apiFingerprint: asString(pick(objectOf(response.api_vault) ?? {}, 'fingerprint')),
          laneState: shape?.laneVerdict ? asString(pick(lane, 'state')) : '',
          laneScopes: shape?.laneVerdict ? listOf(pick(lane, 'scopes')).map(asString) : [],
          laneCanRefresh: shape?.laneVerdict ? pick(lane, 'can_refresh') : null,
        };
        for (const row of Object.values(PLATFORM_ACCOUNT_SHAPES)) {
          for (const cred of row.credential) values[cred.name] = '';
        }
        if (ctx && typeof ctx.toast?.success === 'function') {
          ctx.toast.success(platformLabel + ' account recorded.');
        }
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
    platform: existing?.platform ?? 'modal',
    plan: existing?.plan ?? 'unknown',
    workspace: existing?.workspace ?? '',
    quotaUsd: Number.isFinite(existing?.quotaUsd) ? String(existing.quotaUsd) : '',
  };
  // Rotation inputs start blank on purpose: blank means keep the stored value, and the stored
  // credential is shown as a fingerprint, never as a value. One slot per credential field the
  // platform's shape names, so the form and the payload cannot drift apart.
  for (const row of Object.values(PLATFORM_ACCOUNT_SHAPES)) {
    for (const cred of row.credential) values[cred.name + 'Rotate'] = '';
  }
  const root = dialogRoot();
  const state = { busy: false, error: null, result: null };

  const done = contentDialog(root, 'Edit account', (body, close) => {
    const fields = h('div', { class: 'form-fields' });
    const actions = h('div', { class: 'dialog-actions' });

    function textInput(name, { placeholder = '', type = 'text', readonly = false } = {}) {
      const input = h('input', {
        class: 'input', type, name, placeholder, autocomplete: 'off', spellcheck: 'false',
        readonly, disabled: readonly,
        oninput: (e) => { values[name] = e.target.value; },
      });
      // Open on the stored value: a field the operator never touches round-trips unchanged,
      // and the dialog shows what is recorded instead of an empty form.
      if (values[name] !== undefined && values[name] !== null && values[name] !== '') {
        input.value = String(values[name]);
        input.setAttribute('value', String(values[name]));
      }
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
            ...(state.result.plan ? [['Plan', state.result.plan]] : []),
            ...(state.result.workspace ? [['Workspace', state.result.workspace]] : []),
            [state.result.credentialLabel, state.result.fingerprint || 'unchanged'],
            ...(state.result.apiFingerprint !== undefined
              ? [['API credential', state.result.apiFingerprint || 'unchanged']] : []),
          ]),
          h('p', { class: 'hint' },
            'Fields left blank keep their current vault values. The secret is never rendered back.'),
          formActions(button('Done', () => close(true), { className: 'btn btn-primary' })),
        );
        return;
      }
      // The same platform table the Add window reads: which fields exist, which rotate a stored
      // credential, and which platform has a workspace at all. The platform itself is fixed here -
      // changing it would silently re-point an account every existing rental bills through.
      const shape = platformAccountShape(values.platform);
      const rotateName = (cred) => (cred.secret ? cred.name + 'Rotate' : cred.name);
      fields.replaceChildren(
        field('Account id', textInput('id', { readonly: true })),
        field('Label', textInput('label'), { hint: 'Shown on the list.' }),
        field('Platform', h('input', { class: 'input', value: values.platform, readonly: true, disabled: true })),
        ...(shape?.workspace ? [
          field(shape.workspace.label, textInput('workspace'), { hint: shape.workspace.hint }),
        ] : []),
        ...(shape?.credential ?? []).map((cred) => field(cred.label + ' (blank = keep)', textInput(rotateName(cred), {
          placeholder: cred.placeholder, type: cred.secret ? 'password' : 'text',
        }), {
          hint: existing?.hasCredential
            ? 'Only to rotate. A value is stored; leave blank to keep it.'
            : cred.hint,
        })),
        field('Stored credential', h('div', { class: 'hint mono' },
          existing?.fingerprint
            ? 'fingerprint ' + existing.fingerprint
            : (!existing?.hasCredential && shape?.credential.length === 1
              ? 'none stored yet'
              : 'stored in the vault, shown only as a fingerprint'))),
        // Plan and quota follow the platform exactly as they do in the Add window: only a
        // platform with a plan table is asked for a plan, and the quota line is its own terms.
        ...(shape?.planSource === 'planLimits' ? [
          field('Plan', (() => {
            const ids = Object.keys(PLAN_LABELS);
            const select = h('select', { class: 'input', onchange: (e) => { values.plan = e.target.value; } },
              ...ids.map((id) => h('option', { value: id, selected: id === values.plan }, PLAN_LABELS[id] ?? id)));
            select.dataset.field = 'plan';
            select.setAttribute('data-field', 'plan');
            return select;
          })(), { hint: 'Unknown is a real answer and is never rendered as free or as paid.' }),
          field('Monthly quota (USD)', textInput('quotaUsd', { placeholder: '30' }), {
            hint: 'Ceiling you are willing to spend on this account per month. Empty clears it; the Accounts table measures attributed GPU spend against it.',
          }),
        ] : [
          field('Quota', h('div', { class: 'hint' }, shape?.quotaNote
            ?? 'This platform has no monthly dollar ceiling in the catalogue.'), {
            hint: 'The platform rations its own way; the lane facts carry the rules that are sourced.',
          }),
        ]),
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
      const shape = platformAccountShape(values.platform);
      const rotate = (cred) => String(values[cred.name + 'Rotate'] ?? '').trim();
      // The rows carry their own contract: prefixes on the fields, and the pair rule as all-or-
      // nothing halves. Rotation reuses exactly the checks the Add window runs, because the
      // conductor validates a rotated value like a new one.
      for (const cred of shape?.credential ?? []) {
        const value = rotate(cred);
        if (cred.pattern && value && !new RegExp(cred.pattern.re).test(value)) {
          missing.push({ field: cred.name + 'Rotate', message: cred.pattern.message });
        }
      }
      if (shape?.pairRule) {
        const a = rotate({ name: shape.pairRule.a });
        const b = rotate({ name: shape.pairRule.b });
        if (a && !b) missing.push({ field: shape.pairRule.a + 'Rotate', message: shape.pairRule.message });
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
            workspace: values.workspace.trim() || undefined,
            quota_usd: values.quotaUsd.trim() === '' ? null : Number(values.quotaUsd),
          },
        };
        // Only the fields the operator filled are sent: a blank rotation box means "keep", and
        // sending an empty string would rotate the credential to nothing.
        for (const cred of shape?.credential ?? []) {
          const value = rotate(cred);
          if (value && cred.wire) payload.account[cred.wire] = value;
        }
        if (shape?.grant) {
          // A grant-style credential (Colab) is one document, not separate vault halves, so the
          // rows are re-mapped under their own names and the same builder the Add window uses
          // produces the object. Without this the Save window had grant fields on screen that it
          // never sent, and the only way to re-point a stored grant at another quota project was
          // to delete the account — losing its ledger rows and combo-step selections.
          const filled = {};
          for (const cred of shape.credential) {
            filled[cred.name] = values[cred.secret ? cred.name + 'Rotate' : cred.name];
          }
          const grant = shape.grant(filled);
          if (Object.keys(grant).length) payload.account.oauth_grant = grant;
        }
        const response = objectOf(await api.post('/api/gpu/apply', payload)) ?? {};
        state.result = {
          id: asString(pick(response, 'account_id')) || payload.account.id,
          // Only what the platform has: a Kaggle or Colab account has no plan select and no second
          // credential pair, so the card must not invent a row for either.
          plan: shape?.planSource === 'planLimits' ? payload.account.plan : '',
          workspace: shape?.workspace ? payload.account.workspace : '',
          credentialLabel: platformCredentialLabel(values.platform),
          fingerprint: asString(pick(objectOf(response.vault) ?? {}, 'fingerprint'))
            || asString(pick(objectOf(response.lane_vault) ?? {}, 'fingerprint')),
          // The optional second pair is a Modal concept: the row names it, other platforms have
          // no api_vault to report, so the card grows no row for one.
          ...(shape?.credential.some((cred) => cred.wire === 'api_token_id')
            ? { apiFingerprint: asString(pick(objectOf(response.api_vault) ?? {}, 'fingerprint')) } : {}),
        };
        for (const row of Object.values(PLATFORM_ACCOUNT_SHAPES)) {
          for (const cred of row.credential) values[cred.name + 'Rotate'] = '';
        }
        if (ctx && typeof ctx.toast?.success === 'function') ctx.toast.success('Account updated.');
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
  // The dialog opens on the deployment's stored values: every input shows what is
  // recorded, greyed inputs are the fields the operator cannot change here, and the
  // inputs are prefilled so saving without touching a field keeps it. An empty optional
  // input is sent as null (clear); an absent field is never sent (keep).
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
  // What the deployment actually bills through, shown greyed under the editable fields: the
  // accounts are changed from the row (click an account chip) or by toggling, not from this
  // dialog, and the window must not pretend to edit what it cannot.
  const accountList = Array.isArray(dep?.accounts) && dep.accounts.length
    ? dep.accounts
    : [{ id: dep?.accountId, enabled: true }];
  const root = dialogRoot();
  const state = { busy: false, error: null, result: null };
  // Fields the operator actually edited, by name. A field never touched is not sent as a
  // clear: "blank because I never opened it" and "blank because I emptied it" are
  // different intents, and the conductor needs the second one only.
  const touched = {};

  const done = contentDialog(root, 'Edit deployment', (body, close) => {
    const fields = h('div', { class: 'form-fields' });
    const actions = h('div', { class: 'dialog-actions' });

    function textInput(name, { placeholder = '', type = 'text', readonly = false } = {}) {
      const input = h('input', {
        class: 'input', type, name, placeholder, autocomplete: 'off', spellcheck: 'false',
        readonly, disabled: readonly,
        oninput: (e) => { values[name] = e.target.value; touched[name] = true; },
      });
      // The stored value goes in through both slots: the property is what a real DOM
      // renders and what the stub in the tests reads, and the attribute keeps the field
      // discoverable the way applyFieldErrors finds it.
      if (values[name] !== undefined && values[name] !== null && values[name] !== '') {
        input.value = String(values[name]);
        input.setAttribute('value', String(values[name]));
      }
      input.dataset.field = name;
      input.setAttribute('data-field', name);
      return input;
    }
    function numberInput(name, { placeholder = '', readonly = false } = {}) {
      const input = h('input', {
        class: 'input', type: 'number', name, placeholder, min: '0', step: '1', inputmode: 'numeric',
        readonly, disabled: readonly,
        oninput: (e) => { values[name] = e.target.value; touched[name] = true; },
      });
      if (values[name] !== undefined && values[name] !== null && values[name] !== '') {
        input.value = String(values[name]);
        input.setAttribute('value', String(values[name]));
      }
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
        field('Endpoint URL override (blank = derive)', textInput('baseUrl'), { hint: 'Only needed when `modal deploy` printed a different URL. Blank keeps the derived URL.' }),
        field('vLLM startup flags (one per line)',
          h('textarea', {
            class: 'input', rows: '5', 'data-field': 'startupFlags',
            'aria-label': 'vLLM startup flags, one per line',
            oninput: (e) => { values.startupFlags = e.target.value; touched.startupFlags = true; },
          }), { hint: 'Each line becomes one argument passed to `vllm serve` (e.g. --enable-prefix-caching, --gpu-memory-utilization 0.9, --max-num-batched-tokens).' }),
      );
      // Prefill the flags textarea through the property and the attribute both, the way the
      // inputs above do — a field the operator did not touch must still show what is stored.
      const flagsArea = fields.querySelector('textarea[data-field="startupFlags"]');
      if (flagsArea) {
        flagsArea.value = values.startupFlags;
      }
      // Greyed, not editable: the accounts this deployment bills through. Click a chip on
      // the row to enable or disable one; this window only edits the model.
      fields.append(
        field('Accounts (set on the deployment row)', h('div', { class: 'gpu-dep-accounts' },
          ...accountList.map((entry) => h('span', {
            class: 'gpu-dep-account' + (entry.enabled !== false ? ' is-on' : ' is-off'),
          }, entry.id + (entry.enabled === false ? ' (off)' : '')))),
        { hint: 'Greyed on purpose: this window edits the model, not the account set. Click an account chip on the deployment row to toggle it.' }),
      );
      body.append(
        h('p', { class: 'hint' },
          'Only the fields you change are written: everything else keeps its stored value. Changing the model, GPU or count revalidates against the catalog. Startup flags are passed verbatim after the generated vLLM arguments.'),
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
      // Only the new information overrides. The dialog was opened on the stored record, so
      // each field the operator actually touched is sent, and a field left as it opened is
      // sent too (same value, no drift). Optional numeric fields and the endpoint override
      // distinguish "cleared here" (null) from "never mentioned" (absent), which the
      // conductor honors: null clears the stored optional, absence keeps it.
      const deployment = {
        repo: values.repo.trim(),
        gpu: values.gpu.trim(),
        gpu_count: Math.max(1, Math.trunc(Number(values.gpuCount) || 1)),
        weight_quant: values.weightQuant.trim() || 'none',
        kv_cache_dtype: values.kvCacheDtype.trim() || 'auto',
      };
      if (values.maxModelLen !== '') {
        deployment.max_model_len = Math.max(0, Math.trunc(Number(values.maxModelLen) || 0));
      } else if (touched.maxModelLen) {
        deployment.max_model_len = null;
      }
      if (values.maxNumSeqs !== '') {
        deployment.max_num_seqs = Math.max(1, Math.trunc(Number(values.maxNumSeqs) || 1));
      } else if (touched.maxNumSeqs) {
        deployment.max_num_seqs = null;
      }
      if (values.shutdownCooldown !== '') {
        deployment.shutdown_cooldown_secs = Math.max(0, Math.trunc(Number(values.shutdownCooldown) || 0));
      } else if (touched.shutdownCooldown) {
        deployment.shutdown_cooldown_secs = null;
      }
      if (values.baseUrl.trim()) {
        deployment.base_url = values.baseUrl.trim();
      } else if (touched.baseUrl) {
        deployment.base_url = null;
      }
      const flags = values.startupFlags.split('\n').map((s) => s.trim()).filter(Boolean);
      if (flags.length) deployment.startup_flags = flags;
      else if (touched.startupFlags) deployment.startup_flags = [];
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
/// Delete a deployment, with the combos that hold it named before anything is thrown away.
///
/// The conductor refuses while a combo still routes through the provider, which dead-ends the
/// operator: the button is here and the combo is on another page. So the confirmation names the
/// combos, and accepting it sends `force` to drop those steps in the same write.
async function deleteDeploymentFlow(view, ctx, dep) {
  const holders = listOf(dep.comboIds).map((id) => String(id)).filter(Boolean);
  const inCombos = holders.length
    ? ` It is a step of ${holders.length} combo${holders.length === 1 ? '' : 's'} (${holders.join(', ')}), which will drop that step; a combo whose only step this is goes with it.`
    : '';
  const ok = await (ctx.confirm ? ctx.confirm({
    title: `Delete deployment “${dep.providerId}”?`,
    message: 'The provider and route are removed.' + inCombos
      + ' Any client still asking for this model will fail until it is pointed elsewhere.',
    confirmLabel: 'Delete deployment',
    danger: true,
  }) : Promise.resolve(true));
  if (!ok) return;
  try {
    const payload = { action: 'delete-deployment', provider_id: dep.providerId };
    if (holders.length) payload.force = true;
    const body = await api.post('/api/gpu/apply', payload);
    if (ctx && typeof ctx.toast?.success === 'function') {
      // Name what the server said it removed. A combo that existed only to reach this provider
      // is gone too, and an operator who is not told that will go looking for it later.
      const gone = listOf(body?.deleted_combos).length;
      const dropped = holders.length
        ? `dropped its step from ${holders.length} combo${holders.length === 1 ? '' : 's'}`
        : '';
      const also = gone
        ? `${dropped ? '; ' : ''}removed ${gone} combo${gone === 1 ? '' : 's'} left empty`
        : '';
      ctx.toast.success(dropped || also
        ? `Deployment deleted; ${dropped}${also}.`
        : 'Deployment deleted.');
    }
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

/// The three lifecycle verbs, one row each. `Deploy now` runs the recorded bundle again; `Stop`
/// releases the card (and its billing); `Restart` rolls new containers from the same app
/// version. Busy is tracked per deployment so a second press is refused while one runs, and the
/// answer is parked on the view keyed by provider so the repaint renders it under its row.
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
  // The conductor answers a lifecycle call with `accounts` (the per-account rows) and
  // `applies_on` (the string "immediately" or "never"). Reading `applies_on` first made every
  // row disappear: it is a string, `listOf` returns [] for a non-array, and the panel then
  // claimed there was no per-account detail for an answer that carried it.
  const bodyBox = objectOf(outcome.body ?? {});
  const rows = listOf(pick(bodyBox, 'accounts')).map(objectOf).filter(Boolean);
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


