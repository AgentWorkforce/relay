/**
 * Whether `text` mentions the agent called `name`. Follows the relay's own
 * delivery rule: a handle starts the text or follows whitespace, and ends
 * where the name does, so `@eng-2` and `ops@eng` do not mention `eng`.
 */
export function mentionsAgent(text: string, name: string): boolean {
  const literalName = name.replace(/[\\^$.*+?()[\]{}|]/g, '\\$&');
  return new RegExp(`(?:^|\\s)@${literalName}(?![\\w-])`).test(text);
}
