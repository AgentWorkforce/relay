/**
 * Read a launch setting without treating blanks or unresolved templates as values.
 * @param value - Raw setting, if present.
 * @returns The trimmed value, or undefined when it cannot be used.
 */
export function readSetting(value: string | undefined): string | undefined {
  const selected = value?.trim();
  return selected && !selected.includes('${') ? selected : undefined;
}
