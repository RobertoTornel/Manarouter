import { api, ApiError } from './api.js';
import { closeButton as dialogCloseButton } from './dialog.js';
import { createSearchSelect } from './search-select.js';
import {
  h, icon, chip, field, toggle, kv, emptyState, errorBlock, applyFieldErrors, clearFieldErrors,
  copyButton, copyText, storedIdList, storeIdList,
} from './dom.js';
import {
  INPUT_MODALITIES, deriveDisplayName, deriveProviderHealth, accountState, formatAge,
  formatCompact, formatQuotaUsage, providerLevels, declaredLevels, parseTagList,
  quotaStatusLevel, quotaWindowLabel, quotaWindows,
} from './format.js';
import {
  placeholderNamesIn, NAME_PATTERN as PLACEHOLDER_NAME, VALUE_PATTERN as PLACEHOLDER_VALUE,
} from './placeholders.js';
import { buildRequestOverridesEditor } from './model-overrides.js';
import { oauthControls, oauthStart, oauthWait, redirectPaste } from './oauth.js';

export function accountPriority(a) {
  const n = Number(a?.priority);
  return Number.isFinite(n) ? n : 0;
}

export function orderedAccounts(accounts) {
  return (Array.isArray(accounts) ? accounts : [])
    .map((account, index) => ({ account, index }))
    .sort((x, y) => (accountPriority(x.account) - accountPriority(y.account)) || (x.index - y.index))
    .map(({ account }) => account);
}

export function movedAccountOrder(ids, movingId, targetId, after = false) {
  const list = [...ids];
  const from = list.indexOf(movingId);
  const onto = list.indexOf(targetId);
  if (from < 0 || onto < 0 || from === onto) return list;
  list.splice(from, 1);
  const target = list.indexOf(targetId);
  list.splice(after ? target + 1 : target, 0, movingId);
  return list;
}

export const DIALECTS = ['open-ai', 'anthropic', 'google', 'google-ai-studio', 'codex', 'copilot', 'command-code-go', 'modal-vllm', 'cursor', 'zcode', 'claude-cli', 'mistral-vibe-api', 'freecode'];

export const CAPABILITIES = [
  { id: 'chat', label: 'Chat', group: 'Text', hint: 'Answers conversational requests on `POST /v1/chat/completions`.' },
  { id: 'responses', label: 'Responses', group: 'Text', hint: 'Serves the newer stateful `POST /v1/responses` route.' },
  { id: 'embeddings', label: 'Embeddings', group: 'Text', hint: 'Turns text into vectors for `POST /v1/embeddings`.' },
  { id: 'audio-transcription', label: 'Speech to text', group: 'Audio', hint: 'Transcribes uploaded audio on `POST /v1/audio/transcriptions`.' },
  { id: 'audio-speech', label: 'Text to speech', group: 'Audio', hint: 'Speaks text as audio for `POST /v1/audio/speech`.' },
  { id: 'images-generations', label: 'Image generation', group: 'Images and video', hint: 'Generates images on `POST /v1/images/generations`.' },
  { id: 'models', label: 'Models', group: 'Text', hint: 'Lists the provider’s models for `GET /v1/models`.' },
  { id: 'messages', label: 'Messages', group: 'Text', hint: 'Accepts Anthropic-shaped `POST /v1/messages` requests.' },
  { id: 'tool-calling', label: 'Tool calling', group: 'Text', hint: 'Honours tools and functions in a chat request and returns their calls.' },
  { id: 'reasoning', label: 'Reasoning', group: 'Text', hint: 'Can emit thinking or reasoning content alongside the answer.' },
  { id: 'vision', label: 'Vision', group: 'Text', hint: 'Accepts image input in prompts.' },
  { id: 'audio-translation', label: 'Audio translation', group: 'Audio', hint: 'Translates uploaded speech into English text on `POST /v1/audio/translations`.' },
  { id: 'images-edits', label: 'Image edits', group: 'Images and video', hint: 'Edits an existing image with a prompt on `POST /v1/images/edits`.' },
  { id: 'images-variations', label: 'Image variations', group: 'Images and video', hint: 'Produces alternatives from one image on `POST /v1/images/variations`.' },
  { id: 'moderations', label: 'Moderations', group: 'Other', hint: 'Classifies content on `POST /v1/moderations`.' },
  { id: 'video', label: 'Video', group: 'Images and video', hint: 'Accepts video jobs through `/v1/videos` and serves their status and rendered bytes.' },
  { id: 'realtime', label: 'Realtime', group: 'Audio', hint: 'Opens the Realtime handshake on `POST /v1/realtime/client_secrets` and `/v1/realtime/calls`.' },
  { id: 'vector-stores', label: 'Vector stores', group: 'Other', hint: 'Manages `/v1/vector_stores` and its files and search sub-resources.' },
  { id: 'containers', label: 'Containers', group: 'Other', hint: 'Manages `/v1/containers` and its files sub-resource.' },
  { id: 'fine-tuning', label: 'Fine-tuning', group: 'Other', hint: 'Manages `/v1/fine_tuning/jobs` and their events and checkpoints.' },
  { id: 'evals', label: 'Evals', group: 'Other', hint: 'Manages `/v1/evals`, its runs and output items.' },
  { id: 'search', label: 'Search', group: 'Other', hint: 'Answers hosted web search on `POST /v1/search`.' },
  { id: 'ocr', label: 'Document understanding', group: 'Other', hint: 'Answers document understanding on `POST /v1/ocr` (the Mistral document surface).' },
];

export const CAPABILITY_GROUPS = [
  { id: 'Text', hint: 'What a plain text provider needs: Chat and Models. Add the rest only when the upstream actually serves them.' },
  { id: 'Audio', hint: 'Transcription, translation, speech and realtime are separate upstream routes; tick only the ones this provider offers.' },
  { id: 'Images and video', hint: 'Generation, editing, variations and video are separate upstream routes; tick only what this provider serves.' },
  { id: 'Other', hint: 'Management surfaces and hosted extras. None of these is needed for ordinary chat traffic.' },
];

export const DEFAULT_CAPABILITIES = [
  'chat', 'responses', 'embeddings', 'audio-transcription', 'audio-speech',
  'images-generations', 'models', 'messages', 'tool-calling', 'reasoning', 'vision',
  'audio-translation', 'images-edits', 'images-variations', 'moderations', 'video',
  'realtime', 'vector-stores', 'containers', 'fine-tuning', 'evals', 'search',
];

export const DIALECT_CAPABILITIES = {
  'open-ai': ['chat', 'responses', 'embeddings', 'ocr', 'audio-transcription', 'audio-speech', 'images-generations', 'audio-translation', 'images-edits', 'images-variations', 'moderations', 'video', 'realtime', 'vector-stores', 'containers', 'fine-tuning', 'evals', 'search', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'mistral-vibe-api': ['chat', 'responses', 'embeddings', 'ocr', 'audio-transcription', 'audio-speech', 'images-generations', 'audio-translation', 'images-edits', 'images-variations', 'moderations', 'video', 'realtime', 'vector-stores', 'containers', 'fine-tuning', 'evals', 'search', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'anthropic': ['chat', 'responses', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'claude-cli': ['chat', 'responses', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'zcode': ['chat', 'responses', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'freecode': ['chat', 'responses', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'codex': ['chat', 'responses', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'command-code-go': ['chat', 'responses', 'models', 'messages', 'tool-calling', 'reasoning', 'vision', 'audio-transcription', 'audio-speech', 'images-generations'],
  'modal-vllm': ['chat', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'google': ['chat', 'responses', 'embeddings', 'audio-transcription', 'audio-speech', 'images-generations', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'google-ai-studio': ['chat', 'responses', 'embeddings', 'audio-transcription', 'audio-speech', 'images-generations', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'copilot': ['chat', 'responses', 'embeddings', 'audio-transcription', 'audio-speech', 'images-generations', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
  'cursor': ['chat', 'responses', 'embeddings', 'audio-transcription', 'audio-speech', 'images-generations', 'models', 'messages', 'tool-calling', 'reasoning', 'vision'],
};

export function unsupportedCapabilities(dialectWire, ids) {
  const served = DIALECT_CAPABILITIES[dialectWire];
  if (!served) return [];
  const available = new Set(served);
  return capabilityIds(ids).filter((id) => !available.has(id));
}

export function syncCapabilitiesToDialect(dialectWire, capabilityBoxes) {
  const served = DIALECT_CAPABILITIES[dialectWire];
  if (!served) return;
  const available = new Set(served);
  for (const [id, input] of capabilityBoxes) {
    if (input.checked && !available.has(id)) input.checked = false;
  }
}

export function capabilityIds(selected) {
  const wanted = new Set(selected ?? []);
  return CAPABILITIES.filter((capability) => wanted.has(capability.id)).map((capability) => capability.id);
}

const KEY_STRATEGIES = ['priority', 'round-robin', 'random', 'least-used'];
const COOLDOWN_SCOPES = ['account', 'model', 'provider'];
const DELETE_PROVIDER_CONFIRM_KEY = 'manarouter.confirm.deleteProvider';
const PROVIDER_SORT_KEY = 'manarouter.providers.sort';
const PROVIDER_PINS_KEY = 'manarouter.providers.pins';
const PROVIDER_ORDER_KEY = 'manarouter.providers.order';
const PROVIDER_SORT_MODES = [
  ['name', 'Name (A–Z)'],
  ['added', 'Date added'],
  ['keys', 'Number of keys'],
  ['manual', 'Manual order'],
];
const PROVIDER_SORT_IDS = new Set(PROVIDER_SORT_MODES.map(([id]) => id));

const PROVIDER_NAME_ALIASES = Object.freeze({
  cheaperinference: 'Cheaper Inference',
  commandcodego: 'Command Code Go',
  freetheai: 'FreeTheAI',
  local8100: 'Local 8100',
  onerouter: 'OneRouter',
  uncloseai: 'Unclose AI',
  vllm: 'vLLM',
});

function providerDisplayName(id) {
  return deriveDisplayName(id, { aliases: PROVIDER_NAME_ALIASES, stripSlash: false }) || 'Unnamed provider';
}

function healthTone(health) {
  const match = /chip-(green|amber|red|neutral)/.exec(health?.cls ?? '');
  return match ? match[1] : 'neutral';
}

function providerIssue(provider) {
  for (const value of [provider?.last_error, provider?.lastError, provider?.error]) {
    if (typeof value === 'string' && value.trim()) return value.trim();
    if (value && typeof value === 'object') {
      const message = value.message ?? value.detail ?? value.error;
      if (typeof message === 'string' && message.trim()) return message.trim();
    }
  }
  return '';
}

export const PROVIDER_PRESETS = {
  providers: [
    { name: 'Custom (manual)', dialect: 'open-ai', baseUrl: '', auth: 'bearer', hint: 'No defaults; set the dialect, base URL, and auth manually.' },
    { name: 'OpenAI', dialect: 'open-ai', baseUrl: 'https://api.openai.com/v1', auth: 'bearer', capabilities: ['chat', 'responses', 'embeddings', 'audio-transcription', 'audio-speech', 'images-generations', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'api.openai.com. Add your OpenAI API key as an account secret after saving.' },
    { name: 'OpenRouter', dialect: 'open-ai', baseUrl: 'https://openrouter.ai/api/v1', auth: 'bearer', capabilities: ['chat', 'responses', 'embeddings', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'openrouter.ai. Add your OpenRouter API key as an account secret after saving.' },
    { name: 'Groq', dialect: 'open-ai', baseUrl: 'https://api.groq.com/openai/v1', auth: 'bearer', capabilities: ['chat', 'models', 'audio-transcription', 'audio-speech', 'tool-calling', 'reasoning'], hint: 'groq.com. Add your Groq API key as an account secret after saving.' },
    { name: 'Together AI', dialect: 'open-ai', baseUrl: 'https://api.together.xyz/v1', auth: 'bearer', capabilities: ['chat', 'embeddings', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'together.xyz. Add your Together API key as an account secret after saving.' },
    { name: 'Mistral', dialect: 'open-ai', baseUrl: 'https://api.mistral.ai/v1', auth: 'bearer', capabilities: ['chat', 'embeddings', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'mistral.ai. Add your Mistral API key as an account secret after saving.' },
    { name: 'DeepSeek', dialect: 'open-ai', baseUrl: 'https://api.deepseek.com/v1', auth: 'bearer', capabilities: ['chat', 'responses', 'models', 'tool-calling', 'reasoning'], hint: 'deepseek.com. Add your DeepSeek API key as an account secret after saving.' },
    { name: 'Fireworks AI', dialect: 'open-ai', baseUrl: 'https://api.fireworks.ai/inference/v1', auth: 'bearer', capabilities: ['chat', 'embeddings', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'fireworks.ai. Add your Fireworks API key as an account secret after saving.' },
    { name: 'Perplexity', dialect: 'open-ai', baseUrl: 'https://api.perplexity.ai', auth: 'bearer', capabilities: ['chat', 'models', 'tool-calling', 'reasoning'], hint: 'perplexity.ai. Add your Perplexity API key as an account secret after saving.' },
    { name: 'Cohere', dialect: 'open-ai', baseUrl: 'https://api.cohere.com/compatibility/v1', auth: 'bearer', capabilities: ['chat', 'embeddings', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'cohere.com, OpenAI-compatibility surface. Add your Cohere API key as an account secret after saving.' },
    { name: 'Anthropic', dialect: 'anthropic', baseUrl: 'https://api.anthropic.com/v1', auth: 'bearer', capabilities: ['messages', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'api.anthropic.com. Add your Anthropic API key as an account secret after saving.' },
    { name: 'Google Gemini', dialect: 'google-ai-studio', baseUrl: 'https://generativelanguage.googleapis.com/v1beta', auth: 'api-key-header', capabilities: ['chat', 'embeddings', 'models', 'tool-calling', 'reasoning', 'vision'], authHeader: 'x-goog-api-key', hint: 'The public Gemini API at generativelanguage.googleapis.com, reached with an AI Studio API key. Add the key as an account secret after saving; this endpoint wants it in the x-goog-api-key header.' },
    { name: 'Fish Audio', dialect: 'open-ai', baseUrl: 'https://api.fish.audio', auth: 'bearer', capabilities: ['audio-speech'], routeOverrides: { 'audio-speech': 'v1/tts' }, hint: 'Speech synthesis only, on /v1/tts. Add your Fish Audio API key as an account secret after saving. The upstream body still uses Fish voice references rather than the OpenAI voice field.' },
    { name: 'ElevenLabs', dialect: 'open-ai', baseUrl: 'https://api.elevenlabs.io', auth: 'header', authName: 'xi-api-key', authPrefix: '', capabilities: ['audio-speech'], hint: 'Speech synthesis only, sent with the xi-api-key header. The catalog marks the endpoint UNCERTAIN: synthesis lives under /v1/text-to-speech/{voice_id}, and a static route override cannot carry a per-request voice id.' },
    { name: 'Deepgram', dialect: 'open-ai', baseUrl: 'https://api.deepgram.com', auth: 'header', authName: 'Authorization', authPrefix: 'Token ', capabilities: ['audio-transcription'], routeOverrides: { 'audio-transcription': 'v1/listen' }, hint: 'Transcription only, on /v1/listen. The Authorization header carries the key with a Token prefix; add the key as an account secret after saving.' },
    { name: 'Stability AI', dialect: 'open-ai', baseUrl: 'https://api.stability.ai', auth: 'bearer', capabilities: ['images-generations'], routeOverrides: { 'images-generations': 'v1/stable-image/generate/core' }, hint: 'Image generation only, on /v1/stable-image/generate/core. Add your Stability AI API key as an account secret after saving; the upstream body is multipart rather than the OpenAI JSON shape.' },
  ],
  platforms: [
    { name: 'NVIDIA NIM', dialect: 'open-ai', baseUrl: 'https://integrate.api.nvidia.com/v1', auth: 'bearer', capabilities: ['chat', 'embeddings', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'NVIDIA NIM inference endpoints. Add your NVIDIA API key as an account secret after saving.' },
    { name: 'Codex', dialect: 'codex', baseUrl: 'https://chatgpt.com/backend-api/codex', auth: 'oauth', platform: 'openai-codex', capabilities: ['chat', 'responses', 'tool-calling', 'reasoning', 'vision'], hint: 'OpenAI Codex — OAuth sign-in from the panel.' },
    { name: 'Copilot', dialect: 'copilot', baseUrl: 'https://api.githubcopilot.com', auth: 'oauth', platform: 'github-copilot', capabilities: ['chat', 'responses', 'messages', 'embeddings', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'GitHub Copilot — OAuth sign-in from the panel.' },
    { name: 'Cursor', dialect: 'cursor', baseUrl: 'https://api2.cursor.sh', auth: 'oauth', platform: 'cursor', capabilities: ['chat', 'tool-calling'], hint: 'Cursor — OAuth sign-in from the panel. The sign-in finishes in Cursor’s own tab and the panel learns of it by polling, so nothing is ever pasted back here.' },
    { name: 'Z Code', dialect: 'zcode', baseUrl: 'https://zcode.z.ai/api/v1/zcode-plan/anthropic/v1', auth: 'oauth', platform: 'zcode', capabilities: ['messages', 'tool-calling', 'reasoning'], hint: 'Z.ai coding plan — sign in with the ZCode desktop app’s own login flow; the link opens at zcode.z.ai and the panel waits for the browser.' },
    { name: 'Claude Code', dialect: 'claude-cli', baseUrl: 'https://api.anthropic.com/v1', auth: 'oauth', platform: 'claude', capabilities: ['messages', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'Claude Code with a Claude subscription (Pro/Max) — sign-in happens on claude.ai and Anthropic shows a one-time code; the panel asks you to paste it. Do not add an API key: the subscription token is the credential, and an sk-ant-api… key is refused on this surface.' },
    { name: 'Freecode', dialect: 'freecode', baseUrl: 'https://api.freecode.sh/api/workspace/inference/v1', auth: 'oauth', platform: 'freecode', capabilities: ['chat', 'messages', 'models', 'tool-calling', 'reasoning', 'vision'], hint: 'Sign in with your Freecode account through the loopback browser flow or device code, then sync the available funded models. Requests carry an Anthropic Messages body and a per-request DPoP proof; chat requests are translated to that surface.' },
    { name: 'Command Code', dialect: 'command-code-go', baseUrl: 'https://api.commandcode.ai', auth: 'bearer', capabilities: ['chat', 'models', 'tool-calling', 'reasoning'], hint: 'Command Code — bearer auth.' },
    { name: 'Modal vLLM', dialect: 'modal-vllm', baseUrl: '', auth: 'modal', hint: 'Enter your Modal app’s HTTPS public URL (for example https://your-app--serve.modal.run). Add the Modal Token ID.Token Secret as the account secret after saving; the panel sends it as Modal-Key and Modal-Secret headers.' },
    { name: 'OpenCode Zen', dialect: 'open-ai', baseUrl: 'https://opencode.ai/zen/v1', auth: 'bearer', capabilities: ['chat', 'responses', 'models', 'tool-calling', 'reasoning'], hint: 'OpenCode Console, pay-as-you-go. Needs a funded key: the free models are refused outside the OpenCode client, so they cannot be routed from here.' },
    { name: 'OpenCode Go', dialect: 'open-ai', baseUrl: 'https://opencode.ai/zen/go/v1', auth: 'bearer', capabilities: ['chat', 'responses', 'models', 'tool-calling', 'reasoning'], hint: 'OpenCode Go subscription tier. Every request needs an x-opencode-session header, which this provider will not add for you — set it as a static header. Only the models your plan lists will answer; sync them from this host.' },
  ],
};

const ALL_PRESETS = [...PROVIDER_PRESETS.providers, ...PROVIDER_PRESETS.platforms];

export const DIALECT_BASE_URLS = Object.freeze({
  google: 'https://generativelanguage.googleapis.com/v1beta',
  ...Object.fromEntries(
    ALL_PRESETS
      .filter((preset) => preset.baseUrl && preset.dialect !== 'open-ai' && preset.dialect !== 'anthropic')
      .map((preset) => [preset.dialect, preset.baseUrl]),
  ),
});

export const DIALECT_OAUTH_PLATFORMS = Object.freeze(Object.fromEntries(
  PROVIDER_PRESETS.platforms
    .filter((preset) => preset.auth === 'oauth' && preset.platform)
    .map((preset) => [preset.dialect, preset.platform]),
));

const DIALECT_HAS_NON_OAUTH = new Set(
  PROVIDER_PRESETS.platforms
    .filter((preset) => preset.auth !== 'oauth')
    .map((preset) => preset.dialect),
);

export const AUTH_KINDS = [
  ['bearer', 'Authorization: Bearer'],
  ['api-key-header', 'API key header (x-api-key)'],
  ['header', 'Custom header'],
  ['query-param', 'Query parameter'],
  ['oauth', 'OAuth (platform-managed)'],
  ['modal', 'Modal-Key + Modal-Secret'],
];

export function buildOAuthAccountForm(p, ctx, onConnected, isDrawerOpen = () => true) {
  const platformId = p.auth.platform;
  const provider = { provider_id: p.id };
  const path = (id) => `/api/oauth/sessions/${encodeURIComponent(id)}`;
  const post = (attempt, action, body = provider) =>
    api.post(`${path(attempt.id)}/${action}`, body, { signal: attempt.signal });
  const paste = redirectPaste((attempt, url) => post(attempt, 'redirect', { ...provider, url }));
  const progress = h('div', { class: 'muted', role: 'status' });
  const connect = h('button', { type: 'button', class: 'btn btn-primary' }, 'Connect');
  let details;
  const discover = (signal) => api.get('/api/oauth', { signal }).then(({ platforms = [] }) =>
    platforms.find((entry) => entry.id === platformId));
  discover(AbortSignal.timeout(10_000)).then((platform) => {
    details = platform;
    if (details?.flow === 'device') connect.textContent = 'Connect with a device code';
    if (details?.flow === 'paste') connect.textContent = 'Connect and paste the code';
  }).catch(() => {});

  const controls = oauthControls({
    connect,
    run: async (attempt) => {
      progress.textContent = 'Starting sign-in…';
      const platform = details ?? await discover(attempt.signal);
      const actions = { browser: 'authorize', paste: 'paste', device: 'device-code', screen: 'screen' };
      const flow = platform?.flow;
      const action = actions[flow];
      if (!action) throw new Error('No OAuth flow is available for this provider.');
      const start = await oauthStart(`/api/oauth/${encodeURIComponent(platformId)}/${action}`, provider);
      attempt.use(start.session_id);

      if (flow === 'device') {
        progress.replaceChildren(
          attempt.open(start.verification_uri),
          ' and enter this code: ',
          h('strong', { class: 'mono' }, start.user_code),
        );
        return poll(attempt, Number(start.interval_seconds) * 1000, Number(start.expires_in_seconds));
      }
      if (flow === 'screen') {
        progress.replaceChildren('Waiting for you to finish signing in… ', attempt.open(start.login_url));
        return poll(attempt, 1000);
      }

      const link = attempt.open(start.authorization_url);
      progress.replaceChildren(
        flow === 'paste' ? 'Waiting for you to paste the code… ' : 'Waiting for you to finish signing in… ',
        link,
        ' ',
        copyButton(link.href, { label: 'Copy URL', title: 'Copy the authorization URL' }),
      );
      paste.show(attempt, { codeOnly: flow === 'paste', acceptAnyPaste: false });
      return post(attempt, 'complete');
    },
    retire: (id, signal) => api.del(path(id), { body: provider, signal }),
    onBusy: (busy) => { if (!busy) paste.hide(); },
    onCancel: () => {
      paste.hide();
      progress.textContent = 'Sign-in cancelled.';
    },
    onError: (error) => {
      paste.hide();
      progress.replaceChildren(errorBlock(error));
    },
    onSuccess: (result) => {
      progress.textContent = 'Connected.';
      ctx.toast.success(`Connected ${result.account?.label || 'OAuth account'}.`);
      if (isDrawerOpen() && onConnected) Promise.resolve(onConnected()).catch(() => {});
    },
  });
  const actions = h('div', { class: 'dialog-actions' }, connect, controls.cancel);
  return h('div', {}, actions, progress, paste.block);

  async function poll(attempt, delay, ttl = 600) {
    const deadline = Date.now() + (ttl > 0 ? ttl : 600) * 1000;
    let intervalMs = Math.max(1000, delay || 0);
    while (Date.now() < deadline) {
      await oauthWait(Math.min(deadline - Date.now(), intervalMs), attempt.signal);
      if (Date.now() >= deadline) break;
      let result;
      try {
        result = await post(attempt, 'poll');
      } catch (error) {
        attempt.signal.throwIfAborted();
        const status = Number(error.status) || 0;
        if (status >= 400 && status < 500 && status !== 409 && status !== 429) throw error;
        continue;
      }
      if (result.status === 'complete') return result;
      if (result.status === 'failed') {
        throw new ApiError(502, result.code ?? 'oauth_error', result.message ?? 'The OAuth sign-in failed.', result.details);
      }
      intervalMs = Math.max(intervalMs, (Number(result.interval_seconds ?? result.retry_after_seconds) || 0) * 1000);
    }
    throw new Error('Sign-in expired. Start a new attempt to try again.');
  }
}

export async function renderProviders(mount, ctx) {
  let providers = [];
  const keyTests = new Map();
  let drawerId = null;
  let drawerOpen = false;
  let detailOpen = false;
  let activeForm = null;
  let filterText = '';
  const inlineDrafts = new Map();
  let sortMode = (() => {
    try {
      const stored = localStorage.getItem(PROVIDER_SORT_KEY);
      return PROVIDER_SORT_IDS.has(stored) ? stored : 'name';
    } catch {
      return 'name';
    }
  })();
  let pinned = new Set(storedIdList(PROVIDER_PINS_KEY));
  let manualOrder = storedIdList(PROVIDER_ORDER_KEY);
  let draggedId = null;
  let dragSuppressed = false;

  mount.classList?.add('providers-view');

  const tableWrap = h('div', { class: 'table-scroll' });
  const workWrap = h('div', { class: 'provider-work' });
  let detailRow = null;
  const count = h('span', { class: 'count provider-count', 'aria-live': 'polite' });
  const newBtn = h('button', { class: 'btn btn-primary provider-add', type: 'button' }, icon('plus'), 'Add provider');
  const testAllBtn = h('button', { class: 'btn btn-sm provider-test-all', type: 'button' }, 'Test all keys');
  const quotaCache = new Map();
  let quotaLoaded = false;

  async function loadQuota() {
    if (quotaLoaded) return quotaCache;
    quotaLoaded = true;
    try {
      const data = await api.get('/api/quota');
      const entries = Array.isArray(data) ? data
        : Array.isArray(data?.accounts) ? data.accounts
          : Array.isArray(data?.results) ? data.results
            : [];
      for (const entry of entries) {
        if (!entry || typeof entry !== 'object') continue;
        const provider = typeof entry.provider === 'string' ? entry.provider : entry.provider?.id;
        const account = typeof entry.account === 'string' ? entry.account : entry.account?.id;
        if (!provider || !account) continue;
        quotaCache.set(`${provider}|${account}`, entry);
      }
    } catch {}
    return quotaCache;
  }

  const refreshBtn = h('button', { class: 'btn btn-ghost provider-refresh', type: 'button' }, icon('sync'), 'Refresh');
  const sortSel = h('select', { class: 'input', 'aria-label': 'Sort providers' },
    ...PROVIDER_SORT_MODES.map(([id, text]) => h('option', { value: id }, text)));
  sortSel.value = sortMode;
  const sortControl = h('label', { class: 'provider-sort' },
    h('span', { class: 'provider-sort-label' }, 'Sort'), sortSel);
  const filterInput = h('input', {
    class: 'input provider-filter',
    type: 'search',
    placeholder: 'Filter by name, ID, or dialect',
    'aria-label': 'Filter providers by name, ID, or dialect',
    autocomplete: 'off',
    spellcheck: 'false',
  });
  filterInput.addEventListener('input', () => {
    filterText = filterInput.value.trim().toLowerCase();
    renderTable();
  });

  const deleteWarning = toggle('Do not warn before deleting a provider', {
    checked: deleteProviderWarningDisabled(),
  });
  deleteWarning.input.addEventListener('change', () => {
    try {
      if (deleteWarning.input.checked) localStorage.setItem(DELETE_PROVIDER_CONFIRM_KEY, 'true');
      else localStorage.removeItem(DELETE_PROVIDER_CONFIRM_KEY);
    } catch {
      ctx.toast.warning('This browser could not save the provider deletion preference.');
    }
  });
  const listFoot = h('div', { class: 'provider-list-foot' },
    h('p', { class: 'provider-list-hint' }, 'Pinned providers stay on top. Drag a row to reorder.'),
    h('div', { class: 'provider-delete-pref' },
      deleteWarning.row,
      h('p', { class: 'hint' }, 'Deleting a provider still requires an explicit Delete click.')));
  const toolbar = h('div', { class: 'toolbar provider-toolbar' },
    h('div', { class: 'provider-filter-wrap' }, filterInput, count),
    h('div', { class: 'provider-tools' },
      sortControl,
      h('span', { class: 'toolbar-divider', 'aria-hidden': 'true' }),
      refreshBtn,
      testAllBtn,
      newBtn));

  mount.replaceChildren(toolbar, tableWrap, listFoot);

  mount.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape' || !drawerOpen || document.querySelector('.dialog-backdrop')) return;
    closeDrawer();
  });

  function saveSort(mode) {
    sortMode = mode;
    sortSel.value = mode;
    try {
      localStorage.setItem(PROVIDER_SORT_KEY, mode);
    } catch {
      ctx.toast.warning('This browser could not save the provider sort preference.');
    }
  }

  function savePins() {
    if (!storeIdList(PROVIDER_PINS_KEY, [...pinned])) {
      ctx.toast.warning('This browser could not save pinned providers.');
    }
  }

  function saveManualOrder(ids) {
    manualOrder = ids;
    if (!storeIdList(PROVIDER_ORDER_KEY, ids)) {
      ctx.toast.warning('This browser could not save the provider order.');
    }
  }

  function orderedProviders() {
    const source = providers.slice();
    const configIndex = new Map(source.map((p, index) => [p.id, index]));
    const manualIndex = new Map(manualOrder.map((id, index) => [id, index]));
    if (sortMode === 'name') {
      source.sort((a, b) => String(a.id).localeCompare(String(b.id), undefined, { sensitivity: 'base', numeric: true }));
    } else if (sortMode === 'keys') {
      source.sort((a, b) => (b.accounts?.length ?? 0) - (a.accounts?.length ?? 0)
        || String(a.id).localeCompare(String(b.id), undefined, { sensitivity: 'base', numeric: true }));
    } else if (sortMode === 'manual') {
      source.sort((a, b) => (manualIndex.get(a.id) ?? Number.MAX_SAFE_INTEGER) - (manualIndex.get(b.id) ?? Number.MAX_SAFE_INTEGER)
        || (configIndex.get(a.id) ?? 0) - (configIndex.get(b.id) ?? 0));
    }
    return [...source.filter((p) => pinned.has(p.id)), ...source.filter((p) => !pinned.has(p.id))];
  }

  function togglePin(id) {
    if (pinned.has(id)) pinned.delete(id); else pinned.add(id);
    savePins();
    renderTable();
  }

  function switchSort(mode) {
    if (mode === 'manual') {
      saveManualOrder(orderedProviders().map((p) => p.id));
    }
    saveSort(mode);
    renderTable();
  }

  function reorderProvider(sourceId, targetId) {
    if (sourceId === targetId) return;
    if (pinned.has(sourceId) !== pinned.has(targetId)) return;
    const list = orderedProviders();
    const from = list.findIndex((p) => p.id === sourceId);
    if (from < 0) return;
    const [moved] = list.splice(from, 1);
    const insertAt = list.findIndex((p) => p.id === targetId);
    list.splice(insertAt < 0 ? list.length : insertAt, 0, moved);
    saveManualOrder(list.map((p) => p.id));
    saveSort('manual');
    renderTable();
  }

  sortSel.addEventListener('change', () => switchSort(sortSel.value));
  newBtn.addEventListener('click', () => { void openFormDrawer(null); });

  function paintTestChip(providerId, verdict) {
    keyTests.set(providerId, verdict);
    const row = tableWrap.querySelector(`tr[data-provider-id="${CSS.escape(providerId)}"]`);
    const badge = row?.querySelector('[data-test-chip]');
    if (!badge) return;
    badge.textContent = verdict.state === 'testing' ? 'Testing…'
      : verdict.state === 'ok' ? 'key OK'
        : 'key failed';
    badge.className = 'provider-test-chip is-' + verdict.state;
    badge.hidden = false;
    badge.title = verdict.detail ?? '';
  }

  async function testAllKeys() {
    const targets = providers.filter((p) =>
      Array.isArray(p.accounts) && p.accounts.some((a) => a && a.enabled !== false)
      && Array.isArray(p.models) && p.models.length > 0);
    if (!targets.length) {
      ctx.toast.info('No provider has both an enabled account and a model to test.');
      return;
    }
    testAllBtn.disabled = true;
    let ok = 0;
    let failed = 0;
    for (const p of targets) {
      paintTestChip(p.id, { state: 'testing' });
      try {
        const started = performance.now();
        const result = await api.post('/api/models/test', {
          provider: p.id,
          model: p.models[0].id,
          prompt: 'Reply with the single word OK.',
        }, { skipAuthRedirect: true });
        const elapsed = Math.round(performance.now() - started);
        const answer = typeof result?.response === 'string' ? result.response.trim() : '';
        paintTestChip(p.id, {
          state: 'ok',
          detail: `Answered in ${elapsed} ms${answer ? `: ${answer.slice(0, 120)}` : ''}`,
        });
        ok += 1;
      } catch (err) {
        paintTestChip(p.id, { state: 'failed', detail: err?.message ?? 'the request failed' });
        failed += 1;
      }
    }
    testAllBtn.disabled = false;
    if (failed > 0) {
      ctx.toast.warning(`Test all keys: ${ok} OK, ${failed} failed.`);
    } else {
      ctx.toast.success(`Test all keys: ${ok} providers answered.`);
    }
  }
  testAllBtn.addEventListener('click', () => { void testAllKeys(); });
  refreshBtn.addEventListener('click', () => reload(true));

  let lastDigest = null;
  let pendingRefresh = false;
  let digestRefreshInFlight = false;
  if (typeof ctx.onHealth === 'function') {
    ctx.onHealth((health) => {
      const digest = health?.snapshot?.digest ?? null;
      if (digest === null) return;
      if (lastDigest === null) { lastDigest = digest; return; }
      if (digest !== lastDigest) {
        lastDigest = digest;
        pendingRefresh = true;
      }
      if (!pendingRefresh || digestRefreshInFlight) return;
      if (drawerOpen || operatorIsEditing()) return;
      pendingRefresh = false;
      digestRefreshInFlight = true;
      reload(true).finally(() => { digestRefreshInFlight = false; });
    });
  }

  function operatorIsEditing() {
    const el = document.activeElement;
    if (!el || el.nodeType !== 1) return false;
    const tag = String(el.tagName).toUpperCase();
    if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT') return false;
    return typeof mount.contains === 'function' && mount.contains(el);
  }

  function deleteProviderWarningDisabled() {
    try { return localStorage.getItem(DELETE_PROVIDER_CONFIRM_KEY) === 'true'; }
    catch { return false; }
  }

  let reloadSeq = 0;
  async function reload(force = false) {
    const seq = ++reloadSeq;
    try {
      const next = (await ctx.loadProviders(force)).slice();
      if (seq !== reloadSeq) return;
      providers = next;
    } catch (err) {
      if (seq === reloadSeq) tableWrap.replaceChildren(errorBlock(err));
      return;
    }
    renderTable();
    if (drawerId) {
      const fresh = providers.find((p) => p.id === drawerId);
      if (fresh) await openDetailDrawer(fresh, { silent: true });
      else closeDrawer();
    }
  }

  function providerMatches(p) {
    if (!filterText) return true;
    return [p.id, p.label, p.dialect].some((value) => String(value ?? '').toLowerCase().includes(filterText));
  }

  function countMetric(value, unit, { muted = false, empty = false, title = null } = {}) {
    if (empty) return h('span', { class: 'provider-metric is-empty', title }, 'No accounts');
    return h('span', {
      class: 'provider-metric' + (muted ? ' is-muted' : ''),
      title,
    },
      h('span', { class: 'provider-metric-n' }, String(value)),
      ' ',
      h('span', { class: 'provider-metric-unit' }, unit));
  }

  function copyIdButton(id) {
    const label = 'Copy provider ID ' + id;
    const btn = h('button', {
      class: 'icon-btn provider-copy',
      type: 'button',
      title: 'Copy provider ID',
      'aria-label': label,
    }, icon('copy'));
    btn.addEventListener('click', async (e) => {
      e.stopPropagation();
      const ok = await copyText(id);
      btn.replaceChildren(icon(ok ? 'check' : 'x'));
      btn.classList.toggle('copy-ok', ok);
      btn.title = ok ? 'Copied' : 'Copy failed';
      btn.setAttribute('aria-label', ok ? 'Copied provider ID ' + id : 'Could not copy provider ID ' + id);
      setTimeout(() => {
        btn.replaceChildren(icon('copy'));
        btn.classList.remove('copy-ok');
        btn.title = 'Copy provider ID';
        btn.setAttribute('aria-label', label);
      }, 1600);
    });
    return btn;
  }

  function emptyAddButton() {
    const btn = h('button', { class: 'btn btn-primary', type: 'button' }, icon('plus'), 'Add provider');
    btn.addEventListener('click', () => { void openFormDrawer(null); });
    return btn;
  }

  function endDrag() {
    draggedId = null;
    document.body?.classList.remove('provider-dragging');
    tableWrap.querySelectorAll('.drag-over, .dragging').forEach((row) => {
      row.classList.remove('drag-over');
      row.classList.remove('dragging');
    });
    setTimeout(() => { dragSuppressed = false; }, 0);
  }

  function providerTable(tbody) {
    return h('table', { class: 'tbl provider-table' },
      h('thead', {}, h('tr', {},
        h('th', { scope: 'col', class: 'pin-col' }, h('span', { class: 'sr-only' }, 'Pin and reorder')),
        h('th', { scope: 'col' }, 'Provider'),
        h('th', { scope: 'col', class: 'provider-accounts-col' }, 'Accounts'),
        h('th', { scope: 'col', class: 'provider-models-col' }, 'Models'),
        h('th', { scope: 'col', class: 'provider-health-col' }, 'Health'),
        h('th', { scope: 'col', class: 'actions-col' }, 'Actions'))),
      tbody);
  }

  function renderTable() {
    const ordered = orderedProviders();
    const visible = ordered.filter(providerMatches);
    const total = providers.length;
    const totalLabel = `${total} provider${total === 1 ? '' : 's'}`;
    const countParts = [h('strong', { class: 'provider-count-n' }, String(filterText ? visible.length : total))];
    if (filterText) countParts.push(' of ', h('strong', { class: 'provider-count-n' }, String(total)));
    countParts.push(total === 1 ? ' provider' : ' providers');
    count.replaceChildren(...countParts);
    count.title = filterText ? `Filtered by “${filterInput.value.trim()}”` : totalLabel;
    listFoot.hidden = total === 0;
    tableWrap.classList.toggle('is-empty', total === 0 || visible.length === 0);

    if (!total) {
      if (drawerOpen) {
        tableWrap.classList.remove('is-empty');
        tableWrap.replaceChildren(providerTable(h('tbody')));
        placeDetailRow();
        return;
      }
      tableWrap.replaceChildren(h('div', { class: 'provider-empty' },
        h('div', { class: 'provider-empty-mark', 'aria-hidden': 'true' }, icon('plus')),
        h('h2', {}, 'No providers yet'),
        h('p', {}, 'A provider is an upstream account source — OpenAI, Anthropic, a proxy — that the router forwards to. Add one, then connect an account and sync its models.'),
        emptyAddButton()));
      return;
    }

    if (!visible.length) {
      const clear = h('button', { class: 'btn btn-sm', type: 'button' }, 'Clear filter');
      clear.addEventListener('click', () => {
        filterInput.value = '';
        filterText = '';
        renderTable();
        filterInput.focus();
      });
      tableWrap.replaceChildren(h('div', { class: 'provider-empty is-filtered' },
        h('h2', {}, 'No providers match “', filterInput.value.trim(), '”'),
        h('p', {}, 'Try a provider name, ID, or dialect. The filter matches any part of the value.'),
        clear));
      return;
    }

    if (detailOpen && drawerId && !visible.some((p) => p.id === drawerId)) closeDrawer();

    const tbody = h('tbody');
    visible.forEach((p) => {
      const health = deriveProviderHealth(p);
      const tone = healthTone(health);
      const healthLabel = health.label ? health.label.charAt(0).toUpperCase() + health.label.slice(1) : 'Unknown';
      const issue = providerIssue(p);
      const accounts = Array.isArray(p.accounts) ? p.accounts : [];
      const enabledCount = accounts.filter((a) => a && a.enabled !== false).length;
      const models = Array.isArray(p.models) ? p.models : [];
      const isPinned = pinned.has(p.id);
      const isOpen = detailOpen && drawerId === p.id;
      const label = typeof p.label === 'string' ? p.label.trim() : '';
      const name = label || providerDisplayName(p.id);

      const openBtn = h('button', {
        class: 'btn btn-sm provider-open',
        type: 'button',
        'aria-expanded': isOpen ? 'true' : 'false',
      }, isOpen ? 'Close' : 'Open');
      openBtn.addEventListener('click', (e) => {
        e.stopPropagation();
        if (detailOpen && drawerId === p.id) closeDrawer();
        else void openDetailDrawer(p);
      });

      const needsAccount = accounts.length === 0;

      const pinBtn = h('button', {
        class: 'pin-btn' + (isPinned ? ' pinned' : ''),
        type: 'button',
        'aria-pressed': isPinned ? 'true' : 'false',
        'aria-label': (isPinned ? 'Unpin ' : 'Pin to top ') + p.id,
        title: isPinned ? 'Unpin' : 'Pin to top',
      }, icon('pin'));
      pinBtn.addEventListener('click', (e) => { e.stopPropagation(); togglePin(p.id); });

      const grip = h('span', {
        class: 'icon-btn provider-grip',
        'aria-hidden': 'true',
        title: 'Drag to reorder',
      }, icon('grip'));
      const pinCell = h('td', { class: 'pin-col' }, grip, pinBtn);

      const dialect = String(p.dialect ?? '').trim();
      const showDialect = dialect !== '' && dialect.toLowerCase() !== String(p.id).toLowerCase();
      const identity = h('td', { class: 'provider-cell' },
        h('div', { class: 'provider-title-row' },
          h('span', { class: 'provider-disclosure', 'aria-hidden': 'true' }, h('span', { class: 'provider-chevron' })),
          h('span', { class: 'provider-name', title: name }, name),
          h('span', { class: 'provider-id mono', title: 'Provider ID: ' + p.id }, p.id),
          copyIdButton(p.id),
          h('span', { class: 'provider-test-chip', 'data-test-chip': '', hidden: true })),
        h('div', { class: 'provider-sub' },
          showDialect
            ? h('span', { class: 'provider-dialect', title: 'API dialect' }, dialect)
            : null));

      const accountsMetric = accounts.length
        ? countMetric(
          enabledCount < accounts.length ? `${enabledCount}/${accounts.length}` : accounts.length,
          accounts.length === 1 ? 'account' : 'accounts',
          {
            muted: enabledCount === 0,
            title: `${enabledCount} of ${accounts.length} account${accounts.length === 1 ? '' : 's'} enabled`,
          })
        : countMetric(0, 'accounts', { empty: true, title: 'No accounts configured' });
      const modelsMetric = countMetric(models.length, models.length === 1 ? 'model' : 'models', {
        muted: models.length === 0,
        title: models.length === 0 ? 'No models synced yet' : `${models.length} models`,
      });

      const tr = h('tr', {
        class: 'row-click row-draggable'
          + (isPinned ? ' pinned-row' : '')
          + (isOpen ? ' is-open' : ''),
        tabindex: '0',
        'data-provider-id': p.id,
      },
        pinCell,
        identity,
        h('td', { class: 'provider-accounts-cell' }, accountsMetric),
        h('td', { class: 'provider-models-cell' }, modelsMetric),
        h('td', { class: 'provider-health-cell' },
          h('span', { class: 'provider-health is-' + tone, title: 'Health: ' + health.key },
            h('span', { class: 'provider-health-dot', 'aria-hidden': 'true' }),
            healthLabel),
          issue ? h('span', { class: 'provider-last-error', title: issue }, issue) : null),
        h('td', { class: 'actions' },
          ...(needsAccount
            ? [(() => {
                const actionLabel = p.auth?.type === 'oauth' ? 'Connect' : 'Add account';
                const btn = h('button', { class: 'btn btn-sm btn-primary', type: 'button' }, actionLabel);
                btn.addEventListener('click', (e) => { e.stopPropagation(); void openAccountDrawer(p.id); });
                return btn;
              })()]
            : []),
          openBtn),
      );

      const activate = () => {
        if (dragSuppressed) return;
        if (detailOpen && drawerId === p.id) closeDrawer();
        else void openDetailDrawer(p);
      };
      tr.addEventListener('click', activate);
      tr.addEventListener('keydown', (e) => {
        if ((e.key === 'Enter' || e.key === ' ') && e.target === tr) {
          e.preventDefault();
          activate();
        }
      });

      tr.draggable = true;
      tr.addEventListener('dragstart', (e) => {
        if (e.target.closest('button, a, input, select, textarea')) { e.preventDefault(); return; }
        draggedId = p.id;
        dragSuppressed = true;
        if (e.dataTransfer) {
          e.dataTransfer.effectAllowed = 'move';
          try { e.dataTransfer.setData('text/plain', p.id); } catch {}
        }
        document.body?.classList.add('provider-dragging');
        tr.classList.add('dragging');
      });
      tr.addEventListener('dragend', endDrag);
      tr.addEventListener('dragover', (e) => {
        if (!draggedId || draggedId === p.id || pinned.has(draggedId) !== isPinned) return;
        e.preventDefault();
        if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
        tableWrap.querySelectorAll('tr.drag-over').forEach((row) => {
          if (row !== tr) row.classList.remove('drag-over');
        });
        tr.classList.add('drag-over');
      });
      tr.addEventListener('dragleave', (e) => {
        if (e.relatedTarget && tr.contains(e.relatedTarget)) return;
        tr.classList.remove('drag-over');
      });
      tr.addEventListener('drop', (e) => {
        e.preventDefault();
        const source = draggedId;
        endDrag();
        if (source) reorderProvider(source, p.id);
      });
      tbody.append(tr);
    });
    tableWrap.replaceChildren(providerTable(tbody));
    if (drawerOpen) {
      placeDetailRow();
      if (detailOpen) syncRowState(drawerId, true);
    }
  }

  function placeDetailRow() {
    if (detailRow) {
      detailRow.remove();
      detailRow = null;
    }
    const row = h('tr', { class: 'provider-detail-row' }, h('td', { colspan: '6' }, workWrap));
    let tbody = tableWrap.querySelector('tbody');
    if (!tbody) {
      tbody = h('tbody');
      tableWrap.classList.remove('is-empty');
      tableWrap.replaceChildren(providerTable(tbody));
    }
    if (!drawerId) {
      detailRow = row;
      tbody.prepend(detailRow);
      return;
    }
    const anchor = tableWrap.querySelector('tr[data-provider-id="' + CSS.escape(drawerId) + '"]');
    if (!anchor) return;
    detailRow = row;
    anchor.after(detailRow);
  }

  function syncRowState(id, open) {
    if (!id) return;
    tableWrap.querySelectorAll('tr[data-provider-id]').forEach((row) => {
      if (row.getAttribute('data-provider-id') !== id) return;
      row.classList.toggle('is-open', open);
      const btn = row.querySelector('.provider-open');
      if (!btn) return;
      btn.textContent = open ? 'Close' : 'Open';
      btn.setAttribute('aria-expanded', open ? 'true' : 'false');
    });
  }

  function releaseForm(form = activeForm) {
    if (!form) return;
    form.dirty = false;
    if (form.guard && ctx.leaveGuard === form.guard) ctx.leaveGuard = null;
    form.guard = null;
    if (activeForm === form) activeForm = null;
  }

  async function confirmDiscardForm(message) {
    const form = activeForm;
    if (!form?.dirty) return true;
    if (form.confirming) return false;
    form.confirming = true;
    try {
      return await ctx.confirm({
        title: 'Leave without saving?',
        message,
        confirmLabel: 'Discard changes',
        cancelLabel: 'Keep editing',
        danger: true,
      });
    } finally {
      form.confirming = false;
    }
  }

  async function requestCloseDrawer(message = 'This provider has unsaved changes. Closing the form will discard them.') {
    if (!(await confirmDiscardForm(message))) return;
    closeDrawer();
  }

  function closeDrawer() {
    releaseForm();
    const closingId = drawerId;
    const wasDetail = detailOpen;
    detailOpen = false;
    drawerId = null;
    drawerOpen = false;
    if (detailRow) {
      detailRow.remove();
      detailRow = null;
    }
    workWrap.replaceChildren();
    if (wasDetail) syncRowState(closingId, false);
    if (!providers.length) renderTable();
  }

  function closeBtn(label = 'Close provider detail') {
    return dialogCloseButton(() => { void requestCloseDrawer(); }, label);
  }

  function drawerShell(title, ariaLabel) {
    const head = h('div', { class: 'drawer-head' },
      h('h2', {}, title),
      h('span', { class: 'spacer' }));
    const body = h('div', { class: 'drawer-body' });
    const drawer = h('div', { class: 'work-panel', role: 'region', 'aria-label': ariaLabel ?? title }, head, body);
    drawer.addEventListener('keydown', (e) => {
      if (e.key !== 'Escape') return;
      e.preventDefault();
      void requestCloseDrawer();
    });
    workWrap.replaceChildren(drawer);
    drawerOpen = true;
    placeDetailRow();
    return { drawer, head, body };
  }

  async function openDetailDrawer(provider, { silent = false } = {}) {
    if (!(await confirmDiscardForm('This provider has unsaved changes. Opening a provider will discard them.'))) return;
    closeDrawer();
    drawerId = provider.id;
    detailOpen = true;
    const title = provider.label ? provider.label + ' (' + provider.id + ')' : String(provider.id);
    const { drawer, head, body } = drawerShell(title);
    syncRowState(provider.id, true);
    head.append(copyButton(provider.id, { className: 'btn btn-sm', title: 'Copy provider ID' }));
    head.append(closeBtn());
    await renderDetail(body, provider);
    if (!silent) {
      drawer.tabIndex = -1;
      drawer.focus({ preventScroll: true });
      requestAnimationFrame(() => { if (drawer.isConnected) drawer.scrollIntoView({ block: 'nearest' }); });
    }
  }

  const openSections = new Set();

  function providerDisclosure(providerId, title, ...content) {
    const key = `${providerId}/${title}`;
    const details = h('details', {
      class: 'disclosure',
      'data-disclosure': key,
      open: openSections.has(key),
      ontoggle: () => {
        if (details.open) openSections.add(key);
        else openSections.delete(key);
      },
    }, h('summary', {}, title), h('div', { class: 'stack disclosure-body' }, ...content));
    return details;
  }

  async function editAccountProfile(slot, provider, account, trigger) {
    const editor = h('div', { class: 'card stack' }, h('p', { role: 'status' }, 'Loading profiles…'));
    slot.replaceChildren(editor);
    const cancel = h('button', { type: 'button', class: 'btn btn-sm', onclick: () => {
      slot.replaceChildren();
      trigger.focus();
    } }, 'Cancel');
    const status = h('div', { role: 'status' });
    try {
      const { profiles } = await api.get('/api/account-profiles');
      if (slot.firstElementChild !== editor || !slot.isConnected) return;
      const picker = createSearchSelect({
        ariaLabel: 'Search account profiles',
        placeholder: 'Search account profiles…',
        async onChoose({ value }) {
          picker.input.disabled = true;
          cancel.disabled = true;
          try {
            await api.put(`/api/providers/${encodeURIComponent(provider.id)}/accounts/${encodeURIComponent(account.id)}/assignment`, {
              owner: value === 'auto' ? null : value === 'none' ? '' : value.slice('profile:'.length),
            });
            ctx.toast.success('Account profile saved.');
            await reload(true);
          } catch (error) {
            status.replaceChildren(errorBlock(error));
            picker.input.disabled = false;
            cancel.disabled = false;
            picker.setValue('');
          }
        },
      });
      picker.setOptions([
        { value: 'auto', label: 'Match by identity' },
        { value: 'none', label: 'Unassigned' },
        ...profiles.map((profile) => ({ value: `profile:${profile.tag}`, label: profile.label || profile.tag })),
      ]);
      editor.replaceChildren(
        h('strong', {}, `Account profile for ${account.label || account.identity || account.id}`),
        picker.el, status, cancel,
      );
      picker.input.focus();
    } catch (error) {
      editor.replaceChildren(errorBlock(error), cancel);
    }
  }

  async function renderDetail(body, p) {
    const health = deriveProviderHealth(p);
    body.replaceChildren();

    const dialect = String(p.dialect ?? '').trim();
    const showDialect = dialect !== '' && dialect.toLowerCase() !== String(p.id).toLowerCase();
    const meta = h('div', { style: 'display:flex;gap:6px;flex-wrap:wrap;margin-bottom:8px;' },
      showDialect ? chip(dialect) : null,
      chip(health.label, health.cls, `health: ${health.key}`),
      p.enabled === false ? chip('provider disabled', 'chip-neutral', 'intentionally off — not an error') : null,
      p.models_synced_at ? chip(`models synced ${formatAge(p.models_synced_at)}`) : null);
    body.append(meta);

    const syncBtn = h('button', { class: 'btn', type: 'button' }, icon('sync'), ' Sync models');
    const editBtn = h('button', { class: 'btn', type: 'button' }, 'Edit');
    const enableBtn = h('button', { class: 'btn', type: 'button' }, p.enabled === false ? 'Enable provider' : 'Disable provider');
    const delBtn = h('button', { class: 'btn btn-danger', type: 'button' }, 'Delete provider');
    body.append(h('div', { class: 'toolbar', style: 'margin-top:10px;' }, syncBtn, editBtn, enableBtn, delBtn));

    syncBtn.addEventListener('click', async () => {
      if (syncBtn.disabled) return;
      syncBtn.disabled = true;
      syncBtn.replaceChildren(icon('sync'), ' Syncing…');
      syncBtn.querySelector('svg')?.classList.add('spin');
      try {
        await api.post(`/api/providers/${encodeURIComponent(p.id)}/models/sync`);
        ctx.toast.success(`Model sync for ${p.id} finished.`);
        await reload(true);
      } catch (err) {
        syncBtn.disabled = false;
        syncBtn.replaceChildren(icon('sync'), ' Sync models');
        ctx.toast.error(`Model sync for ${p.id} failed`, err);
      }
    });

    editBtn.addEventListener('click', () => { void openFormDrawer(p); });

    enableBtn.addEventListener('click', async () => {
      enableBtn.disabled = true;
      try {
        await api.put(`/api/providers/${encodeURIComponent(p.id)}`, { ...p, enabled: p.enabled === false });
        ctx.toast.success(`Provider ${p.id} ${p.enabled === false ? 'enabled' : 'disabled'}.`);
        await reload(true);
      } catch (err) {
        enableBtn.disabled = false;
        ctx.toast.error('Could not update the provider', err);
      }
    });

    delBtn.addEventListener('click', async () => {
      const accounts = Array.isArray(p.accounts) ? p.accounts : [];
      const warns = accounts.length
        ? [`This provider has ${accounts.length} account${accounts.length === 1 ? '' : 's'}. Deleting it removes their stored credentials too — they cannot be recovered from the panel.`]
        : [];
      if (!deleteProviderWarningDisabled()) {
        const ok = await ctx.confirm({
          title: `Delete provider “${p.id}”?`,
          message: 'Combo steps, aliases, and routing defaults referencing this provider will be removed automatically.',
          warnLines: warns,
          confirmLabel: 'Delete provider',
          danger: true,
        });
        if (!ok) return;
      }
      try {
        const res = await api.del(`/api/providers/${encodeURIComponent(p.id)}`);
        const r = res?.removed;
        const notes = [];
        if (r?.dropped_steps) notes.push(`${r.dropped_steps} combo step${r.dropped_steps === 1 ? '' : 's'}`);
        if (r?.dropped_combos?.length) notes.push(`${r.dropped_combos.length} empty combo${r.dropped_combos.length === 1 ? '' : 's'}`);
        if (r?.dropped_aliases) notes.push(`${r.dropped_aliases} alias${r.dropped_aliases === 1 ? '' : 'es'}`);
        ctx.toast.success(
          notes.length
            ? `Provider ${p.id} deleted (removed ${notes.join(', ')}).`
            : `Provider ${p.id} deleted.`,
        );
        closeDrawer();
        await reload(true);
      } catch (err) {
        ctx.toast.error('Delete failed', err);
      }
    });

    await loadQuota();
    const accounts = orderedAccounts(Array.isArray(p.accounts) ? p.accounts : []);
    const profileEditor = h('div');
    const accSection = h('section', {},
      h('div', { class: 'provider-accounts-head' },
        h('h3', {}, `Accounts (${accounts.length})`),
        accounts.length > 1
          ? h('p', { class: 'hint provider-accounts-order-hint' },
            'Drag rows to set routing order — the first eligible free account is tried first; a paid account is still deferred until no free one can serve the model. The order shown is the relay’s effective order.')
          : null));
    if (accounts.length) {
      const accTb = h('tbody');
      let draggedAccountId = null;
      const endAccountDrag = () => {
        draggedAccountId = null;
        document.body?.classList.remove('provider-account-dragging');
        accTb.querySelectorAll('.drag-over, .dragging').forEach((row) => {
          row.classList.remove('drag-over');
          row.classList.remove('dragging');
        });
      };
      const reorderAccount = async (movingId, targetId, after = false) => {
        if (!movingId || !targetId || movingId === targetId) return;
        const byId = new Map(accounts.map((account) => [account.id, account]));
        const order = movedAccountOrder(accounts.map((account) => account.id), movingId, targetId, after);
        const pending = order
          .map((id, index) => ({ account: byId.get(id), priority: index }))
          .filter(({ account, priority }) => account && accountPriority(account) !== priority);
        if (!pending.length) return;
        let saved = 0;
        try {
          for (const { account, priority } of pending) {
            await api.put(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(account.id)}`,
              { ...account, priority });
            saved += 1;
          }
          ctx.toast.success(`Account routing order updated for ${p.id}.`);
        } catch (err) {
          ctx.toast.error(saved
            ? `Could not finish reordering accounts (${saved} of ${pending.length} saved)`
            : 'Could not reorder accounts', err);
        }
        await reload(true);
      };
      for (const a of accounts) {
        const s = accountState(a);
        const quota = quotaCache.get(`${p.id}|${a.id}`);
        const quotaChip = quota && quota.windows && quota.windows.length
          ? quotaChipFrom(quota.windows)
          : null;
        const toggleBtn = h('button', {
          class: 'btn btn-sm', type: 'button',
          'aria-label': `${a.enabled === false ? 'Enable' : 'Disable'} account ${a.id ?? ''}`,
        }, a.enabled === false ? 'Enable' : 'Disable');
        toggleBtn.addEventListener('click', () => toggleAccount(p, a, toggleBtn));
        const del = h('button', {
          class: 'icon-btn danger', type: 'button', 'aria-label': `Delete account ${a.id ?? ''}`,
        }, icon('trash'));
        del.addEventListener('click', () => deleteAccount(p, a));

        const grip = h('span', {
          class: 'icon-btn provider-grip', 'aria-hidden': 'true',
          title: 'Drag to reorder',
        }, icon('grip'));
        const profile = h('button', { class: 'btn btn-sm', type: 'button',
          'aria-label': `Edit account profile for ${a.label || a.id}`,
          onclick: () => void editAccountProfile(profileEditor, p, a, profile),
        }, a.owner === '' ? 'Unassigned' : (a.owner ?? 'Match by identity'));
        const tr = h('tr', { class: 'row-draggable', 'data-account-id': a.id ?? '' },
          h('td', { class: 'provider-grip-cell' }, grip),
          h('td', { class: 'mono' }, a.id ?? ''),
          h('td', {}, a.label ?? a.identity ?? ''),
          h('td', {}, profile),
          buildInlineAccountModels(p, a),
          buildInlineAccountPlan(p, a),
          h('td', {}, chip(s.label, s.cls, `state: ${s.key}`), quotaChip),
          buildInlineAccountNumber(p, a, 'priority', 'priority'),
          buildInlineAccountNumber(p, a, 'weight', 'weight'),
          buildInlineAccountBilling(p, a),
          buildInlineAccountCredit(p, a),
          h('td', { class: 'actions' }, toggleBtn, buildInlineAccountPlaceholders(p, a), buildInlineAccountSecret(p, a), del));
        if (accounts.length > 1) {
          tr.draggable = true;
          tr.addEventListener('dragstart', (e) => {
            if (e.target.closest('button, a, input, select, textarea')) { e.preventDefault(); return; }
            draggedAccountId = a.id;
            if (e.dataTransfer) {
              e.dataTransfer.effectAllowed = 'move';
              try { e.dataTransfer.setData('text/plain', String(a.id)); } catch {}
            }
            document.body?.classList.add('provider-account-dragging');
            tr.classList.add('dragging');
          });
          tr.addEventListener('dragend', endAccountDrag);
          tr.addEventListener('dragover', (e) => {
            if (!draggedAccountId || draggedAccountId === a.id) return;
            e.preventDefault();
            if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
            accTb.querySelectorAll('tr.drag-over').forEach((row) => {
              if (row !== tr) row.classList.remove('drag-over');
            });
            tr.classList.add('drag-over');
          });
          tr.addEventListener('dragleave', (e) => {
            if (e.relatedTarget && tr.contains(e.relatedTarget)) return;
            tr.classList.remove('drag-over');
          });
          tr.addEventListener('drop', (e) => {
            e.preventDefault();
            const source = draggedAccountId;
            endAccountDrag();
            if (source) void reorderAccount(source, a.id);
          });
          tr.addEventListener('keydown', (e) => {
            if (!['ArrowUp', 'ArrowDown'].includes(e.key) || e.target !== grip) return;
            e.preventDefault();
            const ids = accounts.map((account) => account.id);
            const from = ids.indexOf(a.id);
            const next = e.key === 'ArrowUp' ? from - 1 : from + 1;
            if (next < 0 || next >= ids.length) return;
            void reorderAccount(a.id, ids[next], e.key === 'ArrowDown');
          });
        }
        accTb.append(tr);
      }
      accSection.append(h('div', { class: 'table-scroll provider-accounts-scroll' },
        h('table', { class: 'tbl' },
          h('thead', {}, h('tr', {},
            h('th', { scope: 'col', class: 'provider-grip-cell' }, h('span', { class: 'sr-only' }, 'Order')),
            h('th', { scope: 'col' }, 'ID'), h('th', { scope: 'col' }, 'Label'),
            h('th', { scope: 'col' }, 'Account profile'),
            h('th', { scope: 'col', title: 'Model access for this account. Allowed patterns are shown green; blocked patterns are shown red. Blocked patterns win.' }, 'Models'),
            h('th', { scope: 'col', title: 'The provider plan this account serves. A plan is a named catalogue tier defined in Model plans below; an account on a plan serves only that plan’s models, and a blocked model still wins.' }, 'Plan'),
            h('th', { scope: 'col' }, 'State'), h('th', { scope: 'col' }, 'Pri'),
            h('th', { scope: 'col' }, 'Weight'),
            h('th', { scope: 'col', title: 'What this account costs. The relay tries free accounts before paid ones for every model several of them can serve; an unlabelled account counts as free.' }, 'Billing'),
            h('th', { scope: 'col', title: 'Known credit in US dollars; a fine-tuning job is only started on an account with more than $15' }, 'Credit'),
            h('th', { scope: 'col' }, ''))),
          accTb)));
    } else {
      accSection.append(emptyState('No accounts.',
        p.auth?.type === 'oauth'
          ? 'Connect an account below to let this provider serve requests.'
          : 'Add an account to give this provider credentials.'));
    }
    accSection.append(profileEditor);
    accSection.append(buildAccountForm(p, () => afterAccountConnected(p.id)));
    body.append(accSection);

    const models = Array.isArray(p.models) ? p.models : [];
    const testModelsBtn = h('button', { class: 'btn btn-sm btn-test-all-models', type: 'button' }, 'Test all models');
    const hideFailedToggle = toggle('Hide failed models', {
      id: `provider-${p.id}-hide-failed`,
      help: 'Automatically hide any model that fails the test from the relay listing.',
    });
    hideFailedToggle.row.classList.add('provider-models-hide-toggle');

    const searchInput = h('input', {
      class: 'input mono provider-models-search',
      type: 'search',
      placeholder: 'Search models…',
      'aria-label': 'Search models for ' + (p.label || p.id),
      autocomplete: 'off',
      spellcheck: 'false',
    });

    const modelMatchCount = h('span', { class: 'hint provider-models-match-count mono' });

    const modelHead = h('div', { class: 'provider-models-head' },
      h('div', { class: 'provider-models-title-wrap' },
        h('h3', {}, `Models (${models.length})`),
        modelMatchCount,
      ),
      models.length ? h('div', { class: 'provider-models-actions' }, searchInput, hideFailedToggle.row, testModelsBtn) : null,
    );
    const modelSection = h('section', {}, modelHead);
    let modelTb = null;
    if (models.length) {
      modelTb = h('tbody');
      let testingProviderModels = false;
      testModelsBtn.addEventListener('click', async () => {
        if (testingProviderModels) {
          testingProviderModels = false;
          testModelsBtn.textContent = 'Stopping…';
          return;
        }

        const ok = await ctx.confirm({
          title: `Test all ${models.length} models for ${p.label || p.id}?`,
          message: `This will send test prompts to ${models.length} models and may consume quota. ${hideFailedToggle.input.checked ? 'Failed models will be automatically hidden.' : ''}`,
          confirmLabel: 'Start testing',
          cancelLabel: 'Cancel',
          danger: false,
        });
        if (!ok) return;

        testingProviderModels = true;
        testModelsBtn.classList.add('btn-danger');

        let tested = 0;
        let passed = 0;
        let failed = 0;
        let hidden = 0;

        for (const m of models) {
          if (!testingProviderModels) break;
          testModelsBtn.textContent = `Stop (${tested + 1}/${models.length} · ${passed} ok · ${failed} fail)`;
          const rowBtn = modelTb.querySelector(`tr[data-model-id="${CSS.escape(m.id)}"] .btn-test`);
          const label = rowBtn?.querySelector('span');
          if (label) label.textContent = 'Testing…';

          let success = false;
          try {
            await api.post('/api/models/test', {
              provider: p.id,
              model: m.id,
              prompt: 'Reply with the single word OK.',
            }, { skipAuthRedirect: true });
            success = true;
            passed += 1;
            if (label) label.textContent = 'OK';
          } catch {
            failed += 1;
            if (label) label.textContent = 'failed';
          }

          if (!success && hideFailedToggle.input.checked && !m.hidden) {
            try {
              await api.post(`/api/providers/${encodeURIComponent(p.id)}/models`, { ...m, hidden: true });
              m.hidden = true;
              hidden += 1;
              const toggleBtn = modelTb.querySelector(`tr[data-model-id="${CSS.escape(m.id)}"] button[aria-label*="model ${m.id}"]`);
              if (toggleBtn) toggleBtn.textContent = 'Show';
              const idCell = modelTb.querySelector(`tr[data-model-id="${CSS.escape(m.id)}"] td:first-child`);
              if (idCell && !idCell.querySelector('.chip')) {
                idCell.append(h('div', {}, chip('hidden')));
              }
            } catch {}
          }

          tested += 1;
        }

        testingProviderModels = false;
        testModelsBtn.classList.remove('btn-danger');
        testModelsBtn.textContent = 'Test all models';

        ctx.toast.success(`Tested ${tested} models for ${p.id}: ${passed} passed, ${failed} failed${hidden ? ` (${hidden} hidden)` : ''}.`);
        if (hidden > 0) await reload(true);
      });

      for (const m of models) {
        const toggleBtn = h('button', {
          class: 'btn btn-sm', type: 'button',
          'aria-label': `${m.hidden ? 'Show' : 'Hide'} model ${m.id}`,
        }, m.hidden ? 'Show' : 'Hide');
        toggleBtn.addEventListener('click', () => toggleModelHidden(p, m, toggleBtn));
        const del = h('button', {
          class: 'icon-btn danger', type: 'button', 'aria-label': `Delete model ${m.id}`,
        }, icon('trash'));
        del.addEventListener('click', () => deleteModel(p, m));
        const test = h('button', {
          class: 'btn btn-sm btn-test', type: 'button',
          'aria-label': `Test model ${m.id}`, title: 'Send one tiny completion through the router',
        }, icon('play'), h('span', {}, 'Test'));
        test.addEventListener('click', () => testModel(p, m, test));

        const editorRow = buildModelEditor(p, m);
        editorRow.hidden = true;
        const edit = h('button', {
          class: 'btn btn-sm', type: 'button',
          'aria-label': `Edit model ${m.id}`, 'aria-expanded': 'false', 'data-model-edit': m.id,
        }, 'Edit');
        edit.addEventListener('click', () => {
          const opening = editorRow.hidden;
          for (const row of modelTb.querySelectorAll('.model-editor-row')) row.hidden = true;
          for (const btn of modelTb.querySelectorAll('[data-model-edit]')) btn.setAttribute('aria-expanded', 'false');
          editorRow.hidden = !opening;
          edit.setAttribute('aria-expanded', opening ? 'true' : 'false');
          if (opening) editorRow.querySelector('input')?.focus();
        });

        modelTb.append(h('tr', { dataset: { modelId: m.id } },
          h('td', {},
            h('span', { class: 'mono model-id' }, m.id, ' ', copyButton(m.id, { className: 'btn btn-sm icon-btn', title: 'Copy model ID' })),
            m.label ? h('div', { class: 'hint' }, m.label) : null,
            m.hidden ? h('div', {}, chip('hidden')) : null),
          h('td', {}, chip(m.source ?? 'synced', 'chip-neutral', 'source')),
          h('td', { class: 'num' }, m.context_length != null ? formatCompact(Number(m.context_length)) : '—'),
          h('td', { class: 'num model-price' }, modelPriceShort(m)),
          h('td', {}, h('span', { class: 'mono' }, m.default_reasoning_level ?? 'inherit')),
          h('td', { class: 'actions' }, test, edit, toggleBtn, del)));
        modelTb.append(editorRow);
      }
      modelSection.append(h('div', { class: 'table-scroll model-table-scroll' },
        h('table', { class: 'tbl model-table' },
          h('thead', {}, h('tr', {},
            h('th', { scope: 'col' }, 'Model'), h('th', { scope: 'col' }, 'Source'),
            h('th', { scope: 'col', class: 'num' }, 'Ctx'),
            h('th', { scope: 'col', class: 'num' }, 'Price / Mtok'),
            h('th', { scope: 'col' }, 'Default level'),
            h('th', { scope: 'col' }, ''))),
          modelTb)));
    } else {
      modelSection.append(emptyState('No models yet.', 'Run “Sync models” or add one manually below.'));
    }

    function filterProviderModels(query) {
      const q = String(query ?? '').trim().toLowerCase();
      let matched = 0;
      for (const m of models) {
        const visible = !q || m.id.toLowerCase().includes(q) || (m.label || '').toLowerCase().includes(q);
        const tr = modelTb ? modelTb.querySelector(`tr[data-model-id="${CSS.escape(m.id)}"]`) : null;
        if (tr) tr.hidden = !visible;
        const editorRow = tr?.nextElementSibling?.classList.contains('model-editor-row') ? tr.nextElementSibling : null;
        if (editorRow && !visible) editorRow.hidden = true;
        if (visible) matched += 1;
      }
      modelMatchCount.textContent = q ? `· ${matched} of ${models.length} matching` : '';
    }
    searchInput.addEventListener('input', () => filterProviderModels(searchInput.value));

    const prices = h('button', { type: 'button', class: 'btn btn-sm' }, 'Refresh reference prices');
    prices.addEventListener('click', async () => {
      prices.disabled = true;
      try {
        const result = await api.post(`/api/providers/${encodeURIComponent(p.id)}/pricing/sync`, {});
        ctx.toast.success(result.message);
        await reload(true);
      } catch (error) {
        ctx.toast.error('Could not refresh prices', error);
      } finally { prices.disabled = false; }
    });
    modelSection.append(prices);
    modelSection.append(buildModelForm(p));
    body.append(modelSection);

    const declaredCapabilities = Array.isArray(p.capabilities) && p.capabilities.length
      ? p.capabilities
      : DEFAULT_CAPABILITIES;
    body.append(buildModelPlansEditor(p));
    body.append(providerDisclosure(p.id, 'Connection details', kv([
      ['base URL', h('span', { class: 'mono' }, p.base_url ?? '—')],
      ['capabilities', h('span', { class: 'mono' }, declaredCapabilities.join(', '))],
      ['auth', authLabel(p.auth)],
      ['key strategy', h('span', { class: 'mono' }, p.key_strategy ?? 'priority')],
      ['cooldown scope', h('span', { class: 'mono' }, p.cooldown_scope ?? 'account')],
      ['KV-token pool', p.kv_pool_tokens == null ? '—' : formatCompact(Number(p.kv_pool_tokens))],
      ['declared context', p.max_context == null ? '—' : formatCompact(Number(p.max_context))],
      ['max concurrent', p.max_concurrent == null ? '—' : String(p.max_concurrent)],
      ['GPU price', p.price_per_second == null ? '—' : `$${Number(p.price_per_second).toFixed(4)} / second`],
      ['Cold-start TTFB timeout', p.cold_start_ttfb_timeout_ms == null ? '—' : `${formatCompact(Number(p.cold_start_ttfb_timeout_ms))} ms`],
      ['note', p.note ?? '—'],
    ])));

    const timeoutContent = h('div', { class: 'stack' });
    const timeoutFields = [
      ['connect_timeout_ms', 'connect'], ['ttfb_timeout_ms', 'TTFB'],
      ['idle_timeout_ms', 'idle'], ['total_timeout_ms', 'total'],
      ['cold_start_ttfb_timeout_ms', 'cold-start TTFB'],
    ];
    for (const [key, label] of timeoutFields) timeoutContent.append(buildInlineNumber(p, key, label, 'Provider timeout in milliseconds.'));
    timeoutContent.append(h('p', { class: 'hint' }, 'Blank values inherit the configured timeout defaults.'));
    const prewarmState = chip(p.prewarm ? 'on' : 'off', 'chip-neutral', 'per-provider prewarm override');
    timeoutContent.append(kv([
      ['prewarm override', h('span', {}, prewarmState, ' ', h('span', { class: 'hint' }, 'Global latency.prewarm also applies server-side.'))],
    ]));
    body.append(
      providerDisclosure(p.id, 'Timeouts', timeoutContent),
      buildKvEditor(p.id, 'Headers', p.headers ?? {}, (next) => updateProviderField(p.id, { headers: next })),
      buildKvEditor(p.id, 'Route overrides', p.route_overrides ?? {}, (next) => updateProviderField(p.id, { route_overrides: next })),
    );
  }

  function modelPricing(model) {
    const pricing = model.pricing ?? {};
    const input = pricing.input_per_mtok ?? model.input_price_per_mtok;
    const output = pricing.output_per_mtok ?? model.output_price_per_mtok;
    if (input == null && output == null) return null;
    const rate = (value) => value == null ? '—' : formatCompact(Number(value));
    return `$${rate(input)} / $${rate(output)} / 1M in/out`;
  }

  function modelPriceShort(model) {
    const pricing = model.pricing ?? {};
    const input = pricing.input_per_mtok ?? model.input_price_per_mtok;
    const output = pricing.output_per_mtok ?? model.output_price_per_mtok;
    if (input == null && output == null) return h('span', { class: 'hint' }, '—');
    const rate = (value) => value == null ? '—' : '$' + formatCompact(Number(value));
    return h('span', { title: modelPricing(model) ?? '' }, rate(input) + ' / ' + rate(output));
  }

  function buildModelEditor(p, m) {
    const tr = h('tr', { class: 'model-editor-row' });
    const td = h('td', { colspan: '6' });
    tr.append(td);

    const labelInput = h('input', { class: 'input', value: m.label ?? '', placeholder: m.id });
    const contextInput = h('input', {
      class: 'input', type: 'number', min: '0', step: '1',
      value: m.context_length ?? '', placeholder: 'inherit / unknown',
    });
    const outputInput = h('input', {
      class: 'input', type: 'number', min: '0', step: '1',
      value: m.max_output_tokens ?? '', placeholder: 'provider default',
    });
    const pricingModel = h('input', { class: 'input mono', value: m.pricing_model ?? '', placeholder: 'Use model ID' });
    const oldInputPrice = m.pricing?.input_per_mtok ?? m.input_price_per_mtok ?? null;
    const oldOutputPrice = m.pricing?.output_per_mtok ?? m.output_price_per_mtok ?? null;
    const inputPrice = h('input', {
      class: 'input', type: 'number', min: '0', step: 'any',
      value: oldInputPrice ?? '', placeholder: 'unknown',
    });
    const outputPrice = h('input', {
      class: 'input', type: 'number', min: '0', step: 'any',
      value: oldOutputPrice ?? '', placeholder: 'unknown',
    });

    const levels = providerLevels(p, m);
    const chosenLevels = new Set(declaredLevels(m));
    const levelRow = h('div', { class: 'model-chip-row' });
    for (const level of levels) {
      const btn = h('button', {
        class: 'chip model-editor-chip' + (chosenLevels.has(level) ? ' active' : ''),
        type: 'button', 'aria-pressed': chosenLevels.has(level) ? 'true' : 'false',
      }, String(level));
      btn.addEventListener('click', () => {
        if (chosenLevels.has(level)) chosenLevels.delete(level); else chosenLevels.add(level);
        const on = chosenLevels.has(level);
        btn.classList.toggle('active', on);
        btn.setAttribute('aria-pressed', on ? 'true' : 'false');
      });
      levelRow.append(btn);
    }

    const defaultSel = h('select', { class: 'input' }, h('option', { value: '' }, 'Inherit global'));
    for (const level of levels) defaultSel.append(h('option', { value: String(level) }, String(level)));
    const currentDefault = m.default_reasoning_level == null ? '' : String(m.default_reasoning_level);
    if (currentDefault && !levels.some((level) => String(level) === currentDefault)) {
      defaultSel.append(h('option', { value: currentDefault }, currentDefault + ' (current)'));
    }
    defaultSel.value = currentDefault;

    const chosenModalities = new Set(Array.isArray(m.input_modalities) ? m.input_modalities.map(String) : []);
    const modalityRow = h('div', { class: 'model-chip-row' });
    for (const modality of INPUT_MODALITIES) {
      const btn = h('button', {
        class: 'chip model-editor-chip' + (chosenModalities.has(modality) ? ' active' : ''),
        type: 'button', 'aria-pressed': chosenModalities.has(modality) ? 'true' : 'false',
      }, modality);
      btn.addEventListener('click', () => {
        if (chosenModalities.has(modality)) chosenModalities.delete(modality); else chosenModalities.add(modality);
        const on = chosenModalities.has(modality);
        btn.classList.toggle('active', on);
        btn.setAttribute('aria-pressed', on ? 'true' : 'false');
      });
      modalityRow.append(btn);
    }

    const overrides = buildRequestOverridesEditor(m.request_overrides, { modelId: m.id });

    const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save model');
    const cancel = h('button', { class: 'btn', type: 'button' }, 'Cancel');
    cancel.addEventListener('click', () => {
      tr.hidden = true;
      tr.previousElementSibling?.querySelector('[data-model-edit]')?.setAttribute('aria-expanded', 'false');
    });

    function readNumber(input, label, { integer = false, max = null } = {}) {
      const raw = input.value.trim();
      if (!raw) return { ok: true, value: null };
      const value = Number(raw);
      const invalid = !Number.isFinite(value) || value < 0 || (integer && !Number.isInteger(value))
        || (max != null && value > max);
      if (invalid) {
        ctx.toast.warning(label + ' must be ' + (integer ? 'a whole number' : 'a number') + ' of 0 or more.');
        input.focus();
        return { ok: false, value: null };
      }
      return { ok: true, value };
    }

    function put(target, key, value) {
      if (value === null || value === undefined) delete target[key];
      else target[key] = value;
    }

    save.addEventListener('click', async () => {
      if (save.disabled) return;
      const context = readNumber(contextInput, 'Context length', { integer: true, max: 4294967295 });
      if (!context.ok) return;
      const maxOutput = readNumber(outputInput, 'Maximum output tokens', { integer: true, max: 4294967295 });
      if (!maxOutput.ok) return;
      const inPrice = readNumber(inputPrice, 'Input price');
      if (!inPrice.ok) return;
      const outPrice = readNumber(outputPrice, 'Output price');
      if (!outPrice.ok) return;
      const parsedOverrides = overrides.read();
      if (!parsedOverrides.ok) return;

      const next = { ...m, pricing_model: pricingModel.value.trim() || null };
      const label = labelInput.value.trim();
      if (label) next.label = label; else delete next.label;
      put(next, 'context_length', context.value);
      put(next, 'max_output_tokens', maxOutput.value);
      put(next, 'default_reasoning_level', defaultSel.value || null);

      const orderedLevels = levels.filter((level) => chosenLevels.has(level));
      if (orderedLevels.length) next.reasoning_levels = orderedLevels; else delete next.reasoning_levels;
      const orderedModalities = INPUT_MODALITIES.filter((modality) => chosenModalities.has(modality));
      if (orderedModalities.length) next.input_modalities = orderedModalities; else delete next.input_modalities;
      if (parsedOverrides.value) next.request_overrides = parsedOverrides.value;
      else delete next.request_overrides;

      const samePrice = (input, old) => {
        const typed = input.value.trim() === '' ? null : Number(input.value);
        const previous = old == null ? null : Number(old);
        return typed === previous;
      };
      if (!samePrice(inputPrice, oldInputPrice) || !samePrice(outputPrice, oldOutputPrice)) {
        put(next, 'input_price_per_mtok', inPrice.value);
        put(next, 'output_price_per_mtok', outPrice.value);
        next.pricing = {
          ...(m.pricing ?? {}),
          input_per_mtok: inPrice.value,
          output_per_mtok: outPrice.value,
          source: 'manual',
        };
        if (inPrice.value === null && outPrice.value === null) delete next.pricing;
      }

      save.disabled = true;
      const before = save.textContent;
      save.textContent = 'Saving…';
      try {
        await api.post('/api/providers/' + encodeURIComponent(p.id) + '/models', next);
        ctx.toast.success('Saved ' + m.id + '.');
        await reload(true);
      } catch (err) {
        ctx.toast.error(err?.message ?? String(err));
        save.disabled = false;
        save.textContent = before;
      }
    });

    td.append(h('div', { class: 'model-editor' },
      h('div', { class: 'model-editor-title' },
        h('strong', {}, 'Edit model'),
        h('span', { class: 'mono' }, m.id)),
      h('div', { class: 'model-field-grid' },
        field('Display label', labelInput, { hint: 'Falls back to the model id.' }),
        field('Default reasoning level', defaultSel, { hint: 'Requests without a level suffix use this.' }),
        field('Context length', contextInput, { hint: 'Tokens. Blank inherits discovery metadata.' }),
        field('Maximum output tokens', outputInput, { hint: 'Blank means the provider default.' }),
        field('Reference pricing model (optional)', pricingModel),
        field('Input price / Mtok', inputPrice, { hint: 'USD per million input tokens.' }),
        field('Output price / Mtok', outputPrice, { hint: 'USD per million output tokens.' })),
      h('div', { class: 'model-editor-group' },
        h('span', { class: 'model-editor-label' }, 'Reasoning levels'),
        levelRow,
        h('p', { class: 'hint' }, 'None selected means automatic: derive from the model catalogue and dialect.')),
      h('div', { class: 'model-editor-group' },
        h('span', { class: 'model-editor-label' }, 'Input modalities'),
        modalityRow,
        h('p', { class: 'hint' }, 'None selected means automatic. Empty is normal.')),
      h('div', { class: 'model-editor-group' }, overrides.details),
      h('div', { class: 'model-editor-actions' }, cancel, save)));
    return tr;
  }

  async function testModel(p, m, button) {
    if (button.disabled) return;
    const label = button.querySelector('span');
    button.disabled = true;
    if (label) label.textContent = 'Testing…';
    const started = performance.now();
    try {
      const result = await api.post('/api/models/test', {
        provider: p.id,
        model: m.id,
        prompt: 'Reply with the single word OK.',
      }, { skipAuthRedirect: true });
      const elapsed = Math.round(performance.now() - started);
      const answer = typeof result?.response === 'string' ? result.response.trim() : '';
      if (label) label.textContent = 'OK';
      button.title = answer
        ? `Answered in ${elapsed} ms: ${answer.slice(0, 200)}`
        : `Answered with no text in ${elapsed} ms`;
      ctx.toast.success(answer
        ? `${p.id} / ${m.id} answered: “${answer.slice(0, 120)}”`
        : `${p.id} / ${m.id} answered with no text.`);
    } catch (err) {
      if (label) label.textContent = 'failed';
      button.title = err?.message ?? 'the model did not answer';
      ctx.toast.error(`${p.id} / ${m.id} did not answer: ${err?.message ?? 'the request failed'}`);
    } finally {
      button.disabled = false;
    }
  }

  async function updateProviderField(id, patch, errorTitle = 'Could not update the provider') {
    try {
      await api.put(`/api/providers/${encodeURIComponent(id)}`, patch);
    } catch (err) {
      ctx.toast.error(errorTitle, err);
      return false;
    }
    await reload(true);
    return true;
  }

  function buildInlineAccountSecret(p, account) {
    const edit = h('button', {
      class: 'icon-btn', type: 'button',
      'aria-label': `Replace the API key for account ${account.id}`,
      title: 'Replace API key',
    }, icon('key'));

    edit.addEventListener('click', () => {
      const row = edit.closest('tr');
      if (!row) return;
      row.nextElementSibling?.classList.contains('inline-editor') && row.nextElementSibling.remove();

      const input = h('input', {
        class: 'input mono', type: 'password', autocomplete: 'new-password',
        placeholder: 'new API key', 'aria-label': 'New API key', style: 'width:220px',
      });
      const save = h('button', { class: 'btn btn-sm btn-primary', type: 'button' }, 'Save');
      const cancel = h('button', { class: 'btn btn-sm', type: 'button' }, 'Cancel');
      const editorRow = h('tr', { class: 'inline-editor' },
        h('td', { colspan: '12' },
          h('div', { style: 'display:flex;gap:6px;align-items:center;flex-wrap:wrap;' },
            h('span', { class: 'hint' }, `New key for ${account.label ?? account.id}:`),
            input, save, cancel)));
      row.after(editorRow);
      input.focus();
      const close = () => editorRow.remove();
      cancel.addEventListener('click', close);
      input.addEventListener('keydown', (e) => {
        if (e.key === 'Escape') close();
        if (e.key === 'Enter') save.click();
      });
      save.addEventListener('click', async () => {
        const key = input.value.trim();
        if (!key) {
          ctx.toast.warning('Enter the new API key.');
          return;
        }
        save.disabled = true;
        save.textContent = 'Saving…';
        try {
          await api.put(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(account.id)}`,
            { ...account, secret: key });
          input.value = '';
          ctx.toast.success('Key replaced.');
          await reload(true);
        } catch (err) {
          save.disabled = false;
          save.textContent = 'Save';
          ctx.toast.error('Could not replace the key', err);
        }
      });
    });
    return edit;
  }

  function buildInlineAccountPlaceholders(p, account) {
    const required = placeholderNamesIn(p.base_url);
    const existing = account.placeholders && typeof account.placeholders === 'object'
      ? Object.entries(account.placeholders).filter(([name, value]) => typeof name === 'string' && typeof value === 'string')
      : [];
    if (required.length === 0 && existing.length === 0) return null;

    const label = account.label || account.id;
    const button = h('button', {
      class: 'icon-btn', type: 'button',
      'aria-label': `Edit URL placeholders for account ${account.id}`,
      title: required.length
        ? `URL placeholders (this endpoint needs ${required.map((n) => `{${n}}`).join(', ')})`
        : 'URL placeholders',
    }, icon('link'));

    button.addEventListener('click', () => {
      const row = button.closest('tr');
      if (!row) return;
      row.nextElementSibling?.classList.contains('inline-editor') && row.nextElementSibling.remove();

      const rows = h('div', { style: 'display:flex;flex-direction:column;gap:6px;' });
      const missing = h('p', { class: 'hint', style: 'color:var(--amber,#c98a2b);display:none' });
      const problem = h('p', { class: 'hint', style: 'color:var(--danger,#c0392b);display:none' });

      const addRow = (name = '', value = '') => {
        const nameInput = h('input', {
          class: 'input mono', type: 'text', value: name, placeholder: 'account_id',
          'aria-label': 'Placeholder name', style: 'width:160px',
        });
        const valueInput = h('input', {
          class: 'input mono', type: 'text', value: value, placeholder: 'value used in the URL',
          'aria-label': `Value for {${name || 'the placeholder'}}`, style: 'width:240px',
        });
        const remove = h('button', {
          class: 'icon-btn danger', type: 'button', 'aria-label': 'Remove this placeholder',
          title: 'Remove',
        }, icon('trash'));
        const entry = h('div', { style: 'display:flex;gap:6px;align-items:center;flex-wrap:wrap;' },
          nameInput, h('span', { class: 'hint' }, '='), valueInput, remove);
        remove.addEventListener('click', () => { entry.remove(); refreshMissing(); });
        nameInput.addEventListener('input', refreshMissing);
        valueInput.addEventListener('input', refreshMissing);
        rows.append(entry);
        return nameInput;
      };

      const refreshMissing = () => {
        const names = new Set();
        for (const entry of rows.children) {
          const [nameInput, valueInput] = entry.querySelectorAll('input');
          if (!nameInput || !valueInput) continue;
          const name = nameInput.value.trim();
          if (name && PLACEHOLDER_VALUE.test(valueInput.value.trim())) names.add(name);
        }
        const absent = required.filter((n) => !names.has(n));
        if (absent.length === 0) { missing.style.display = 'none'; missing.textContent = ''; return; }
        missing.style.display = '';
        missing.textContent = `Still missing: ${absent.map((n) => `{${n}}`).join(', ')}. The endpoint answers 502 until ${absent.length === 1 ? 'it has a value' : 'they have values'}.`;
      };

      for (const [name, value] of existing) addRow(name, value);
      if (existing.length === 0) addRow(required[0] ?? '', '');
      refreshMissing();

      const add = h('button', { class: 'btn btn-sm', type: 'button' }, icon('plus'), 'Add placeholder');
      add.addEventListener('click', () => addRow().focus());
      const save = h('button', { class: 'btn btn-sm btn-primary', type: 'button' }, 'Save');
      const cancel = h('button', { class: 'btn btn-sm', type: 'button' }, 'Cancel');

      const editorRow = h('tr', { class: 'inline-editor' },
        h('td', { colspan: '12' },
          h('div', { style: 'display:flex;flex-direction:column;gap:8px;' },
            h('p', { class: 'hint' },
              `Placeholders for ${label}. A base URL may name a value this account owns, such as `,
              h('span', { class: 'mono' }, '{account_id}'), '; the value is spliced into the URL, so only letters, digits, ',
              h('span', { class: 'mono' }, '- . _ ~'), ' are accepted.'),
            rows, missing, problem,
            h('div', { style: 'display:flex;gap:6px;align-items:center;flex-wrap:wrap;' },
              add, h('span', { class: 'spacer' }), save, cancel))));

      row.after(editorRow);
      const close = () => editorRow.remove();
      cancel.addEventListener('click', close);
      editorRow.addEventListener('keydown', (e) => { if (e.key === 'Escape') close(); });

      save.addEventListener('click', async () => {
        const next = {};
        const problems = [];
        for (const entry of rows.children) {
          const [nameInput, valueInput] = entry.querySelectorAll('input');
          if (!nameInput || !valueInput) continue;
          const name = nameInput.value.trim();
          const value = valueInput.value.trim();
          if (!name && !value) continue;
          if (!PLACEHOLDER_NAME.test(name)) {
            problems.push(`"${name}" is not a usable name: start with a letter or underscore, then letters, digits or underscores, at most 64.`);
            continue;
          }
          if (Object.hasOwn(next, name)) {
            problems.push(`{${name}} is listed twice.`);
            continue;
          }
          if (!PLACEHOLDER_VALUE.test(value)) {
            problems.push(`{${name}} needs a value made of letters, digits, '-', '.', '_' or '~'.`);
            continue;
          }
          next[name] = value;
        }
        if (problems.length) {
          problem.style.display = '';
          problem.textContent = problems.join(' ');
          return;
        }
        save.disabled = true;
        save.textContent = 'Saving…';
        try {
          await api.put(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(account.id)}`,
            { ...account, placeholders: next });
          const absent = required.filter((n) => !Object.hasOwn(next, n));
          if (absent.length) {
            ctx.toast.warning(`Placeholders saved, but ${absent.map((n) => `{${n}}`).join(', ')} ${absent.length === 1 ? 'is' : 'are'} still missing.`);
          } else {
            ctx.toast.success(Object.keys(next).length ? 'Placeholders saved.' : 'Placeholders cleared.');
          }
          await reload(true);
        } catch (err) {
          save.disabled = false;
          save.textContent = 'Save';
          ctx.toast.error('Could not save the placeholders', err);
        }
      });
    });
    return button;
  }

  function buildInlineEditorCell({
    slot,
    tag = 'td',
    cellClass,
    initialDraft,
    renderView,
    buildEditor,
    onSave,
    errorTitle,
  }) {
    const cell = h(tag, { class: cellClass });

    function showView() {
      cell.replaceChildren(...renderView(openEditor));
    }

    function openEditor() {
      renderEditor(inlineDrafts.has(slot) ? inlineDrafts.get(slot) : initialDraft());
    }

    function renderEditor(initial) {
      const save = h('button', { class: 'btn btn-sm btn-primary', type: 'button' }, 'Save');
      const cancel = h('button', { class: 'btn btn-sm', type: 'button' }, 'Cancel');
      const restore = () => { inlineDrafts.delete(slot); showView(); };
      const extraDisable = [];

      const persist = async (override) => {
        const result = await onSave(controls, override);
        if (result === false) return;
        save.disabled = true;
        for (const btn of extraDisable) btn.disabled = true;
        save.textContent = 'Saving…';
        try {
          await result.run();
          inlineDrafts.delete(slot);
          if (result.toast) ctx.toast.success(result.toast);
          await reload(true);
        } catch (err) {
          save.disabled = false;
          for (const btn of extraDisable) btn.disabled = false;
          save.textContent = 'Save';
          ctx.toast.error(errorTitle, err);
        }
      };

      const controls = buildEditor(initial, {
        save,
        cancel,
        restore,
        persist,
        setDraft: (value) => inlineDrafts.set(slot, value),
        registerAction: (btn) => extraDisable.push(btn),
      });

      save.addEventListener('click', () => { void persist(); });
      cancel.addEventListener('click', restore);
      for (const input of controls.keyInputs ?? []) {
        input.addEventListener('keydown', (e) => {
          if (e.key === 'Enter') { e.preventDefault(); void persist(); }
          if (e.key === 'Escape') { e.preventDefault(); restore(); }
        });
      }
      cell.replaceChildren(...controls.nodes);
      controls.focus?.();
    }

    if (inlineDrafts.has(slot)) renderEditor(inlineDrafts.get(slot));
    else showView();
    return cell;
  }

  function buildInlineAccountNumber(p, account, key, label) {
    const value = account[key];
    const allowNegative = key === 'priority';
    return buildInlineEditorCell({
      slot: `account:${p.id}:${account.id}:${key}`,
      cellClass: 'num',
      initialDraft: () => value ?? '',
      errorTitle: `Could not update account ${label}`,
      renderView: (open) => {
        const edit = h('button', {
          class: 'icon-btn', type: 'button', 'aria-label': `Edit ${label}`, title: `Edit ${label}`,
          onclick: open,
        }, icon('pencil'));
        return [h('span', { class: 'mono' }, value ?? '—'), edit];
      },
      buildEditor: (initial, { save, cancel, setDraft }) => {
        const input = h('input', {
          class: 'input', type: 'number', min: allowNegative ? '-2147483648' : '0', step: '1',
          value: initial, 'aria-label': label,
        });
        input.addEventListener('input', () => setDraft(input.value));
        input.addEventListener('blur', () => setDraft(input.value));
        return {
          input,
          keyInputs: [input],
          nodes: [h('div', { style: 'display:flex;gap:4px;align-items:center;min-width:140px;' }, input, save, cancel)],
        };
      },
      onSave: ({ input }) => {
        if (!input.value.trim()) {
          ctx.toast.warning(`Enter a value for ${label}.`);
          return false;
        }
        const number = Number(input.value);
        if (!Number.isSafeInteger(number) || (!allowNegative && number < 0) || (allowNegative && number < -2147483648) || number > (allowNegative ? 2147483647 : 4294967295)) {
          ctx.toast.warning(`${label} must be a whole number in the supported range.`);
          return false;
        }
        return {
          run: () => api.put(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(account.id)}`,
            { ...account, [key]: number }),
        };
      },
    });
  }

  function buildInlineAccountCredit(p, account) {
    const value = account.credit_usd;
    const show = (usd) => (usd == null ? '—' : `$${Number(usd).toFixed(2)}`);
    return buildInlineEditorCell({
      slot: `account:${p.id}:${account.id}:credit_usd`,
      cellClass: 'num',
      initialDraft: () => (value == null ? '' : String(value)),
      errorTitle: 'Could not update the declared credit',
      renderView: (open) => {
        const edit = h('button', {
          class: 'icon-btn', type: 'button', 'aria-label': 'Edit declared credit in US dollars',
          title: 'Declared credit in US dollars', onclick: open,
        }, icon('pencil'));
        return [
          h('span', {
            class: 'mono',
            title: value == null
              ? 'No declared credit. Fine-tuning needs more than $15 of known credit.'
              : 'The balance the operator declared for this account.',
          }, show(value)),
          edit,
        ];
      },
      buildEditor: (initial, { save, cancel, persist, setDraft, registerAction }) => {
        const input = h('input', {
          class: 'input', type: 'number', min: '0', step: '0.01', value: initial,
          'aria-label': 'Declared credit in US dollars', style: 'width:110px',
        });
        input.addEventListener('input', () => setDraft(input.value));
        const clear = h('button', { class: 'btn btn-sm', type: 'button', onclick: () => { void persist(null); } }, 'Clear');
        registerAction(clear);
        return {
          input,
          keyInputs: [input],
          nodes: [h('div', { style: 'display:flex;gap:4px;align-items:center;flex-wrap:wrap;min-width:200px;' }, input, save, clear, cancel)],
        };
      },
      onSave: ({ input }, override) => {
        let next = override;
        if (override === undefined) {
          const raw = input.value.trim();
          if (!raw) {
            ctx.toast.warning('Enter a dollar amount, or use Clear to forget the declaration.');
            return false;
          }
          const number = Number(raw);
          if (!Number.isFinite(number) || number < 0) {
            ctx.toast.warning('The declared credit must be a dollar amount, 0 or more.');
            return false;
          }
          next = Math.round(number * 100) / 100;
        }
        return {
          run: () => api.put(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(account.id)}`,
            { ...account, credit_usd: next }),
          toast: next == null
            ? 'Declared credit cleared; the account reports no known balance.'
            : `Declared credit set to $${next.toFixed(2)}.`,
        };
      },
    });
  }

  function providerModelPlans(p) {
    const raw = Array.isArray(p?.model_plans) ? p.model_plans : [];
    const out = [];
    for (const plan of raw) {
      if (!plan || typeof plan !== 'object') continue;
      const id = typeof plan.id === 'string' ? plan.id.trim() : '';
      if (!id || out.some((entry) => entry.id === id)) continue;
      out.push({
        id,
        label: typeof plan.label === 'string' && plan.label.trim() ? plan.label.trim() : null,
        models: Array.isArray(plan.models) ? plan.models.map(String) : [],
      });
    }
    return out;
  }

  function buildInlineAccountModels(p, account) {
    const allowed = Array.isArray(account.models_allow) ? account.models_allow.map(String) : [];
    const blocked = Array.isArray(account.models_deny) ? account.models_deny.map(String) : [];
    return buildInlineEditorCell({
      slot: `account:${p.id}:${account.id}:models`,
      cellClass: 'model-access-cell',
      initialDraft: () => ({ allowed: allowed.join(', '), blocked: blocked.join(', ') }),
      errorTitle: 'Could not save the account model access',
      renderView: (open) => {
        const edit = h('button', {
          class: 'icon-btn', type: 'button',
          'aria-label': `Edit model access for account ${account.id ?? ''}`,
          title: 'Model access for this account', onclick: open,
        }, icon('pencil'));
        return [h('div', { class: 'model-access-view' },
          ...(allowed.length || blocked.length
            ? [
                ...allowed.map((pattern) => chip(`+${pattern}`, 'chip-green', `allowed: ${pattern}`)),
                ...blocked.map((pattern) => chip(`-${pattern}`, 'chip-red', `blocked: ${pattern}`)),
              ]
            : [h('span', { class: 'hint' }, 'all models')]),
          edit)];
      },
      buildEditor: (initial, { save, cancel, setDraft }) => {
        const allowedInput = h('input', {
          class: 'input mono', type: 'text', value: initial?.allowed ?? '', placeholder: 'claude-*, gpt-5',
          'aria-label': `Allowed models for account ${account.id ?? ''}`, style: 'min-width:150px',
        });
        const blockedInput = h('input', {
          class: 'input mono', type: 'text', value: initial?.blocked ?? '', placeholder: 'claude-opus-4-7',
          'aria-label': `Blocked models for account ${account.id ?? ''}`, style: 'min-width:150px',
        });
        const remember = () => setDraft({ allowed: allowedInput.value, blocked: blockedInput.value });
        allowedInput.addEventListener('input', remember);
        blockedInput.addEventListener('input', remember);
        return {
          allowedInput,
          blockedInput,
          keyInputs: [allowedInput, blockedInput],
          focus: () => { allowedInput.focus(); allowedInput.select(); },
          nodes: [h('div', { class: 'model-access-edit' }, allowedInput, blockedInput, save, cancel)],
        };
      },
      onSave: ({ allowedInput, blockedInput }) => {
        const nextAllowed = parseTagList(allowedInput.value);
        const nextBlocked = parseTagList(blockedInput.value);
        return {
          run: () => api.put(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(account.id)}`,
            { ...account, models_allow: nextAllowed, models_deny: nextBlocked }),
          toast: nextAllowed.length || nextBlocked.length ? 'Model access saved.' : 'Model access cleared.',
        };
      },
    });
  }

  function buildInlineAccountPlan(p, account) {
    const plan = typeof account.model_plan === 'string' ? account.model_plan.trim() : '';
    const plans = providerModelPlans(p);
    const cell = h('td', { class: 'plan-cell' });

    if (!plans.length && !plan) {
      const defineBtn = h('button', {
        class: 'btn btn-sm btn-ghost',
        type: 'button',
        title: `Define plans for ${p.id}`,
      }, '+ Plans');
      defineBtn.addEventListener('click', () => {
        const key = `${p.id}/Plans`;
        openSections.add(key);
        const target = mount.querySelector(`details[data-disclosure="${CSS.escape(key)}"]`);
        if (target) {
          target.open = true;
          target.scrollIntoView({ block: 'nearest' });
          target.querySelector('button, input')?.focus();
        }
      });
      cell.replaceChildren(h('div', { class: 'plan-view' }, defineBtn));
      return cell;
    }

    const options = [h('option', { value: '' }, 'No plan (all models)')];
    for (const entry of plans) {
      options.push(h('option', { value: entry.id },
        entry.label ? `${entry.label} (${entry.id})` : entry.id));
    }
    if (plan && !plans.some((entry) => entry.id === plan)) {
      options.push(h('option', { value: plan }, plan));
    }
    const planSel = h('select', {
      class: 'input plan-select',
      'aria-label': `Model plan for account ${account.id ?? ''}`,
      title: 'Select model plan (saves immediately)',
    }, ...options);
    planSel.value = plan;
    planSel.addEventListener('change', async () => {
      const previous = plan;
      const next = planSel.value || null;
      planSel.disabled = true;
      try {
        await api.put(
          `/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(account.id)}`,
          { ...account, model_plan: next },
        );
        ctx.toast.success(next ? `Model plan set to ${next}.` : 'Model plan cleared.');
        await reload(true);
      } catch (err) {
        planSel.value = previous;
        planSel.disabled = false;
        ctx.toast.error('Could not save the account model plan', err);
      }
    });
    cell.replaceChildren(h('div', { class: 'plan-view' }, planSel));
    return cell;
  }

  function buildInlineAccountBilling(p, account) {
    const plan = typeof account.billing_plan === 'string' ? account.billing_plan : '';
    const perModel = (account.model_billing && typeof account.model_billing === 'object')
      ? Object.entries(account.model_billing).map(([pattern, value]) => [pattern, String(value)])
      : [];
    return buildInlineEditorCell({
      slot: `account:${p.id}:${account.id}:billing`,
      cellClass: 'billing-cell',
      initialDraft: () => ({
        plan,
        perModel: perModel.map(([pattern, value]) => `${pattern}=${value}`).join(', '),
      }),
      errorTitle: 'Could not save the account billing plan',
      renderView: (open) => {
        const edit = h('button', {
          class: 'icon-btn', type: 'button',
          'aria-label': `Edit billing plan for account ${account.id ?? ''}`,
          title: 'Billing plan for this account', onclick: open,
        }, icon('pencil'));
        const chips = perModel.map(([pattern, value]) =>
          chip(`${pattern} ${value}`, value === 'paid' ? 'chip-amber' : 'chip-green',
            `${pattern} is ${value}`));
        if (plan) {
          chips.unshift(chip(plan, plan === 'paid' ? 'chip-amber' : 'chip-green', `plan: ${plan}`));
        }
        return [h('div', { class: 'billing-view' },
          ...(chips.length ? chips : [h('span', { class: 'hint' }, 'free (unlabelled)')]),
          edit)];
      },
      buildEditor: (initial, { save, cancel, setDraft }) => {
        const planSel = h('select', {
          class: 'input',
          'aria-label': `Billing plan for account ${account.id ?? ''}`,
        },
          h('option', { value: '' }, 'free (unlabelled)'),
          h('option', { value: 'free' }, 'free'),
          h('option', { value: 'paid' }, 'paid'));
        planSel.value = ['free', 'paid'].includes(initial?.plan) ? initial.plan : '';
        const perModelInput = h('input', {
          class: 'input mono', type: 'text', value: initial?.perModel ?? '',
          placeholder: 'claude-*=free, o3=paid',
          'aria-label': `Per-model billing for account ${account.id ?? ''}`, style: 'min-width:150px',
        });
        const remember = () => setDraft({ plan: planSel.value, perModel: perModelInput.value });
        planSel.addEventListener('input', remember);
        perModelInput.addEventListener('input', remember);
        return {
          planSel,
          perModelInput,
          keyInputs: [perModelInput],
          focus: () => planSel.focus(),
          nodes: [h('div', { class: 'billing-edit' }, planSel, perModelInput, save, cancel)],
        };
      },
      onSave: ({ planSel, perModelInput }) => {
        const nextPerModel = {};
        let invalid = null;
        for (const part of parseTagList(perModelInput.value)) {
          const eq = part.indexOf('=');
          if (eq <= 0) { invalid = part; break; }
          const pattern = part.slice(0, eq).trim();
          const value = part.slice(eq + 1).trim().toLowerCase();
          if (!pattern || (value !== 'free' && value !== 'paid')) { invalid = part; break; }
          nextPerModel[pattern] = value;
        }
        if (invalid) {
          ctx.toast.error(`“${invalid}” is not a model=billing pair`,
            new Error('Use model=billing pairs like claude-*=free or o3=paid.'));
          return false;
        }
        return {
          run: () => api.put(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(account.id)}`,
            { ...account, billing_plan: planSel.value || null, model_billing: nextPerModel }),
          toast: 'Billing plan saved.',
        };
      },
    });
  }

  function buildInlineNumber(p, key, label, hint) {
    const value = p[key];
    return buildInlineEditorCell({
      slot: `provider:${p.id}:${key}`,
      tag: 'div',
      cellClass: 'field',
      initialDraft: () => value ?? '',
      errorTitle: 'Could not update the provider',
      renderView: (open) => {
        const edit = h('button', {
          class: 'btn btn-sm', type: 'button', 'aria-label': `Edit ${label} timeout`, onclick: open,
        }, 'Edit');
        return [
          h('div', { class: 'label-line' }, h('span', {}, label), edit),
          h('span', { class: 'mono' }, value == null ? '—' : `${value} ms`),
          hint ? h('p', { class: 'hint' }, hint) : null,
        ];
      },
      buildEditor: (initial, { save, cancel, setDraft }) => {
        const input = h('input', {
          class: 'input', type: 'number', min: '0', step: '1', value: initial,
          'aria-label': `${label} timeout in milliseconds`,
        });
        input.addEventListener('input', () => setDraft(input.value));
        input.addEventListener('blur', () => setDraft(input.value));
        return {
          input,
          keyInputs: [input],
          nodes: [
            h('div', { class: 'label-line' }, h('span', {}, label)),
            h('div', { style: 'display:flex;gap:6px;align-items:center;' }, input, save, cancel),
            hint ? h('p', { class: 'hint' }, hint) : null,
          ],
        };
      },
      onSave: ({ input }) => {
        if (!input.value.trim()) {
          ctx.toast.warning('Enter a timeout value in milliseconds.');
          return false;
        }
        const number = Number(input.value);
        if (!Number.isSafeInteger(number) || number < 0) {
          ctx.toast.warning('Timeout must be a non-negative whole number in the supported range.');
          return false;
        }
        return {
          run: () => api.put(`/api/providers/${encodeURIComponent(p.id)}`, { [key]: number }),
        };
      },
    });
  }

  function authLabel(auth) {
    if (!auth) return 'bearer (default)';
    if (typeof auth === 'string') return auth;
    const type = auth.type ?? 'bearer';
    const extra = auth.header ?? auth.name ?? auth.param ?? auth.platform ?? '';
    return extra ? `${type} (${extra})` : type;
  }

  function planFields(provider, onChange = () => {}) {
    const entries = providerModelPlans(provider).map((plan) => ({ ...plan, models: [...plan.models] }));
    const catalogue = (provider?.models ?? []).map((model) => ({ value: model.id, label: model.label || model.id }));
    const list = h('div', { class: 'stack' });
    const add = h('button', { class: 'btn btn-sm', type: 'button' }, 'Add plan');
    add.addEventListener('click', () => {
      entries.push({ id: '', label: '', models: [] });
      draw();
      onChange();
    });
    function draw() {
      list.replaceChildren(...entries.map((entry, index) => {
        const id = h('input', { class: 'input mono', value: entry.id, 'aria-label': `Model plan id ${index + 1}` });
        const label = h('input', { class: 'input', value: entry.label ?? '', 'aria-label': `Model plan label ${index + 1}` });
        const selected = h('div');
        const picker = createSearchSelect({
          ariaLabel: `Model for plan ${index + 1}`,
          placeholder: catalogue.length ? 'Search provider models…' : 'Enter a model ID or pattern…',
          onChoose: (option) => addModel(option.value),
        });
        function addModel(value) {
          const model = String(value).trim();
          if (!model || entry.models.includes(model)) return;
          entry.models.push(model);
          picker.setValue('');
          drawModels();
          onChange();
        }
        function drawModels() {
          picker.setOptions(catalogue.filter((option) => !entry.models.includes(option.value)));
          selected.replaceChildren(...entry.models.map((model) =>
            h('button', { class: 'btn btn-sm', type: 'button', title: `Remove ${model}`,
              onclick: () => { entry.models = entry.models.filter((item) => item !== model); drawModels(); onChange(); } },
            `${model} ×`)));
        }
        picker.input.addEventListener('keydown', (event) => {
          if (event.key === 'Enter' && !event.defaultPrevented) {
            event.preventDefault();
            addModel(picker.value());
          }
        });
        drawModels();
        const include = h('button', { type: 'button', class: 'btn btn-sm', onclick: () => addModel(picker.value()) }, 'Add model');
        id.addEventListener('input', () => { entry.id = id.value.trim(); onChange(); });
        label.addEventListener('input', () => { entry.label = label.value.trim() || null; onChange(); });
        const remove = h('button', { type: 'button', class: 'btn btn-sm',
          onclick: () => { entries.splice(index, 1); draw(); onChange(); } }, 'Remove plan');
        return h('div', { class: 'card stack' },
          h('div', { class: 'grid-2' }, field('Plan ID', id), field('Display name', label)),
          h('div', { class: 'row' }, picker.el, include), selected, remove);
      }));
    }
    draw();
    const status = h('div', { role: 'status' });
    function valid() {
      const ids = new Set();
      for (const { id } of entries) {
        const problem = !id ? 'Every plan needs a non-empty id.'
          : ids.has(id) ? `Duplicate plan id "${id}".` : '';
        if (problem) {
          status.replaceChildren(h('p', { class: 'form-errors', role: 'alert' }, problem));
          return false;
        }
        ids.add(id);
      }
      status.replaceChildren();
      return true;
    }
    return { entries, valid, el: h('div', { class: 'stack' }, list, add, status) };
  }

  function buildModelPlansEditor(provider) {
    const plans = planFields(provider);
    const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save plans');
    save.addEventListener('click', async () => {
      if (!plans.valid()) return;
      save.disabled = true;
      if (await updateProviderField(provider.id, { model_plans: plans.entries }, 'Could not save the model plans')) {
        ctx.toast.success('Model plans saved.');
      }
      save.disabled = false;
    });
    return providerDisclosure(provider.id, 'Plans',
      h('p', { class: 'hint' }, 'Choose the models each plan can serve. Assign credentials to plans in the provider’s accounts table.'),
      plans.el, save);
  }

  function buildKvEditor(providerId, title, currentMap, onSave) {
    const list = h('div', { class: 'stack' });
    const status = h('div', { role: 'status' });
    let rowId = 0;

    function appendEntry(key = '', value = '') {
      const index = ++rowId;
      const keyIn = h('input', { class: 'input mono', value: key, 'aria-label': `Key ${index}` });
      const valueIn = h('input', { class: 'input mono', value: String(value ?? ''), 'aria-label': `Value ${index}` });
      const remove = h('button', { class: 'btn btn-sm', type: 'button', 'aria-label': `Remove entry ${index}` }, 'Remove');
      const row = h('div', { class: 'editor-row kv-editor-row' },
        h('div', { class: 'grid-2' }, field('Key', keyIn), field('Value', valueIn)), remove);
      remove.addEventListener('click', () => { row.remove(); add.focus(); });
      list.append(row);
      return keyIn;
    }

    const add = h('button', { class: 'btn', type: 'button' }, 'Add entry');
    add.addEventListener('click', () => appendEntry().focus());
    for (const [key, value] of Object.entries(currentMap ?? {})) appendEntry(key, value);

    const save = h('button', { class: 'btn btn-primary', type: 'button' }, 'Save');
    save.addEventListener('click', async () => {
      const next = Object.create(null);
      for (const row of list.querySelectorAll('.kv-editor-row')) {
        const [keyIn, valIn] = row.querySelectorAll('input');
        const k = keyIn.value.trim();
        const problem = !k ? 'Every entry needs a key.'
          : Object.hasOwn(next, k) ? `“${k}” appears more than once.` : '';
        if (problem) {
          status.replaceChildren(h('div', { class: 'form-errors', role: 'alert' }, problem));
          keyIn.focus();
          return;
        }
        next[k] = valIn.value;
      }
      save.disabled = true;
      try {
        if (!(await onSave(next))) return;
        status.replaceChildren();
        ctx.toast.success(`${title} saved.`);
      } catch (err) {
        status.replaceChildren(errorBlock(err));
      } finally {
        save.disabled = false;
      }
    });

    return providerDisclosure(providerId, title, list, h('div', { class: 'dialog-actions' }, add, save), status);
  }

  async function toggleAccount(p, a, btn) {
    btn.disabled = true;
    try {
      await api.put(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(a.id)}`,
        { ...a, enabled: a.enabled === false });
      await reload(true);
    } catch (err) {
      btn.disabled = false;
      ctx.toast.error('Could not update the account', err);
    }
  }

  async function deleteAccount(p, a) {
    const ok = await ctx.confirm({
      title: `Delete account “${a.id}”?`,
      message: 'Its stored credential is removed with it.',
      confirmLabel: 'Delete account',
    });
    if (!ok) return;
    try {
      const result = await api.del(`/api/providers/${encodeURIComponent(p.id)}/accounts/${encodeURIComponent(a.id)}`);
      ctx.toast.success('Account deleted.');
      const warnings = Array.isArray(result?.warnings) ? result.warnings : [];
      for (const warning of warnings) {
        if (typeof warning === 'string' && warning.trim()) ctx.toast.warning(warning);
      }
      await reload(true);
    } catch (err) {
      ctx.toast.error('Delete failed', err);
    }
  }

  async function toggleModelHidden(p, m, btn) {
    btn.disabled = true;
    try {
      await api.post(`/api/providers/${encodeURIComponent(p.id)}/models`, { ...m, hidden: !m.hidden });
      await reload(true);
    } catch (err) {
      btn.disabled = false;
      ctx.toast.error('Could not change model visibility', err);
    }
  }

  async function deleteModel(p, m) {
    const ok = await ctx.confirm({
      title: `Delete model “${m.id}”?`,
      message: m.source === 'synced'
        ? 'It was synced from the provider; a later sync may bring it back.'
        : 'It was entered manually and will not come back.',
      confirmLabel: 'Delete model',
    });
    if (!ok) return;
    try {
      await api.del(`/api/providers/${encodeURIComponent(p.id)}/models/${encodeURIComponent(m.id)}`);
      ctx.toast.success(`Model ${m.id} deleted.`);
      await reload(true);
    } catch (err) {
      ctx.toast.error('Delete failed', err);
    }
  }

  function quotaChipFrom(windows) {
    let minPercent = null;
    let minLabel = '';
    for (const w of quotaWindows(windows)) {
      const usage = formatQuotaUsage(w, { mode: 'percentage' });
      if (usage.kind !== 'percentage') continue;
      const pct = Math.round(usage.remainingPercent);
      if (minPercent === null || pct < minPercent) {
        minPercent = pct;
        minLabel = quotaWindowLabel(w);
      }
    }
    if (minPercent === null) return null;
    const level = quotaStatusLevel(minPercent);
    const cls = level === 'critical' ? 'chip-red' : level === 'alert' ? 'chip-amber' : 'chip-green';
    return chip(`quota ${minLabel}: ${minPercent}% left`, cls, `${minPercent}% of quota remaining`);
  }

  function buildAccountForm(p, onConnected, describedBy) {
    if (p.auth?.type === 'oauth') {
      return buildOAuthAccountForm(p, ctx, onConnected, () => drawerOpen);
    }
    const label = h('input', { class: 'input', type: 'text', 'data-field': 'label' });
    const identity = h('input', { class: 'input mono', type: 'text', 'data-field': 'identity', placeholder: 'e.g. work@account' });
    const modelsAllow = h('input', { class: 'input mono', type: 'text', 'data-field': 'models_allow', placeholder: 'claude-*, gpt-5' });
    const modelsDeny = h('input', { class: 'input mono', type: 'text', 'data-field': 'models_deny', placeholder: 'claude-opus-4-7' });
    const secret = h('input', { class: 'input mono', type: 'password', 'data-field': 'secret', autocomplete: 'new-password', ...(describedBy ? { 'aria-describedby': describedBy } : {}) });
    const providerPlans = providerModelPlans(p);
    const modelPlan = h('select', { class: 'input', 'data-field': 'model_plan', 'aria-label': 'Model plan' },
      h('option', { value: '' }, 'no plan (all models)'),
      ...providerPlans.map((entry) => h('option', { value: entry.id },
        entry.label ? `${entry.label} (${entry.id})` : entry.id)));
    const modelPlanBox = field('Model plan (optional)', modelPlan, {
      hint: providerPlans.length
        ? 'The account serves only this plan’s models. Deny entries still win over the plan.'
        : null,
    });
    modelPlanBox.hidden = !providerPlans.length;

    const revealSecret = h('button', {
      class: 'btn btn-sm', type: 'button',
      'aria-pressed': 'false',
      'aria-label': 'Show secret',
    }, 'Show');
    let secretShown = false;
    revealSecret.addEventListener('click', () => {
      secretShown = !secretShown;
      secret.type = secretShown ? 'text' : 'password';
      revealSecret.textContent = secretShown ? 'Hide' : 'Show';
      revealSecret.setAttribute('aria-pressed', String(secretShown));
      revealSecret.setAttribute('aria-label', secretShown ? 'Hide secret' : 'Show secret');
      if (secretShown) {
        setTimeout(() => {
          secretShown = false;
          secret.type = 'password';
          revealSecret.textContent = 'Show';
          revealSecret.setAttribute('aria-pressed', 'false');
          revealSecret.setAttribute('aria-label', 'Show secret');
        }, 10000);
      }
    });
    const secretBox = field('Secret / API key', secret);
    secretBox.append(revealSecret);
    secretBox.classList.add('secret-field');
    const keyless = h('input', { type: 'checkbox', 'data-field': 'keyless' });
    keyless.addEventListener('change', () => {
      secret.disabled = keyless.checked;
      revealSecret.disabled = keyless.checked;
      if (keyless.checked) secret.value = '';
      else secret.focus();
    });
    const keylessRow = h('label', { class: 'checkbox-row' },
      keyless,
      h('span', {}, 'This provider needs no API key (local Ollama or llama.cpp)'));
    const add = h('button', { class: 'btn btn-primary', type: 'submit' }, 'Add account');
    const form = h('form', { novalidate: true },
      h('div', { class: 'grid-fields' },
        field('Label', label),
        field('Identity (optional)', identity),
        field('Models allowed (optional)', modelsAllow, { hint: 'Comma-separated model ids or prefix patterns such as claude-*. Blank allows every model.' }),
        field('Models blocked (optional)', modelsDeny, { hint: 'Comma-separated model ids or prefix patterns. A blocked model wins over an allowed pattern.' }),
        modelPlanBox,
        secretBox),
      keylessRow,
      add);
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      clearFieldErrors(form);
      const key = secret.value.trim();
      if (!key && !keyless.checked) {
        applyFieldErrors(form, {
          message: 'This account has no key.',
          details: [{
            field: 'secret',
            message: 'Enter the API key, or tick "This provider needs no API key" if the server accepts requests without one.',
          }],
        });
        secret.focus();
        return;
      }
      add.disabled = true;
      add.textContent = 'Adding…';
      try {
        await api.post(`/api/providers/${encodeURIComponent(p.id)}/accounts`,
          {
            label: label.value || null,
            identity: identity.value || null,
            models_allow: parseTagList(modelsAllow.value),
            models_deny: parseTagList(modelsDeny.value),
            model_plan: modelPlan.value || null,
            secret: keyless.checked ? null : key,
          });
        secret.value = '';
        ctx.toast.success('Account added.');
        if (onConnected) {
          try { await onConnected(); } catch {
            ctx.toast.warning('Account added. Could not open the provider drawer — open it from the list.');
          }
          return;
        }
      } catch (err) {
        applyFieldErrors(form, err);
        const msg = err.message ? err.message : 'Could not add the account';
        if (!err.details?.length) ctx.toast.error(msg, err);
        add.disabled = false;
        add.textContent = 'Add account';
      }
    });
    return form;
  }

  function buildModelForm(p) {
    const id = h('input', { class: 'input mono', type: 'text', required: true, 'data-field': 'id', placeholder: 'upstream-model-id' });
    const ctxLen = h('input', { class: 'input', type: 'number', min: '0', 'data-field': 'context_length' });
    const add = h('button', { class: 'btn', type: 'submit' }, 'Add model');
    const form = h('form', { novalidate: true },
      h('div', { class: 'grid-fields' },
        field('Model ID (manual)', id),
        field('Context length (optional)', ctxLen)),
      add);
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      clearFieldErrors(form);
      add.disabled = true;
      try {
        await api.post(`/api/providers/${encodeURIComponent(p.id)}/models`, {
          id: id.value.trim(),
          source: 'manual',
          context_length: ctxLen.value ? Number(ctxLen.value) : undefined,
        });
        ctx.toast.success(`Model ${id.value.trim()} added.`);
        await reload(true);
      } catch (err) {
        applyFieldErrors(form, err);
        if (!err.details?.length) ctx.toast.error('Could not add the model', err);
        add.disabled = false;
      }
    });
    return form;
  }

  async function afterAccountConnected(providerId) {
    closeDrawer();
    let refreshed = true;
    try {
      await reload(true);
    } catch {
      refreshed = false;
      ctx.toast.warning('Account added, but the provider list could not be refreshed. Reload the page to see it.');
    }
    const fresh = providers.find((x) => x.id === providerId);
    if (fresh) await openDetailDrawer(fresh);
    else if (refreshed) ctx.toast.warning(`Account added, but provider ${providerId} was not in the refreshed list.`);
  }

  async function openAccountDrawer(providerId) {
    if (!(await confirmDiscardForm('This provider has unsaved changes. Adding an account will discard them.'))) return;
    const p = providers.find((x) => x.id === providerId);
    if (!p) {
      ctx.toast.warning(`Provider ${providerId} created. Open its drawer to add an account.`);
      return;
    }
    closeDrawer();
    drawerId = null;
    const isOAuth = p.auth?.type === 'oauth';
    const { head, body, drawer } = drawerShell(`Add your first account to ${providerId}`, `Add account to ${providerId}`);
    head.append(closeBtn());
    const connected = () => afterAccountConnected(providerId);
    if (!isOAuth) {
      const hintId = `account-hint-${providerId}`;
      body.append(h('p', { class: 'hint', id: hintId },
        'Enter the API key for this provider. It is stored in the encrypted vault as a secret '
        + 'reference — never as plaintext.'));
      body.append(buildAccountForm(p, connected, hintId));
    } else {
      body.append(buildAccountForm(p, connected));
    }
    requestAnimationFrame(() => {
      const first = drawer.querySelector('input, button');
      if (first) first.focus();
    });
  }

  async function openFormDrawer(p) {
    if (!(await confirmDiscardForm('This provider has unsaved changes. Opening another provider form will discard them.'))) return;
    closeDrawer();
    const formState = { dirty: false, guard: null, confirming: false };
    activeForm = formState;
    function markDirty() {
      if (formState.dirty) return;
      formState.dirty = true;
      const guard = () => ctx.confirm({
        title: 'Leave without saving?',
        message: 'This provider has unsaved changes. Leaving this page will discard them.',
        confirmLabel: 'Leave and discard',
        cancelLabel: 'Stay on this page',
        danger: true,
      });
      formState.guard = guard;
      ctx.leaveGuard = guard;
    }
    function clearDirty() {
      formState.dirty = false;
      if (formState.guard && ctx.leaveGuard === formState.guard) ctx.leaveGuard = null;
      formState.guard = null;
    }
    const { head, body } = drawerShell(p ? `Edit provider ${p.id}` : 'New provider');
    head.append(closeBtn(p ? 'Close edit provider form' : 'Close new provider form'));

    const planDraft = planFields(p, markDirty);
    const isEdit = Boolean(p);
    const idIn = h('input', { class: 'input mono', type: 'text', 'data-field': 'id', value: p?.id ?? '' });
    const labelIn = h('input', { class: 'input', type: 'text', 'data-field': 'label', value: p?.label ?? '' });
    const dialectIn = h('select', { class: 'input', 'data-field': 'dialect' },
      ...DIALECTS.map((d) => h('option', { value: d, selected: (p?.dialect ?? 'open-ai') === d }, d)));
    const presetSel = h('select', { class: 'input', 'data-field': 'preset', 'aria-label': 'Provider preset' },
      h('optgroup', { label: 'Standard & media APIs' },
        ...PROVIDER_PRESETS.providers.map((pr) => h('option', { value: pr.name, selected: !isEdit && pr.name === 'Custom (manual)' }, pr.name))),
      h('optgroup', { label: 'Platforms & enterprise' },
        ...PROVIDER_PRESETS.platforms.map((pr) => h('option', { value: pr.name }, pr.name))));
    const presetHint = h('p', { class: 'hint' });
    const baseUrl = h('input', { class: 'input mono', type: 'text', 'data-field': 'base_url', value: p?.base_url ?? '', placeholder: 'https://…' });
    const note = h('input', { class: 'input', type: 'text', 'data-field': 'note', value: p?.note ?? '' });

    const auth = p?.auth ?? { type: 'bearer' };
    const authType = typeof auth === 'string' ? 'bearer' : (auth.type ?? 'bearer');
    const authSel = h('select', { class: 'input', 'data-field': 'type' },
      ...AUTH_KINDS.map(([v, lbl]) => h('option', { value: v, selected: authType === v }, lbl)));
    const authHeader = h('input', { class: 'input mono', type: 'text', 'data-field': 'header', value: auth.header ?? 'x-api-key' });
    const authName = h('input', { class: 'input mono', type: 'text', 'data-field': 'name', value: auth.name ?? '' });
    const authPrefix = h('input', { class: 'input mono', type: 'text', 'data-field': 'prefix', value: auth.prefix ?? '' });
    const authParam = h('input', { class: 'input mono', type: 'text', 'data-field': 'param', value: auth.param ?? 'key' });
    const authPlatform = h('input', { class: 'input mono', type: 'text', 'data-field': 'platform', value: auth.platform ?? '' });
    const authBox = h('div', {});
    const authWarn = h('div', {});
    authSel.addEventListener('change', () => renderAuthParams());

    function renderAuthWarn() {
      authWarn.replaceChildren();
      const platform = DIALECT_OAUTH_PLATFORMS[dialectIn.value];
      if (!platform || DIALECT_HAS_NON_OAUTH.has(dialectIn.value) || authSel.value === 'oauth') return;
      const fix = h('button', { class: 'btn', type: 'button' }, `Switch to the ${platform} OAuth login`);
      fix.addEventListener('click', () => {
        authSel.value = 'oauth';
        authPlatform.value = platform;
        renderAuthParams();
      });
      authWarn.append(
        h('p', { class: 'hint', style: 'color:var(--warn, #c98a00);' },
          `Dialect ${dialectIn.value} has no API-key path: it signs in through the ${platform} OAuth platform. `
          + `With auth ${authSel.value} this provider saves, and then refuses every request for having no credential the endpoint will read.`),
        fix,
      );
    }

    function renderAuthParams() {
      const t = authSel.value;
      authBox.replaceChildren();
      if (t === 'api-key-header') authBox.append(field('Header', authHeader, { hint: 'Header that carries the key.' }));
      else if (t === 'header') authBox.append(h('div', { class: 'grid-fields' },
        field('Header name', authName), field('Prefix (optional)', authPrefix, { hint: 'e.g. “Bearer ”' })));
      else if (t === 'query-param') authBox.append(field('Query parameter', authParam));
      else if (t === 'oauth') authBox.append(field('Platform', authPlatform, {
        hint: 'OAuth platform id — codex, copilot, cursor, claude, zcode or freecode. The Connect button starts this platform’s login; an empty or unknown id leaves the provider with no way to obtain a credential.',
      }));
      renderAuthWarn();
    }
    renderAuthParams();

    presetSel.addEventListener('change', () => {
      const preset = ALL_PRESETS.find((pr) => pr.name === presetSel.value);
      if (!preset) return;
      if (!isEdit) {
        dialectIn.value = preset.dialect;
        baseUrl.value = preset.baseUrl;
        authSel.value = preset.auth;
        if (preset.platform) authPlatform.value = preset.platform;
        if (preset.authHeader) authHeader.value = preset.authHeader;
        authName.value = preset.authName ?? '';
        authPrefix.value = preset.authPrefix ?? '';
        applyPresetCapabilities(
          Array.isArray(preset.capabilities) && preset.capabilities.length > 0
            ? preset.capabilities
            : DEFAULT_CAPABILITIES,
        );
        renderAuthParams();
      }
      presetHint.textContent = preset.hint;
    });
    presetHint.textContent = ALL_PRESETS.find((pr) => pr.name === presetSel.value)?.hint ?? '';

    const initialCapabilities = isEdit && Array.isArray(p.capabilities) && p.capabilities.length > 0
      ? new Set(p.capabilities)
      : new Set(DIALECT_CAPABILITIES[dialectIn.value] ?? DEFAULT_CAPABILITIES);
    const capabilityBoxes = new Map();
    const capabilityFieldset = h('fieldset', { class: 'plain field', 'data-field': 'capabilities' },
      h('legend', {}, 'Capabilities'));
    for (const group of CAPABILITY_GROUPS) {
      capabilityFieldset.append(
        h('h4', { style: 'margin:12px 0 4px;font-size:11px;text-transform:uppercase;letter-spacing:0.06em;color:var(--tx3);' }, group.id),
        h('p', { class: 'hint', style: 'margin:0 0 6px;' }, group.hint));
      for (const capability of CAPABILITIES) {
        if (capability.group !== group.id) continue;
        const checkbox = toggle(capability.label, {
          hint: capability.hint,
          checked: initialCapabilities.has(capability.id),
        });
        checkbox.input.setAttribute('data-capability', capability.id);
        capabilityBoxes.set(capability.id, checkbox.input);
        capabilityFieldset.append(checkbox.row);
      }
    }

    function applyPresetCapabilities(ids) {
      const wanted = new Set(ids);
      for (const [id, input] of capabilityBoxes) input.checked = wanted.has(id);
    }

    const timeouts = h('div', { class: 'grid-fields' });
    const tFields = {};
    for (const t of ['connect_timeout_ms', 'ttfb_timeout_ms', 'idle_timeout_ms', 'total_timeout_ms', 'cold_start_ttfb_timeout_ms']) {
      const input = h('input', { class: 'input', type: 'number', min: '0', 'data-field': t, value: p?.[t] ?? '' });
      tFields[t] = input;
      timeouts.append(field(t.replace('_timeout_ms', ' (ms)'), input));
    }
    const budgetFields = {};
    for (const key of ['kv_pool_tokens', 'max_context', 'max_concurrent', 'price_per_second']) {
      budgetFields[key] = h('input', {
        class: 'input',
        type: 'number',
        min: '0',
        step: key === 'price_per_second' ? 'any' : '1',
        value: p?.[key] ?? '',
        'data-field': key,
      });
    }
    const budgetSettings = h('fieldset', { class: 'plain' }, h('legend', {}, 'Self-hosted capacity and cost'),
      h('div', { class: 'grid-fields' },
        field('KV pool tokens', budgetFields.kv_pool_tokens, { hint: 'Total token capacity reserved across in-flight prompts.' }),
        field('Max context tokens', budgetFields.max_context, { hint: 'Overrides discovered context length during model sync.' }),
        field('Max concurrent requests', budgetFields.max_concurrent),
        field('GPU price per second (USD)', budgetFields.price_per_second, { hint: 'Records elapsed request wall-clock as GPU seconds and estimates spend.' })));

    const keyStrat = h('select', { class: 'input', 'data-field': 'key_strategy' },
      ...KEY_STRATEGIES.map((k) => h('option', { value: k, selected: (p?.key_strategy ?? 'priority') === k }, k)));
    const cooldownScope = h('select', { class: 'input', 'data-field': 'cooldown_scope' },
      ...COOLDOWN_SCOPES.map((s) => h('option', { value: s, selected: (p?.cooldown_scope ?? 'account') === s }, s)));
    const prewarmToggle = toggle('Prewarm connections at startup', {
      checked: p?.prewarm ?? false,
      hint: 'Per-provider override; global latency.prewarm still applies server-side.',
    });
    const enabledToggle = toggle('Provider enabled', { checked: p?.enabled ?? true });

    let baseUrlDirty = false;
    let lastSuggestedBaseUrl = '';
    baseUrl.addEventListener('input', () => { baseUrlDirty = true; });
    const baseUrlSuggestion = h('p', { class: 'hint' });
    dialectIn.addEventListener('change', () => {
      syncCapabilitiesToDialect(dialectIn.value, capabilityBoxes);
      const platform = DIALECT_OAUTH_PLATFORMS[dialectIn.value];
      if (platform && !DIALECT_HAS_NON_OAUTH.has(dialectIn.value) && authSel.value !== 'oauth') {
        authSel.value = 'oauth';
        authPlatform.value = platform;
      }
      renderAuthParams();
      const suggestion = DIALECT_BASE_URLS[dialectIn.value];
      const current = baseUrl.value.trim();
      if (!suggestion || baseUrlDirty || (current && current !== lastSuggestedBaseUrl)) return;
      baseUrl.value = suggestion;
      lastSuggestedBaseUrl = suggestion;
      baseUrlSuggestion.textContent = `Suggested documented endpoint: ${suggestion}. Change it if this deployment uses another endpoint.`;
    });
    if (!isEdit && DIALECT_BASE_URLS[dialectIn.value]) {
      baseUrlSuggestion.textContent = `Suggested documented endpoint for ${dialectIn.value}: ${DIALECT_BASE_URLS[dialectIn.value]}. Change it if this deployment uses another endpoint.`;
    }

    const save = h('button', { class: 'btn btn-primary', type: 'submit' }, isEdit ? 'Save changes' : 'Create provider');
    const cancel = h('button', { class: 'btn', type: 'button' }, 'Cancel');
    cancel.addEventListener('click', () => { void requestCloseDrawer(); });

    const planPanel = h('div', { id: 'provider-form-plans', role: 'tabpanel', 'aria-labelledby': 'provider-plans-tab', hidden: true }, planDraft.el);
    const connectionPanel = h('div', { id: 'provider-form-connection', role: 'tabpanel', class: 'stack', 'aria-labelledby': 'provider-connection-tab' },
      field('Base URL', baseUrl),
      baseUrlSuggestion,
      capabilityFieldset,
      h('fieldset', { class: 'plain' }, h('legend', {}, 'Auth'), authSel, authBox, authWarn),
      h('fieldset', { class: 'plain' }, h('legend', {}, 'Timeouts'), timeouts),
      budgetSettings,
      prewarmToggle.row,
      enabledToggle.row,
      field('Note (optional)', note));
    const connectionTab = h('button', { type: 'button', class: 'btn', id: 'provider-connection-tab', role: 'tab',
      'aria-controls': connectionPanel.id }, 'Connection details');
    const planTab = h('button', { type: 'button', class: 'btn', id: 'provider-plans-tab', role: 'tab',
      'aria-controls': planPanel.id }, 'Plans');
    const tabs = h('div', { class: 'dialog-actions', role: 'tablist', 'aria-label': 'Provider settings' }, planTab, connectionTab);
    function showPlans(open) {
      planPanel.hidden = !open;
      connectionPanel.hidden = open;
      planTab.setAttribute('aria-selected', String(open));
      connectionTab.setAttribute('aria-selected', String(!open));
      planTab.classList.toggle('btn-primary', open);
      connectionTab.classList.toggle('btn-primary', !open);
      planTab.tabIndex = open ? 0 : -1;
      connectionTab.tabIndex = open ? -1 : 0;
    }
    planTab.addEventListener('click', () => showPlans(true));
    connectionTab.addEventListener('click', () => showPlans(false));
    tabs.addEventListener('keydown', (event) => {
      if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
      event.preventDefault();
      const open = event.key === 'Home' || (event.key !== 'End' && planPanel.hidden);
      showPlans(open);
      (open ? planTab : connectionTab).focus();
    });
    showPlans(false);

    const form = h('form', { novalidate: true },
      h('div', { class: 'grid-fields' },
        field('Provider ID', idIn, { hint: 'Used in combos, aliases, and routing rules; changing it updates all references automatically.' }),
        field('Provider Name', labelIn)),
      h('div', { class: 'grid-fields' },
        field('Dialect', dialectIn),
        field('Preset', presetSel, { hint: presetHint }),
        h('div', { class: 'field' }, h('label', {}, 'Key strategy'),
          h('div', { style: 'display:flex;gap:8px;align-items:center;' },
            keyStrat, h('span', { class: 'hint' }, 'Selects the account key rotation mode.')))),
      h('div', { class: 'grid-fields' }, field('Cooldown scope', cooldownScope, {
        hint: 'What a refusal takes out of rotation: the account for every model, that model on that account, or that model on all of the provider’s accounts. Use model when the upstream meters each model separately (per-model quotas); use account when a spent quota means the credential itself is spent.',
      })),
      tabs, planPanel, connectionPanel,
      h('div', { class: 'dialog-actions provider-form-actions' }, cancel, save));

    form.addEventListener('input', markDirty);
    form.addEventListener('change', markDirty);

    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      clearFieldErrors(form);
      if (!planDraft.valid()) { showPlans(true); return; }
      showPlans(false);
      const selectedCapabilities = capabilityIds(
        [...capabilityBoxes].filter(([, input]) => input.checked).map(([id]) => id),
      );
      if (selectedCapabilities.length === 0) {
        applyFieldErrors(form, {
          details: [{
            field: 'capabilities',
            message: 'A provider with no capabilities can serve nothing. Tick at least one.',
          }],
        });
        return;
      }
      const unsupported = unsupportedCapabilities(dialectIn.value, selectedCapabilities);
      if (unsupported.length > 0) {
        applyFieldErrors(form, {
          details: [{
            field: 'capabilities',
            message: `The ${dialectIn.value} dialect has no endpoint for: ${unsupported.join(', ')}.`,
          }],
        });
        return;
      }
      if (authSel.value === 'oauth' && !authPlatform.value.trim()) {
        applyFieldErrors(form, {
          details: [{
            field: 'platform',
            message: 'Name the OAuth platform this provider signs in through (codex, copilot, cursor, claude, zcode, freecode). '
              + 'Without it there is no login to start, so the provider can never hold a credential.',
          }],
        });
        return;
      }
      save.disabled = true;
      save.textContent = 'Saving…';
      const selectedPreset = ALL_PRESETS.find((preset) => preset.name === presetSel.value);
      const payload = isEdit ? { ...p } : {};
      payload.model_plans = planDraft.entries;
      payload.id = idIn.value.trim();
      payload.label = labelIn.value || null;
      payload.dialect = dialectIn.value;
      payload.base_url = baseUrl.value.trim();
      if (!isEdit && selectedPreset?.routeOverrides) {
        payload.route_overrides = { ...selectedPreset.routeOverrides };
      }
      payload.capabilities = selectedCapabilities;
      payload.note = note.value || null;
      payload.key_strategy = keyStrat.value;
      payload.cooldown_scope = cooldownScope.value;
      payload.prewarm = prewarmToggle.input.checked;
      payload.enabled = enabledToggle.input.checked;
      const t = authSel.value;
      payload.auth = t === 'bearer' ? { type: 'bearer' }
        : t === 'api-key-header' ? { type: 'api-key-header', header: authHeader.value || 'x-api-key' }
          : t === 'header' ? { type: 'header', name: authName.value, prefix: authPrefix.value }
            : t === 'query-param' ? { type: 'query-param', param: authParam.value || 'key' }
              : t === 'modal' ? { type: 'modal' }
                : { type: 'oauth', platform: authPlatform.value };
      for (const [k, input] of Object.entries({ ...tFields, ...budgetFields })) {
        if (input.value !== '') payload[k] = Number(input.value);
        else delete payload[k];
      }

      try {
        if (isEdit) {
          await api.put(`/api/providers/${encodeURIComponent(p.id)}`, payload);
          if (payload.id !== p.id) {
            if (pinned.delete(p.id)) {
              pinned.add(payload.id);
              storeIdList(PROVIDER_PINS_KEY, [...pinned]);
            }
            const orderIdx = manualOrder.indexOf(p.id);
            if (orderIdx !== -1) {
              manualOrder[orderIdx] = payload.id;
              storeIdList(PROVIDER_ORDER_KEY, manualOrder);
            }
            const quotaOrder = storedIdList('manarouter.quota.provider-order');
            const qIdx = quotaOrder.indexOf(p.id);
            if (qIdx !== -1) {
              quotaOrder[qIdx] = payload.id;
              storeIdList('manarouter.quota.provider-order', quotaOrder);
            }
            ctx.toast.success(`Provider renamed from ${p.id} to ${payload.id}.`);
          } else {
            ctx.toast.success(`Provider ${payload.id} saved.`);
          }
        } else {
          await api.post('/api/providers', payload);
          ctx.toast.success(`Provider ${payload.id} created.`);
        }

        clearDirty();

        if (!isEdit) {
          closeDrawer();
          try { await reload(true); } catch {
            ctx.toast.warning(`Provider ${payload.id} created, but the provider list could not be refreshed.`);
          }
          try { await openAccountDrawer(payload.id); } catch {
            ctx.toast.error(`Provider ${payload.id} created. Could not open the account drawer — open it from the provider list.`);
          }
          return;
        }
        drawerId = payload.id;
        await reload(true);
      } catch (err) {
        applyFieldErrors(form, err);
        if (!err.details?.length) ctx.toast.error('Could not save the provider', err);
        save.disabled = false;
        save.textContent = isEdit ? 'Save changes' : 'Create provider';
      }
    });

    body.append(form);
    if (!isEdit) idIn.focus();
    requestAnimationFrame(() => {
      const panel = workWrap.querySelector('.work-panel');
      if (panel?.isConnected) panel.scrollIntoView({ block: 'nearest' });
    });
  }

  await reload(true);
}
