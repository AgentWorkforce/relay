/** Preserve the difference between an omitted URL and a named but empty one. */
export function explicitUrlOption(value: string | undefined, flag: string): string | undefined {
  if (value === undefined) return undefined;
  const selected = value.trim();
  if (!selected || /^\$\{[^}]+\}$/.test(selected)) {
    throw new Error(`${flag} needs a server URL; it cannot be blank or an unresolved placeholder.`);
  }
  return selected;
}

/** An explicitly supplied identity must not fall through to another identity. */
export function explicitIdentityOption(value: string | undefined, flag: string): string | undefined {
  if (value === undefined) return undefined;
  const selected = value.trim();
  if (!selected || /^\$\{[^}]+\}$/.test(selected)) {
    throw new Error(`${flag} needs a value; it cannot be blank or an unresolved placeholder.`);
  }
  return selected;
}
