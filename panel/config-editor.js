import { api } from './api.js';
import { h } from './dom.js';

export async function readConfig() {
  return parseConfig(await api.getRaw('/api/config/raw'));
}

export function parseConfig(raw) {
  const config = JSON.parse(raw);
  if (!config || typeof config !== 'object' || Array.isArray(config)) throw new Error('Configuration must be an object.');
  return config;
}

export async function renderValidation(target) {
  const validation = await api.get('/api/config/validate');
  const problems = Array.isArray(validation.problems) ? validation.problems : [];
  if (!problems.length) {
    target.replaceChildren(h('div', { class: 'form-ok', role: 'status' }, 'Configuration validated with no problems.'));
    return true;
  }
  target.replaceChildren(h('div', { class: 'form-errors', role: 'alert' },
    h('strong', {}, `${problems.length} configuration problem${problems.length === 1 ? '' : 's'} found:`),
    h('ul', {}, ...problems.map((problem) => h('li', {}, typeof problem === 'string' ? problem : (problem?.message ?? JSON.stringify(problem)))))));
  return false;
}
