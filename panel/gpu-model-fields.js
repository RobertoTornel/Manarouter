import { api } from './api.js';
import { errorBlock, field, h } from './dom.js';
import { formatCompact } from './format.js';
import { engineKvDtypes, engineQuants, maxConcurrency } from './gpu-setup-model.js';

export function modelFields(draft, { gguf = false, basalt = false, required = false, signal, onChange } = {}) {
  const model = h('input', { class: 'input', 'data-field': 'repo', placeholder: 'owner/repo',
    value: draft.repo, required });
  const revision = h('input', { class: 'input', 'data-field': 'revision',
    placeholder: 'main', value: draft.revision ?? '' });
  const files = h('datalist', { id: 'gpu-gguf-files' });
  const file = h('input', { class: 'input mono', 'data-field': 'modelFile',
    list: files.id, placeholder: 'Choose by weight quant', value: draft.modelFile ?? '' });
  const fileLabel = basalt ? 'Basalt pack (.basalt, optional)' : 'GGUF file (optional)';
  const fileHint = basalt
    ? 'Leave blank to convert the repository’s safetensors checkpoint to .basalt at deployment; name a .basalt pack to download one directly.'
    : null;
  const fileField = field(fileLabel, file, { hint: fileHint });
  const revisionField = field('Revision', revision);
  const results = h('div', { class: 'gpu-probe-readout', role: 'status' });
  const probe = h('button', { type: 'button', class: 'btn', onclick: probeModel }, 'Probe');
  const fields = h('div', null,
    field('Model', model), revisionField,
    fileField, files, probe, results);
  fileField.hidden = !(gguf || basalt);

  model.addEventListener('input', modelChanged);
  revision.addEventListener('input', modelChanged);
  file.addEventListener('input', () => {
    draft.modelFile = file.value.trim();
    if (draft.probe?.arch?.source === 'gguf-metadata' && draft.probe.model_file !== draft.modelFile) {
      draft.probe = { ...draft.probe, arch: {} };
    }
    onChange?.();
  });
  model.addEventListener('dragover', (event) => {
    event.preventDefault();
    model.classList.add('gpu-drop-hover');
  });
  model.addEventListener('dragleave', () => model.classList.remove('gpu-drop-hover'));
  model.addEventListener('drop', (event) => {
    event.preventDefault();
    model.classList.remove('gpu-drop-hover');
    const raw = event.dataTransfer?.getData('text/plain').trim() ?? '';
    const match = raw.match(/^(?:https?:\/\/huggingface\.co\/)?([\w.-]+\/[\w.-]+)(?:(?:@|\/tree\/)([^?#]+))?\/?$/);
    if (!match) return;
    model.value = match[1];
    if (match[2]) revision.value = match[2];
    modelChanged();
  });
  showProbe();
  return { fields, model, setGguf(enabled) {
    gguf = enabled;
    fileField.hidden = !(gguf || basalt);
  }, setBasalt(enabled) {
    basalt = enabled;
    fileField.hidden = !(gguf || basalt);
  }, setRevisionVisible(visible) {
    revisionField.hidden = !visible;
  } };

  function modelChanged() {
    draft.repo = model.value.trim();
    draft.revision = revision.value.trim();
    draft.probe = null;
    showProbe();
    onChange?.();
  }

  function showProbe() {
    const data = draft.probe;
    files.replaceChildren(...(data?.gguf_files ?? []).map(row => h('option', { value: row.file })));
    const params = data?.params?.total;
    const source = data?.arch?.source ?? data?.geometry_source;
    results.replaceChildren(...[
      data?.gated?.needs_token ? h('p', { class: 'hint' },
        'Hugging Face requires a token for this model. ',
        h('a', { href: 'https://huggingface.co/settings/tokens', target: '_blank', rel: 'noopener noreferrer' }, 'Create a token')) : null,
      params ? h('p', { class: 'hint' }, 'Parameters: ' + formatCompact(params)) : null,
      source ? h('p', { class: 'hint' }, 'Geometry source: ' + source) : null,
      ...[...(data?.warnings ?? []), ...(data?.errors ?? [])].map(message => h('p', { class: 'hint' }, message)),
    ].filter(Boolean));
  }

  async function probeModel() {
    const { repo, revision, modelFile } = draft;
    if (!repo) {
      model.focus();
      return;
    }
    const current = () => fields.isConnected && repo === draft.repo
      && revision === draft.revision && modelFile === draft.modelFile;
    probe.disabled = true;
    results.textContent = 'Checking model metadata…';
    try {
      const data = await api.post('/api/gpu/probe', {
        repo, revision: revisionField.hidden ? undefined : revision,
        ...(draft.hfTokenId ? { hf_token_id: draft.hfTokenId } : {}),
        ...(gguf ? { gguf: true, model_file: modelFile, weight_quant: draft.weightQuant }
          : basalt ? { basalt: true, ...(modelFile && modelFile.toLowerCase().endsWith('.basalt') ? { model_file: modelFile } : {}) } : {}),
      }, { signal });
      if (!current()) return;
      draft.probe = { ...data, model_file: modelFile };
      showProbe();
      onChange?.();
    } catch (error) {
      if (current()) results.replaceChildren(errorBlock(error));
    } finally {
      probe.disabled = false;
    }
  }
}

function quantField(label, key, choices, draft, change) {
  const selected = draft[key];
  const option = h('select', { class: 'input', 'data-field': key },
    choices.some(({ id }) => id === selected) ? null : h('option', { value: '' }, 'Choose…'),
    choices.map(({ id, label }) => h('option', { value: id, selected: id === selected }, label)));
  option.addEventListener('change', () => {
    draft[key] = option.value;
    change?.();
  });
  return field(label, option);
}

export function weightQuantField(draft, catalog, change) {
  return quantField('Quant', 'weightQuant', engineQuants(catalog, draft.engine), draft, change);
}

export function cacheQuantField(draft, catalog, change) {
  return quantField('Cache quant', 'kvCacheDtype', engineKvDtypes(catalog, draft.engine), draft, change);
}

export function contextField(draft, catalog, onChange, limits = {}) {
  const input = h('input', { type: 'number', class: 'input', 'data-field': 'maxModelLen',
    value: draft.maxModelLen, ...limits });
  const value = h('span', { class: 'gpu-concurrency-value' });
  const basis = h('span', { class: 'hint gpu-concurrency-basis' });
  const body = field('Context', input);
  body.append(h('div', { class: 'gpu-concurrency' },
    h('span', { class: 'gpu-concurrency-label' }, 'Estimated sessions:'),
    value, basis));
  input.addEventListener('input', () => {
    draft.maxModelLen = input.value;
    onChange?.();
  });
  function refresh(precomputed = null) {
    const derived = precomputed ?? maxConcurrency(draft, catalog, draft.probe);
    value.textContent = derived.known ? String(derived.value) : '—';
    value.classList.toggle('is-unknown', !derived.known);
    basis.textContent = derived.known ? derived.basis : derived.missing.join('; ');
  }
  refresh();
  return { body, refresh };
}
