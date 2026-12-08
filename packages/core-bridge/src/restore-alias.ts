import type { CoreClient } from './client.js';

/** Restore the alias only while the listed session registration is current. */
export function restoreAlias(
  client: Pick<CoreClient, 'call'>,
  target: { kind: string; id: string },
  registrationFence: string,
  newName: string
): Promise<{ name: string; address: string; released?: string }> {
  return client.call('agents.restore_alias', {
    target,
    registration_fence: registrationFence,
    new_name: newName,
  });
}
