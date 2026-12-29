export const DEFAULT_GPU_MEMORY_UTILIZATION = 0.92;
export const OVERHEAD_BYTES = 8 * 1024 ** 3;
export const MODAL_HOSTNAME_LABEL_MAX = 63;
export const APP_NAME_PREFIX = 'manarouter-';
export const APP_NAME_MAX = 63;
export const DEFAULT_VLLM_VERSION = '0.35.0';
export const DEFAULT_ENGINE_ID = 'vllm';
export const VLLM_IMAGE = 'vllm/vllm-openai:v0.35.0';
export const BASALT_VERSION = 'v0.11.0';
export const BASALT_CUDA_IMAGE = 'nvidia/cuda:13.0.2-runtime-ubuntu24.04';
export const BASALT_DEFAULT_CONTEXT = 131072;
export const BASALT_MAX_RUNNING = 64;

const MODEL_DTYPE_BYTES = Object.freeze({
  bfloat16: 2, bf16: 2, float16: 2, fp16: 2, half: 2,
  float32: 4, fp32: 4, float: 4,
  float8_e4m3fn: 1, float8_e5m2: 1, fp8: 1,
});

const KV_DTYPE_IMPLIED_BYTES = Object.freeze({
  fp8: 1, fp8_e4m3: 1, fp8_e5m2: 1, fp8_ds_mla: 1,
  bfloat16: 2, float16: 2, fp16: 2, bf16: 2, float32: 4,
});

const FALLBACK_ENGINE = Object.freeze({
  id: 'vllm',
  label: 'vLLM',
  model_file: 'safetensors',
  kv_dtype_values: Object.freeze(['auto']),
  quant_ids: Object.freeze([]),
  image: VLLM_IMAGE,
  notes: 'The catalog carries no engine table; vLLM is the only serving surface this panel can speak.',
  sources: Object.freeze([]),
});

function hasOwn(object, key) {
  return object != null && Object.prototype.hasOwnProperty.call(object, key);
}

function asArray(value) {
  return Array.isArray(value) ? value : [];
}

function asObject(value) {
  return value != null && typeof value === 'object' && !Array.isArray(value) ? value : {};
}

function text(value) {
  return typeof value === 'string' ? value : '';
}

export function toNumber(value) {
  if (value == null) return null;
  if (typeof value === 'number') return Number.isFinite(value) ? value : null;
  const trimmed = String(value).trim();
  if (trimmed === '') return null;
  const number = Number(trimmed);
  return Number.isFinite(number) ? number : null;
}

function toInteger(value) {
  const number = toNumber(value);
  return number == null ? null : Math.trunc(number);
}

function gib(bytes) {
  const n = toNumber(bytes);
  return n == null ? null : Math.round((n / 1024 ** 3) * 100) / 100;
}

function firstDefined(...values) {
  for (const value of values) {
    if (value !== undefined && value !== null) return value;
  }
  return null;
}

function slugify(value) {
  return String(value ?? '')
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '');
}

export function deploymentSuffix(mode, gpu, gpuCount) {
  const count = Math.max(1, Math.trunc(toNumber(gpuCount) ?? 1));
  let suffix = `-${text(mode) === 'batch' ? 'batch' : 'streaming'}`;
  const card = slugify(gpu);
  if (card) suffix += `-${card}`;
  if (count > 1) suffix += `-x${count}`;
  return suffix;
}

export function appSlug(accountId, repo, mode, gpu, gpuCount) {
  const name = String(repo ?? '').split('/').filter(Boolean).pop() ?? '';
  const suffix = deploymentSuffix(mode, gpu, gpuCount);
  const room = Math.max(0, APP_NAME_MAX - APP_NAME_PREFIX.length - suffix.length);
  let head = `rental-${slugify(accountId)}-${slugify(name)}`;
  if (head.length > room) head = head.slice(0, room);
  head = head.replace(/-+$/, '');
  return `${head}${suffix}`;
}

export function modalAppName(accountId, repo, mode, gpu, gpuCount) {
  return `${APP_NAME_PREFIX}${appSlug(accountId, repo, mode, gpu, gpuCount)}`;
}

export function modalBaseUrl(draft) {
  const d = normalizeEngineDraft(draft);
  const workspace = slugify(d.workspace);
  const account = slugify(d.accountId);
  const name = slugify((d.repo.split('/').filter(Boolean).pop()) ?? '');
  if (!workspace || !account || !name || !slugify(d.gpu)) return null;
  const label = `${workspace}--${modalAppName(d.accountId, d.repo, d.mode, d.gpu, d.gpuCount).replace(/\./g, '-')}-serve`;
  if (label.length > MODAL_HOSTNAME_LABEL_MAX) return null;
  return `https://${label}.modal.run`;
}

export function catalogIndex(catalog) {
  const body = asObject(catalog);
  const gpuById = {};
  for (const platform of asArray(body.platforms)) {
    for (const gpu of asArray(asObject(platform).gpus)) {
      const card = asObject(gpu);
      const gpuId = text(card.id);
      if (gpuId && !hasOwn(gpuById, gpuId)) gpuById[gpuId] = card;
    }
  }
  const quantById = {};
  const quants = asArray(body.quant_methods ?? body.quantMethods ?? body.quants);
  for (const quant of quants) {
    const entry = asObject(quant);
    const id = text(entry.id);
    if (id) quantById[id] = entry;
  }
  const kvDtypeById = {};
  const kvDtypes = asArray(body.kv_cache_dtypes ?? body.kvCacheDtypes ?? body.kv_dtypes);
  for (const dtype of kvDtypes) {
    const entry = asObject(dtype);
    const id = text(entry.id);
    if (id) kvDtypeById[id] = entry;
  }
  return { gpuById, quantById, kvDtypeById, quants, kvDtypes, catalog: body };
}

function gpuEntry(index, gpuId) {
  const id = text(gpuId);
  return id && hasOwn(index.gpuById, id) ? index.gpuById[id] : null;
}

export function catalogEngines(catalog) {
  const body = asObject(catalog);
  const out = [];
  for (const row of asArray(body.engines)) {
    const entry = asObject(row);
    const id = text(entry.id).trim();
    if (!id) continue;
    const modelFile = text(entry.model_file).trim();
    out.push({
      id,
      label: text(entry.label).trim() || id,
      model_file: ['safetensors', 'gguf', 'basalt', 'either'].includes(modelFile) ? modelFile : 'safetensors',
      kv_dtype_values: asArray(entry.kv_dtype_values ?? entry.kvDtypeValues).map((v) => text(v).trim()).filter(Boolean),
      quant_ids: asArray(entry.quant_ids ?? entry.quantIds).map((v) => text(v).trim()).filter(Boolean),
      image: text(entry.image).trim() || null,
      notes: text(entry.notes).trim(),
      sources: asArray(entry.sources).map((v) => text(v).trim()).filter(Boolean),
    });
  }
  return out;
}

export function engineById(catalog, engineId) {
  const wanted = text(engineId).trim();
  const engines = catalogEngines(catalog);
  if (!engines.length) {
    if (wanted && wanted !== DEFAULT_ENGINE_ID) return null;
    const index = catalogIndex(catalog);
    return {
      ...FALLBACK_ENGINE,
      kv_dtype_values: index.kvDtypes.map((d) => text(asObject(d).id)).filter(Boolean),
      quant_ids: index.quants.map((q) => text(asObject(q).id)).filter(Boolean),
    };
  }
  return engines.find((engine) => engine.id === wanted) ?? null;
}

export function engineQuants(catalog, engineId) {
  const engine = engineById(catalog, engineId);
  if (!engine) return [];
  const index = catalogIndex(catalog);
  if (engine.id === 'llamacpp') {
    return engine.quant_ids.map((id) => ({ id, label: index.quantById[id]?.label || id }));
  }
  const wanted = new Set(engine.quant_ids);
  const rows = wanted.size
    ? index.quants.filter((q) => wanted.has(text(asObject(q).id)))
    : index.quants;
  return rows.map((q) => {
    const entry = asObject(q);
    const id = text(entry.id);
    return { id, label: text(entry.label) || id };
  });
}

export function engineKvDtypes(catalog, engineId) {
  const engine = engineById(catalog, engineId);
  if (!engine) return [];
  const index = catalogIndex(catalog);
  const labelOf = new Map(index.kvDtypes.map((d) => [text(asObject(d).id), text(asObject(d).label)]));
  return engine.kv_dtype_values.map((id) => ({
    id,
    label: labelOf.get(id) || (id === 'auto' ? 'Auto (model dtype)' : id),
  }));
}

export function engineWantsModelFile(catalog, engineId) {
  const engine = engineById(catalog, engineId);
  return engine?.model_file === 'gguf' || engine?.model_file === 'basalt';
}

export function engineWantsBasaltFile(catalog, engineId) {
  return engineById(catalog, engineId)?.model_file === 'basalt';
}

export function emptyEngineDraft(platformId = '') {
  return {
    platform: typeof platformId === 'string' ? platformId.trim() : '',
    accountId: '',
    workspace: '',
    gpu: '',
    gpuCount: 1,
    engine: DEFAULT_ENGINE_ID,
    repo: '',
    revision: '',
    modelFile: '',
    weightQuant: 'none',
    kvCacheDtype: 'auto',
    maxModelLen: null,
    maxNumSeqs: null,
    sessions: null,
    mode: 'streaming',
    batchSize: null,
    batchFill: 'full',
    batchTimeoutSecs: null,
    gpuUtilization: null,
    commandOverride: '',
    hfTokenId: '',
    hfTokenNeeded: false,
    monthlyCapUsd: null,
    baseUrl: '',
    probe: null,
  };
}

export function normalizeEngineDraft(draft, catalog = null) {
  const d = { ...emptyEngineDraft(), ...asObject(draft) };
  d.platform = text(d.platform).trim();
  d.accountId = text(d.accountId).trim();
  d.workspace = text(d.workspace).trim();
  d.gpu = text(d.gpu).trim();
  d.gpuCount = Math.max(1, Math.trunc(toNumber(d.gpuCount) ?? 1));
  d.engine = text(d.engine).trim() || DEFAULT_ENGINE_ID;
  d.repo = text(d.repo).trim();
  d.revision = text(d.revision).trim();
  d.modelFile = text(d.modelFile).trim();
  d.weightQuant = text(d.weightQuant).trim() || 'none';
  d.kvCacheDtype = text(d.kvCacheDtype).trim() || 'auto';
  d.mode = text(d.mode).trim() === 'batch' ? 'batch' : 'streaming';
  if (d.engine === 'basalt' && (d.maxModelLen == null || d.maxModelLen === '')) {
    d.maxModelLen = BASALT_DEFAULT_CONTEXT;
  }
  if (d.engine === 'basalt' && d.maxNumSeqs != null) {
    const seqs = toInteger(d.maxNumSeqs);
    d.maxNumSeqs = seqs != null && seqs > 0 ? Math.min(seqs, BASALT_MAX_RUNNING) : seqs;
  }
  d.gpuUtilization = toNumber(d.gpuUtilization);
  d.commandOverride = text(d.commandOverride);
  d.monthlyCapUsd = toNumber(d.monthlyCapUsd);
  void catalog;
  return d;
}

export function isUnshippedQuant(probe, quantId, catalog) {
  const target = text(quantId).trim();
  if (!probe || !target) return false;
  const index = catalogIndex(catalog);
  if (!hasOwn(index.quantById, target)) return false;
  const probed = asArray(probe.quants).map(asObject);
  const inRepo = new Set(probed.filter((q) => text(q.id) && q.in_repo !== false).map((q) => text(q.id)));
  if (inRepo.size === 0 && (probe.arch != null || probed.length === 0)) inRepo.add('none');
  return !inRepo.has(target);
}

export function matchingGgufFiles(files, modelFile, quant) {
  const rows = asArray(files);
  const variant = (name) => text(name).replace(/-\d{5}-of-\d{5}\.gguf$/i, '.gguf');
  if (modelFile) {
    return rows.some((row) => row.file === modelFile)
      ? rows.filter((row) => variant(row.file) === variant(modelFile))
      : [];
  }
  const suffix = `${text(quant).toUpperCase()}.GGUF`;
  const matches = rows.filter((row) => {
    const name = variant(row.file).split('/').at(-1).toUpperCase();
    return name === suffix || ['-', '_', '.'].some((sep) => name.endsWith(sep + suffix));
  });
  return new Set(matches.map((row) => variant(row.file))).size === 1 ? matches : [];
}

function weightQuantBytes(draft, probe, index) {
  if (draft.engine === 'llamacpp' && (probe?.gguf_files?.length || draft.modelFile)) {
    const files = matchingGgufFiles(probe?.gguf_files, draft.modelFile, draft.weightQuant);
    const sizes = files.map((file) => toNumber(file.bytes));
    return sizes.length && sizes.every((size) => size > 0) ? sizes.reduce((a, b) => a + b, 0) : null;
  }
  const total = toNumber(probe?.params?.total);
  if (total == null) return null;
  const quantId = text(draft.weightQuant) || (asArray(probe?.quants).length === 1 ? text(probe.quants[0].id) : '');
  const probed = asArray(probe?.quants).map(asObject).find((q) => text(q.id) === quantId) ?? null;
  const entry = quantId && hasOwn(index.quantById, quantId) ? index.quantById[quantId] : null;
  let bpp = toNumber(probed?.bytes_per_param) ?? toNumber(entry?.bytes_per_param);
  if (bpp == null && (quantId === '' || quantId === 'none')) {
    const dtype = text(probe?.arch?.torch_dtype).toLowerCase();
    bpp = hasOwn(MODEL_DTYPE_BYTES, dtype) ? MODEL_DTYPE_BYTES[dtype] : null;
  }
  return bpp == null ? null : Math.round(total * bpp);
}

function kvDtypeWidth(draft, probe, index) {
  const id = text(draft.kvCacheDtype) || 'auto';
  if (draft.engine === 'llamacpp') {
    const effective = id === 'auto' ? 'f16' : id;
    const engine = asArray(index.catalog.engines).find((row) => row?.id === 'llamacpp');
    return toNumber(engine?.kv_dtype_bytes?.[effective])
      ?? (hasOwn(KV_DTYPE_IMPLIED_BYTES, effective) ? KV_DTYPE_IMPLIED_BYTES[effective] : null);
  }
  const entry = hasOwn(index.kvDtypeById, id) ? index.kvDtypeById[id] : null;
  const declared = toNumber(entry?.bytes_per_element ?? entry?.bytesPerElement);
  if (declared != null) return declared;
  if (id === 'auto') {
    const dtype = text(probe?.arch?.torch_dtype).toLowerCase();
    if (hasOwn(MODEL_DTYPE_BYTES, dtype)) return MODEL_DTYPE_BYTES[dtype];
  }
  const elem = toNumber(probe?.arch?.kv_bytes_per_token_elem);
  if (elem != null) return elem;
  return hasOwn(KV_DTYPE_IMPLIED_BYTES, id) ? KV_DTYPE_IMPLIED_BYTES[id] : null;
}

function kvBytesPerToken(draft, probe, index) {
  const arch = asObject(probe?.arch);
  const layerTypes = asArray(arch.layer_types ?? arch.layerTypes).map((entry) => text(entry)).filter(Boolean);
  const fullAttentionLayers = layerTypes.filter((entry) => /full[-_ ]?attention/i.test(entry)).length;
  const layers = fullAttentionLayers > 0
    ? fullAttentionLayers
    : toInteger(arch.num_hidden_layers ?? arch.numLayers);
  const attentionHeads = toInteger(arch.num_attention_heads ?? arch.numAttentionHeads);
  const kvHeads = toInteger(firstDefined(arch.num_key_value_heads, arch.numKeyValueHeads, arch.num_kv_heads))
    ?? attentionHeads;
  let headDim = toInteger(firstDefined(arch.head_dim, arch.headDim, arch.head_size, arch.headSize));
  const hidden = toInteger(arch.hidden_size ?? arch.hiddenSize);
  if (headDim == null && hidden != null && attentionHeads != null && attentionHeads > 0 && hidden % attentionHeads === 0) {
    headDim = hidden / attentionHeads;
  }
  const kvWidth = kvDtypeWidth(draft, probe, index);
  if (layers == null || kvHeads == null || headDim == null || kvWidth == null) return null;
  return 2 * layers * kvHeads * headDim * kvWidth;
}

export function maxConcurrency(draft, catalog, probe = null) {
  const d = normalizeEngineDraft(draft, catalog);
  const index = catalogIndex(catalog);
  const gpu = gpuEntry(index, d.gpu);
  const missing = [];
  if (!d.gpu) missing.push('a GPU');
  const vramPerCard = gpu == null ? null
    : toNumber(gpu.vram_bytes ?? gpu.vramBytes)
      ?? (toNumber(gpu.vram_gib ?? gpu.vramGib) != null
        ? toNumber(gpu.vram_gib ?? gpu.vramGib) * 1024 ** 3 : null);
  if (d.gpu && vramPerCard == null) missing.push(`vram_bytes for GPU "${d.gpu}"`);
  if (vramPerCard == null) {
    return {
      value: null, known: false, missing,
      poolTokens: null, kvBudgetBytes: null, kvBytesPerToken: null,
      weightsBytes: null, vramBytes: null,
      basis: 'no catalog VRAM for the chosen card yet',
    };
  }
  const utilization = d.gpuUtilization ?? DEFAULT_GPU_MEMORY_UTILIZATION;
  const vramBytes = Math.round(vramPerCard * d.gpuCount);
  const probed = probe ?? d.probe;
  const weightsBytes = weightQuantBytes(d, probed, index);
  const bytesPerToken = kvBytesPerToken(d, probed, index);
  if (weightsBytes == null) missing.push('weight bytes (probe the repo)');
  if (bytesPerToken == null) missing.push('the KV bytes per token (probe the repo)');
  if (missing.length) {
    return {
      value: null, known: false, missing,
      poolTokens: null, kvBudgetBytes: null, kvBytesPerToken: bytesPerToken,
      weightsBytes, vramBytes,
      basis: 'the probe has not resolved the architecture yet',
    };
  }
  const kvBudget = Math.floor(vramBytes * utilization) - weightsBytes - OVERHEAD_BYTES;
  const pool = kvBudget <= 0 || bytesPerToken <= 0 ? 0 : Math.floor(kvBudget / bytesPerToken);
  const context = Math.max(0, Math.trunc(toNumber(d.maxModelLen) ?? 0));
  if (!(context > 0)) {
    missing.push('a context length');
    return {
      value: null, known: false, missing,
      poolTokens: pool, kvBudgetBytes: kvBudget, kvBytesPerToken: bytesPerToken,
      weightsBytes, vramBytes,
      basis: 'set a context length to see how many sessions fit',
    };
  }
  const raw = Math.max(0, Math.floor(pool / context));
  const capped = d.engine === 'basalt' && raw > BASALT_MAX_RUNNING;
  const value = capped ? BASALT_MAX_RUNNING : raw;
  return {
    value,
    known: true,
    missing: [],
    poolTokens: pool,
    kvBudgetBytes: kvBudget,
    kvBytesPerToken: bytesPerToken,
    weightsBytes,
    vramBytes,
    basis: `(${gib(vramBytes)} GiB × ${utilization} − ${gib(weightsBytes)} GiB weights − ${gib(OVERHEAD_BYTES)} GiB overhead) → ${pool.toLocaleString('en-US')} KV tokens ÷ ${context.toLocaleString('en-US')} per session${capped ? ` (capped at Basalt's ${BASALT_MAX_RUNNING} slots)` : ''}`,
  };
}

export function basaltMaxRunning(draft, catalog, probe = null, derivedConcurrency = null) {
  const d = normalizeEngineDraft(draft, catalog);
  if (d.engine !== 'basalt') return null;
  const derived = derivedConcurrency ?? maxConcurrency(d, catalog, probe ?? d.probe);
  if (!derived.known || derived.value == null) return null;
  return Math.min(derived.value, BASALT_MAX_RUNNING);
}

export function basaltConversionWarning(draft, catalog = null) {
  const d = normalizeEngineDraft(draft, catalog);
  if (d.engine !== 'basalt') return null;
  if (d.modelFile && d.modelFile.toLowerCase().endsWith('.basalt')) return null;
  return 'Are you sure? Basalt expects a published .basalt pack. With the file left blank, the container downloads the full repository and converts its safetensors checkpoint to .basalt at boot: the first cold start is much slower, it needs the HF secret, and self-converted packs are slower than official ones.';
}

export function nonApprovedN(draft, catalog, probe = null, derivedConcurrency = null) {
  const d = normalizeEngineDraft(draft, catalog);
  const requested = Math.max(1, Math.trunc(d.mode === 'batch'
    ? toNumber(d.maxNumSeqs) ?? toNumber(d.batchSize) ?? toNumber(d.sessions) ?? 0
    : toNumber(d.maxNumSeqs) ?? toNumber(d.sessions) ?? toNumber(d.batchSize) ?? 0)) || null;
  const derived = derivedConcurrency ?? maxConcurrency(d, catalog, probe);
  const context = Math.max(0, Math.trunc(toNumber(d.maxModelLen) ?? 0)) || null;
  if (!derived.known || derived.value == null || requested == null) {
    return { warn: false, requested, approved: derived.value ?? null, context, message: null };
  }
  const warn = requested > derived.value;
  return {
    warn,
    requested,
    approved: derived.value,
    context,
    message: warn
      ? `non-approved N for ${context.toLocaleString('en-US')} context: you asked for ${requested} concurrent session${requested === 1 ? '' : 's'}, the card's KV pool holds ${derived.value} — extras queue, they do not fail`
      : null,
  };
}

function quoteArg(arg) {
  if (arg === '') return "''";
  if (/^[A-Za-z0-9_@%+=:,./-]+$/.test(arg)) return arg;
  return "'" + String(arg).replace(/'/g, "'\\''") + "'";
}

export function serveCommandArgv(spec) {
  const s = spec ?? {};
  const engine = text(s.engine).trim() || DEFAULT_ENGINE_ID;
  const modelPath = text(s.modelPath).trim();
  const context = Math.max(0, Math.trunc(toNumber(s.context) ?? 0));
  const parallel = Math.max(0, Math.trunc(toNumber(s.parallel) ?? 0));
  const kvType = text(s.kvType).trim() || null;
  const util = toNumber(s.gpuUtilization);
  if (engine === 'vllm') {
    const cmd = ['vllm', 'serve', modelPath, '--served-model-name', modelPath];
    if (context > 0) cmd.push('--max-model-len', String(context));
    if (parallel > 0) cmd.push('--max-num-seqs', String(parallel));
    if (kvType && kvType !== 'auto') cmd.push('--kv-cache-dtype', kvType);
    if (util != null) cmd.push('--gpu-memory-utilization', String(util));
    return cmd;
  }
  if (engine === 'llamacpp') {
    const model = text(s.modelFile).trim() || modelPath;
    const cmd = ['llama-server', '-m', model, '-c', String(context), '-np', String(parallel)];
    if (kvType && kvType !== 'auto') cmd.push('-ctk', kvType, '-ctv', kvType);
    cmd.push('-ngl', '999');
    return cmd;
  }
  if (engine === 'basalt') {
    const model = text(s.modelFile).trim() || modelPath;
    const cmd = ['bin/basalt', 'serve', '--model', model];
    if (modelPath && modelPath !== model) cmd.push('--alias', modelPath);
    if (kvType && kvType !== 'auto') cmd.push('--kv', kvType);
    if (context > 0) cmd.push('--max-context', String(context));
    if (parallel > 0) cmd.push('--max-running', String(parallel));
    return cmd;
  }
  return [modelPath];
}

export function serveCommandPreview(draft, catalog = null, derivedConcurrency = null) {
  const d = normalizeEngineDraft(draft, catalog);
  const repo = text(d.repo).trim();
  if (!repo) return null;
  const parallel = toNumber(d.maxNumSeqs)
    ?? (d.engine === 'basalt'
      ? basaltMaxRunning(d, catalog, d.probe, derivedConcurrency)
      : (d.mode === 'batch'
        ? toNumber(d.batchSize) ?? toNumber(d.sessions) ?? 0
        : toNumber(d.sessions) ?? toNumber(d.batchSize) ?? 0));
  const basaltConverts = d.engine === 'basalt'
    && !(d.modelFile && d.modelFile.toLowerCase().endsWith('.basalt'));
  const argv = serveCommandArgv({
    engine: d.engine,
    modelPath: repo,
    modelFile: d.engine === 'basalt' ? (basaltConverts ? 'converted.basalt' : d.modelFile) : d.modelFile,
    context: Math.max(0, Math.trunc(toNumber(d.maxModelLen) ?? 0)),
    parallel: Math.max(0, Math.trunc(parallel ?? 0)),
    kvType: text(d.kvCacheDtype).trim() || null,
    gpuUtilization: d.gpuUtilization,
  });
  return argv.map(quoteArg).join(' ');
}

export function engineApplyFields(draft, catalog = null, { clearModelFile = false } = {}) {
  const d = normalizeEngineDraft(draft, catalog);
  const fields = { engine: d.engine || DEFAULT_ENGINE_ID };
  if (d.modelFile || (engineWantsModelFile(catalog, d.engine) && !engineWantsBasaltFile(catalog, d.engine))) {
    fields.model_file = d.modelFile;
  } else if (clearModelFile) {
    fields.model_file = null;
  }
  if (d.gpuUtilization != null) fields.gpu_utilization = d.gpuUtilization;
  if (d.commandOverride.trim()) fields.command_override = d.commandOverride.trim();
  if (d.monthlyCapUsd != null) fields.monthly_cap_usd = d.monthlyCapUsd;
  return fields;
}

export function parseModalCredentials(input) {
  const raw = typeof input === 'string' ? input : '';
  const result = {
    proxyTokenId: '', proxyTokenSecret: '', apiTokenId: '', apiTokenSecret: '',
    profile: '', found: false, complete: false, note: '',
  };
  const take = (slot, prefix, value) => {
    const candidate = String(value ?? '').trim().replace(/^['"]|['"]$/g, '');
    if (!candidate || !candidate.startsWith(prefix)) return false;
    if (!/^[A-Za-z0-9_-]+$/.test(candidate)) return false;
    result[slot] = candidate;
    return true;
  };
  const valuePattern = `["']?([A-Za-z0-9_-]+)["']?`;
  const grab = (pattern, slot, prefix) => {
    const match = raw.match(pattern);
    if (match) take(slot, prefix, match[1]);
  };
  grab(new RegExp(`--token-id(?:=|\\s+)${valuePattern}`, 'i'), 'apiTokenId', 'ak-');
  grab(new RegExp(`--token-secret(?:=|\\s+)${valuePattern}`, 'i'), 'apiTokenSecret', 'as-');
  grab(new RegExp(`["']?Modal-Key["']?\\s*[:=]\\s*${valuePattern}`, 'i'), 'proxyTokenId', 'wk-');
  grab(new RegExp(`["']?Modal-Secret["']?\\s*[:=]\\s*${valuePattern}`, 'i'), 'proxyTokenSecret', 'ws-');
  const profile = raw.match(/--profile(?:=|\s+)["']?([A-Za-z0-9._-]+)["']?/i);
  if (profile) result.profile = profile[1];

  result.found = Boolean(result.apiTokenId || result.apiTokenSecret || result.proxyTokenId || result.proxyTokenSecret);
  const apiComplete = Boolean(result.apiTokenId && result.apiTokenSecret);
  const proxyComplete = Boolean(result.proxyTokenId && result.proxyTokenSecret);
  result.complete = apiComplete && proxyComplete;
  if (!result.found) {
    result.note = 'No Modal credentials found. Paste a `modal token set --token-id ak-… --token-secret as-…` command or the Modal-Key/Modal-Secret headers.';
  } else if (!apiComplete && !proxyComplete) {
    result.note = 'Only part of a credential pair was found. Paste both halves, or type the missing half below.';
  } else if (!apiComplete) {
    result.note = 'Proxy credentials filled. Paste the Modal API pair (ak-… / as-…) too if deploys should run from here.';
  } else if (!proxyComplete) {
    result.note = 'Modal API credentials filled. Paste the Modal proxy pair (wk-… / ws-…) too for inference requests.';
  } else {
    result.note = 'Modal API and proxy credentials filled. Enter the workspace below; paste text can be discarded.';
  }
  return result;
}
