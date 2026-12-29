export const NAME_PATTERN = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/;

export const VALUE_PATTERN = /^[A-Za-z0-9._~-]+$/;

export function placeholderNamesIn(template) {
  const names = [];
  for (const [, name] of String(template ?? '').matchAll(/\{([A-Za-z_][A-Za-z0-9_]{0,63})\}/g)) {
    if (!names.includes(name)) names.push(name);
  }
  return names;
}
