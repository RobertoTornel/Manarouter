import { h } from './dom.js';

export function sortOptions(options) {
  return [...(options ?? [])].sort((a, b) => {
    const byLabel = String(a?.label ?? a?.value ?? '').localeCompare(
      String(b?.label ?? b?.value ?? ''),
      undefined,
      { sensitivity: 'base', numeric: true },
    );
    if (byLabel !== 0) return byLabel;
    return String(a?.value ?? '').localeCompare(String(b?.value ?? ''), undefined, { numeric: true });
  });
}

export function filterOptions(options, query, { limit = 200 } = {}) {
  const sorted = sortOptions(options);
  const needle = String(query ?? '').trim().toLowerCase();
  const matched = needle
    ? sorted.filter((option) => [option?.value, option?.label, option?.hint]
      .join(' ').toLowerCase().includes(needle))
    : sorted;
  return matched.slice(0, limit);
}

let uid = 0;

export function createSearchSelect({
  ariaLabel,
  placeholder = '',
  value = '',
  emptyText = 'no matches',
  selectOnly = false,
  onChoose,
  onInput,
} = {}) {
  uid += 1;
  const listId = 'search-select-' + uid;
  let options = [];
  let matches = [];
  let active = -1;
  let expanded = false;
  let selected = value;

  const input = h('input', {
    class: 'input',
    type: 'text',
    role: 'combobox',
    autocomplete: 'off',
    spellcheck: 'false',
    'aria-label': ariaLabel,
    'aria-autocomplete': selectOnly ? 'none' : 'list',
    readonly: selectOnly,
    'aria-controls': listId,
    'aria-expanded': 'false',
    placeholder,
    value,
  });
  const list = h('ul', { class: 'search-select-list', id: listId, role: 'listbox', hidden: true });
  const wrap = h('div', { class: 'search-select' }, input, list);

  function paint() {
    matches = filterOptions(options, selectOnly ? '' : input.value);
    list.replaceChildren();
    if (!matches.length) {
      list.append(h('li', { class: 'search-select-empty', role: 'presentation' }, emptyText));
    } else {
      matches.forEach((option, i) => {
        const row = h('li', {
          class: i === active ? 'active' : null,
          role: 'option',
          id: listId + '-opt-' + i,
          'aria-selected': i === active ? 'true' : 'false',
          title: option.title ?? null,
          onmousedown: (e) => e.preventDefault(),
          onclick: () => choose(option),
        },
        h('span', {}, option.label ?? option.value),
        option.hint ? h('span', { class: 'search-select-hint' }, option.hint) : null);
        list.append(row);
      });
    }
    input.setAttribute('aria-expanded', expanded ? 'true' : 'false');
    input.setAttribute('aria-activedescendant', active >= 0 && matches[active] ? listId + '-opt-' + active : '');
  }

  function open() {
    if (expanded) return;
    expanded = true;
    active = -1;
    list.hidden = false;
    paint();
  }

  function close() {
    expanded = false;
    active = -1;
    list.hidden = true;
    input.setAttribute('aria-expanded', 'false');
    input.removeAttribute('aria-activedescendant');
  }

  function choose(option) {
    setValue(option.value);
    close();
    onChoose?.(option);
  }

  function move(delta) {
    if (!expanded) open();
    if (!matches.length) return;
    active = active < 0 && delta < 0 ? matches.length - 1 : (active + delta + matches.length) % matches.length;
    paint();
    list.children[active]?.scrollIntoView?.({ block: 'nearest' });
  }

  if (!selectOnly) input.addEventListener('focus', open);
  input.addEventListener('click', () => open());
  input.addEventListener('input', () => {
    active = -1;
    open();
    paint();
    onInput?.(input.value);
  });
  input.addEventListener('keydown', (e) => {
    if (e.key === 'ArrowDown') { e.preventDefault(); move(1); }
    else if (e.key === 'ArrowUp') { e.preventDefault(); move(-1); }
    else if (selectOnly && (e.key === 'Enter' || e.key === ' ') && !expanded) {
      e.preventDefault();
      move(1);
    } else if ((e.key === 'Enter' || (selectOnly && e.key === ' ')) && expanded && active >= 0 && matches[active]) {
      e.preventDefault();
      choose(matches[active]);
    } else if (e.key === 'Escape' && expanded) {
      e.preventDefault();
      close();
    }
  });
  wrap.addEventListener('focusout', (e) => {
    if (!wrap.contains(e.relatedTarget)) close();
  });

  function setValue(next) {
    selected = String(next ?? '');
    const option = selectOnly && options.find((item) => item.value === selected);
    input.value = option ? (option.label ?? selected) : selected;
  }

  return {
    el: wrap,
    input,
    value: () => selectOnly ? selected : input.value.trim(),
    setOptions(next) {
      options = Array.isArray(next) ? next : [];
      if (selectOnly) setValue(selected);
      if (expanded) paint();
    },
    setValue,
    close,
  };
}
