/** Read a launch setting without treating blanks or unresolved templates as values. */
export function readSetting(value: string | undefined): string | undefined {
  const selected = value?.trim();
  return selected && !/^\$\{[^}]+\}$/.test(selected) ? selected : undefined;
}
