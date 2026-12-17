import { randomUUID } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

/** Preserve a newly issued key when local setup fails after server creation. */
export function createdWorkspaceFailure(
  _error: unknown,
  record: { name: string; workspaceKey: string; baseUrl: string }
): Error {
  try {
    const file = path.join(os.tmpdir(), `agent-relay-workspace-recovery-${randomUUID()}.json`);
    fs.writeFileSync(file, `${JSON.stringify(record, null, 2)}\n`, { flag: 'wx', mode: 0o600 });
    fs.chmodSync(file, 0o600);
    return new Error(
      `Workspace was created, but local setup failed. Its key was saved to ${file} (owner-only permissions).`
    );
  } catch {
    // As with Cloud enrollment, a failed recovery write must not erase the
    // only copy of a key the server has already created.
    return new Error(
      'Workspace was created, but local setup failed. ' +
        `A recovery file could not be written. Save this workspace key now: ${record.workspaceKey}`
    );
  }
}
