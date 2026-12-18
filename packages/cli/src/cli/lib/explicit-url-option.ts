/**
 * Preserve the difference between an omitted URL and a named but empty one.
 * @param value - Explicit URL argument, if supplied.
 * @param flag - Option name to show when the argument is unusable.
 * @returns The trimmed URL, or undefined when the option was omitted.
 */
export function explicitUrlOption(value: string | undefined, flag: string): string | undefined {
  if (value === undefined) return undefined;
  const selected = value.trim();
  if (!selected || selected.includes('${')) {
    throw new Error(`${flag} needs a server URL; it cannot be blank or an unresolved placeholder.`);
  }
  return selected;
}

/**
 * Keep an explicitly supplied identity from falling through to another one.
 * @param value - Explicit key or token argument, if supplied.
 * @param flag - Option name to show when the argument is unusable.
 * @returns The trimmed identity, or undefined when the option was omitted.
 */
export function explicitIdentityOption(value: string | undefined, flag: string): string | undefined {
  if (value === undefined) return undefined;
  const selected = value.trim();
  if (!selected || selected.includes('${')) {
    throw new Error(`${flag} needs a value; it cannot be blank or an unresolved placeholder.`);
  }
  return selected;
}
