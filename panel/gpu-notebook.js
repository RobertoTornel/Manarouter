import { api } from './api.js';
import { contentDialog } from './dialog.js';
import { errorBlock, field, h } from './dom.js';
import { cacheQuantField, contextField, modelFields, weightQuantField } from './gpu-model-fields.js';
import { createSearchSelect } from './search-select.js';

const defaultGpu = { value: 'GPU', label: 'Any available GPU' };
const kaggleGpus = [{ value: 'T4', label: 'T4 ×2' }, { value: 'L4', label: 'L4' }];

export async function createNotebook(root, platform, catalog) {
  const isColab = platform === 'Colab';
  const request = new AbortController();
  await contentDialog(root, platform + ' notebook', (body, close) => {
    const gpu = createSearchSelect({ ariaLabel: 'GPU', selectOnly: true, value: defaultGpu.value, onChoose: updateSizing });
    gpu.input.id = 'colab-notebook-gpu';
    gpu.setOptions(isColab ? [defaultGpu] : [defaultGpu, ...kaggleGpus]);
    const specsStatus = h('div', { role: 'status' });
    const load = h('button', { type: 'button', class: 'btn', onclick: loadGpus }, 'Load eligible GPUs');
    const kind = h('select', { class: 'input' },
      h('option', { value: 'llama_cpp' }, 'llama.cpp (GGUF)'),
      h('option', { value: 'inference' }, 'Transformers'),
      h('option', { value: 'custom' }, 'Custom Python'));
    const draft = { engine: 'llamacpp', repo: '', revision: '', modelFile: '',
      weightQuant: 'Q4_K_M', kvCacheDtype: 'f16', maxModelLen: 4096 };
    const model = modelFields(draft, { required: true, gguf: true, signal: request.signal, onChange: updateSizing });
    const maxTokens = h('input', { type: 'number', class: 'input', min: 1, value: 256 });
    const sizing = contextField(draft, catalog, updateSizing, { min: 512, required: true });
    const llama = h('div', null,
      weightQuantField(draft, catalog, updateSizing),
      cacheQuantField(draft, catalog, updateSizing),
      sizing.body,
      h('p', { class: 'hint' }, 'The notebook generates one response per run.'),
      field('Max output tokens', maxTokens));
    const script = h('textarea', { class: 'input mono', rows: 8, spellcheck: 'false' });
    const scriptField = field('Python code', script);
    const status = h('div', { role: 'status' });
    const download = h('button', { type: 'submit', class: 'btn btn-primary' }, 'Download notebook');
    kind.addEventListener('change', syncFields);
    syncFields();
    body.append(h('form', { class: 'form-fields', onsubmit: saveNotebook },
      h('div', { class: 'field' }, h('label', { for: gpu.input.id }, 'GPU'), gpu.el),
      isColab ? h('div', null, load, specsStatus) : null,
      field('Notebook type', kind),
      model.fields,
      llama,
      scriptField,
      h('p', { class: 'hint' }, `Open the downloaded notebook in ${platform} and select a GPU runtime there.`),
      status,
      h('div', { class: 'dialog-actions' },
        h('button', { type: 'button', class: 'btn', onclick: () => close() }, 'Cancel'),
        download)));

    function syncFields() {
      const custom = kind.value === 'custom';
      const useLlama = kind.value === 'llama_cpp';
      model.fields.hidden = custom;
      model.setGguf(useLlama);
      model.setRevisionVisible(useLlama);
      llama.hidden = !useLlama;
      for (const input of llama.querySelectorAll('input, select')) input.disabled = !useLlama;
      scriptField.hidden = !custom;
      model.model.required = !custom;
      script.required = custom;
    }

    function updateSizing() {
      draft.gpu = gpu.value();
      draft.gpuCount = !isColab && draft.gpu === 'T4' ? 2 : 1;
      sizing.refresh();
    }

    async function loadGpus() {
      load.disabled = true;
      specsStatus.textContent = 'Checking GPU availability…';
      try {
        const { specs } = await api.get('/api/gpu/lanes/colab/specs', {
          signal: AbortSignal.any([request.signal, AbortSignal.timeout(35_000)]),
        });
        const accelerators = new Set((specs ?? [])
          .filter(spec => spec.variant === 'VARIANT_GPU' && spec.eligible === true && spec.accelerator)
          .map(spec => spec.accelerator));
        gpu.setOptions([defaultGpu, ...Array.from(accelerators, value => ({ value, label: value }))]);
        if (!accelerators.has(gpu.value())) gpu.setValue(defaultGpu.value);
        updateSizing();
        specsStatus.textContent = accelerators.size ? '' : 'Google returned no eligible GPUs.';
      } catch (error) {
        if (!request.signal.aborted) specsStatus.replaceChildren(errorBlock(error));
      } finally {
        load.disabled = false;
      }
    }

    async function saveNotebook(event) {
      event.preventDefault();
      download.disabled = true;
      status.replaceChildren();
      try {
        const workload = kind.value === 'custom' ? { script: script.value } : { model: draft.repo };
        if (kind.value === 'llama_cpp') {
          Object.assign(workload, {
            revision: draft.revision || null, model_file: draft.modelFile || null,
            weight_quant: draft.weightQuant, cache_quant: draft.kvCacheDtype,
            context: Number(draft.maxModelLen), max_tokens: Number(maxTokens.value),
          });
        }
        const accelerator = !isColab && gpu.value() === 'T4' ? 'T4 x2' : gpu.value();
        const notebook = await api.post('/api/gpu/notebooks', { kind: kind.value, ...workload, gpu: accelerator }, {
          signal: request.signal,
        });
        const url = URL.createObjectURL(new Blob([JSON.stringify(notebook, null, 2) + '\n'],
          { type: 'application/x-ipynb+json' }));
        const link = h('a', { href: url, download: `manarouter-${platform.toLowerCase()}.ipynb` });
        body.append(link);
        link.click();
        link.remove();
        setTimeout(() => URL.revokeObjectURL(url), 1000);
        status.textContent = 'Notebook downloaded.';
      } catch (error) {
        if (!request.signal.aborted) status.replaceChildren(errorBlock(error));
      } finally {
        download.disabled = false;
      }
    }
  });
  request.abort();
}
