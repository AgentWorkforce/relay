import assert from 'node:assert/strict';
import { mkdtemp, mkdir, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'vitest';

import { compileAgentScopes, globToScopes } from '../compiler.js';

async function createWorkspace(
  files: Record<string, string>
): Promise<{ dir: string; cleanup: () => Promise<void> }> {
  const dir = await mkdtemp(path.join(tmpdir(), 'relay-provisioner-compiler-'));

  for (const [relativePath, content] of Object.entries(files)) {
    const filePath = path.join(dir, relativePath);
    await mkdir(path.dirname(filePath), { recursive: true });
    await writeFile(filePath, content);
  }

  return {
    dir,
    cleanup: () => rm(dir, { recursive: true, force: true }),
  };
}

test('compileAgentScopes applies explicit file permissions', async () => {
  const workspace = await createWorkspace({
    'docs/guide.md': '# guide\n',
    'src/index.ts': 'export const value = 1;\n',
    'secrets.env': 'TOP_SECRET=1\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'builder',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {
        access: 'restricted',
        inherit: false,
        files: {
          read: ['docs/**'],
          write: ['src/**'],
          deny: ['secrets.env'],
        },
      },
    });

    assert.deepEqual(compiled.readonlyPaths, ['docs/guide.md']);
    assert.deepEqual(compiled.readwritePaths, ['src/index.ts']);
    assert.deepEqual(compiled.deniedPaths, ['secrets.env']);
    assert.deepEqual(compiled.scopes, [
      'relayfile:fs:read:/docs/guide.md',
      'relayfile:fs:read:/src/index.ts',
      'relayfile:fs:write:/src/index.ts',
    ]);
    assert.deepEqual(compiled.sources, [
      {
        type: 'yaml',
        label: 'permissions.files',
        ruleCount: 3,
      },
    ]);
  } finally {
    await workspace.cleanup();
  }
});

test('compileAgentScopes honors the readonly preset', async () => {
  const workspace = await createWorkspace({
    'docs/guide.md': '# guide\n',
    'src/index.ts': 'export const value = 1;\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'reader',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {
        access: 'readonly',
      },
    });

    assert.equal(compiled.effectiveAccess, 'readonly');
    assert.deepEqual(compiled.readonlyPaths, ['docs/guide.md', 'src/index.ts']);
    assert.deepEqual(compiled.readwritePaths, []);
    assert.deepEqual(compiled.deniedPaths, []);
    assert.deepEqual(compiled.readonlyPatterns, ['**']);
    assert.deepEqual(compiled.readwritePatterns, []);
    assert.deepEqual(compiled.scopes, [
      'relayfile:fs:read:/docs/guide.md',
      'relayfile:fs:read:/src/index.ts',
    ]);
  } finally {
    await workspace.cleanup();
  }
});

test('compileAgentScopes honors the readwrite preset', async () => {
  const workspace = await createWorkspace({
    'docs/guide.md': '# guide\n',
    'src/index.ts': 'export const value = 1;\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'writer',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {
        access: 'readwrite',
      },
    });

    assert.equal(compiled.effectiveAccess, 'readwrite');
    assert.deepEqual(compiled.readonlyPaths, []);
    assert.deepEqual(compiled.readwritePaths, ['docs/guide.md', 'src/index.ts']);
    assert.deepEqual(compiled.deniedPaths, []);
    assert.deepEqual(compiled.readwritePatterns, ['**']);
    assert.deepEqual(compiled.scopes, [
      'relayfile:fs:read:/docs/guide.md',
      'relayfile:fs:read:/src/index.ts',
      'relayfile:fs:write:/docs/guide.md',
      'relayfile:fs:write:/src/index.ts',
    ]);
  } finally {
    await workspace.cleanup();
  }
});

test('compileAgentScopes applies deny patterns last', async () => {
  const workspace = await createWorkspace({
    'docs/private.md': '# private\n',
    'docs/public.md': '# public\n',
    'secrets.env': 'TOP_SECRET=1\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'writer',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {
        access: 'full',
        files: {
          deny: ['docs/private.md', 'secrets.env'],
        },
      },
    });

    assert.equal(compiled.inherited, false);
    assert.deepEqual(compiled.readonlyPaths, []);
    assert.deepEqual(compiled.readwritePaths, ['docs/public.md']);
    assert.deepEqual(compiled.deniedPaths, ['docs/private.md', 'secrets.env']);
    assert.deepEqual(compiled.deniedPatterns, ['docs/private.md', 'secrets.env']);
  } finally {
    await workspace.cleanup();
  }
});

test('compileAgentScopes ignores dotfiles when inherit is false', async () => {
  const workspace = await createWorkspace({
    '.agentignore': 'blocked.txt\n',
    '.agentreadonly': 'locked.txt\n',
    'blocked.txt': 'blocked\n',
    'locked.txt': 'locked\n',
    'open.txt': 'open\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'writer',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {
        access: 'readwrite',
        inherit: false,
      },
    });

    assert.equal(compiled.inherited, false);
    assert.deepEqual(compiled.sources, [
      {
        type: 'preset',
        label: 'access: readwrite',
        ruleCount: 2,
      },
    ]);
    assert.deepEqual(compiled.readonlyPaths, []);
    assert.deepEqual(compiled.readwritePaths, [
      '.agentignore',
      '.agentreadonly',
      'blocked.txt',
      'locked.txt',
      'open.txt',
    ]);
    assert.deepEqual(compiled.deniedPaths, []);
  } finally {
    await workspace.cleanup();
  }
});

test('compileAgentScopes loads dotfiles when inherit is true', async () => {
  const workspace = await createWorkspace({
    '.agentignore': 'blocked.txt\n',
    '.agentreadonly': 'locked.txt\n',
    'blocked.txt': 'blocked\n',
    'locked.txt': 'locked\n',
    'open.txt': 'open\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'writer',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {
        access: 'readwrite',
      },
    });

    assert.equal(compiled.inherited, true);
    assert.deepEqual(compiled.sources, [
      {
        type: 'dotfile',
        label: 'dotfiles',
        ruleCount: 2,
      },
      {
        type: 'preset',
        label: 'access: readwrite',
        ruleCount: 2,
      },
    ]);
    assert.deepEqual(compiled.readonlyPaths, ['locked.txt']);
    assert.deepEqual(compiled.readwritePaths, ['.agentignore', '.agentreadonly', 'open.txt']);
    assert.deepEqual(compiled.deniedPaths, ['blocked.txt']);
    assert.deepEqual(compiled.readonlyPatterns, ['locked.txt']);
    assert.deepEqual(compiled.deniedPatterns, ['blocked.txt']);
  } finally {
    await workspace.cleanup();
  }
});

test('compileAgentScopes appends raw scopes', async () => {
  const workspace = await createWorkspace({
    'src/index.ts': 'export const value = 1;\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'scoped',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {
        access: 'restricted',
        inherit: false,
        scopes: ['relay:custom:deploy', 'relay:custom:audit', 'relay:custom:deploy'],
      },
    });

    assert.deepEqual(compiled.readonlyPaths, []);
    assert.deepEqual(compiled.readwritePaths, []);
    assert.deepEqual(compiled.deniedPaths, ['src/index.ts']);
    assert.deepEqual(compiled.scopes, ['relay:custom:deploy', 'relay:custom:audit']);
    assert.deepEqual(compiled.summary, {
      readonly: 0,
      readwrite: 0,
      denied: 1,
      customScopes: 2,
    });
    assert.deepEqual(compiled.sources, [
      {
        type: 'scope',
        label: 'permissions.scopes',
        ruleCount: 2,
      },
    ]);
  } finally {
    await workspace.cleanup();
  }
});

test('compileAgentScopes lets YAML rules override dotfiles', async () => {
  const workspace = await createWorkspace({
    '.agentignore': 'blocked.txt\n',
    '.agentreadonly': 'locked.txt\n',
    'blocked.txt': 'blocked\n',
    'locked.txt': 'locked\n',
    'plain.txt': 'plain\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'override-agent',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {
        access: 'restricted',
        files: {
          read: ['blocked.txt'],
          write: ['locked.txt'],
        },
      },
    });

    assert.deepEqual(compiled.readonlyPaths, ['blocked.txt']);
    assert.deepEqual(compiled.readwritePaths, ['locked.txt']);
    assert.deepEqual(compiled.deniedPaths, ['.agentignore', '.agentreadonly', 'plain.txt']);
    assert.deepEqual(compiled.scopes, [
      'relayfile:fs:read:/blocked.txt',
      'relayfile:fs:read:/locked.txt',
      'relayfile:fs:write:/locked.txt',
    ]);
    assert.deepEqual(compiled.sources, [
      {
        type: 'dotfile',
        label: 'dotfiles',
        ruleCount: 2,
      },
      {
        type: 'yaml',
        label: 'permissions.files',
        ruleCount: 2,
      },
    ]);
  } finally {
    await workspace.cleanup();
  }
});

test('compileAgentScopes defaults empty permissions to inherited readwrite access', async () => {
  const workspace = await createWorkspace({
    'docs/guide.md': '# guide\n',
    'src/index.ts': 'export const value = 1;\n',
  });

  try {
    const compiled = compileAgentScopes({
      agentName: 'defaulted',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: {},
    });

    assert.equal(compiled.effectiveAccess, 'readwrite');
    assert.equal(compiled.inherited, true);
    assert.deepEqual(compiled.readonlyPaths, []);
    assert.deepEqual(compiled.readwritePaths, ['docs/guide.md', 'src/index.ts']);
    assert.deepEqual(compiled.deniedPaths, []);
    assert.deepEqual(compiled.sources, [
      {
        type: 'preset',
        label: 'access: readwrite',
        ruleCount: 2,
      },
    ]);
  } finally {
    await workspace.cleanup();
  }
});

test('globToScopes normalizes and de-duplicates globs', () => {
  assert.deepEqual(globToScopes(['src\\index.ts', './docs/**', '/docs/**', '', ' src/index.ts '], 'write'), [
    'relayfile:fs:write:/src/index.ts',
    'relayfile:fs:write:/docs/**',
  ]);
});

test.skipIf(process.platform === 'win32')(
  'in-tree links follow target permissions without bypassing restrictions on the link',
  async () => {
    const workspace = await createWorkspace({
      'src/edit.ts': '',
      'docs/read.md': '',
      'private/key': '',
      '.agentreadonly': 'links/limited\n',
    });
    try {
      const links = path.join(workspace.dir, 'links');
      await mkdir(links);
      await symlink('../src/edit.ts', path.join(links, 'edit'));
      await symlink('edit', path.join(links, 'chain'));
      await symlink('edit', path.join(links, 'blocked'));
      await symlink('edit', path.join(links, 'limited'));
      await symlink('../docs/read.md', path.join(links, 'read'));
      await symlink('../private/key', path.join(links, 'secret'));

      const compiled = compileAgentScopes({
        agentName: 'builder',
        workspace: 'relay-test',
        projectDir: workspace.dir,
        permissions: {
          access: 'restricted',
          files: {
            read: ['docs/**'],
            write: ['src/**', 'links/read', 'links/secret'],
            deny: ['private/**', 'links/blocked'],
          },
        },
      });
      assert.deepEqual(compiled.readwritePaths, ['links/chain', 'links/edit', 'src/edit.ts']);
      assert.deepEqual(compiled.readonlyPaths, ['docs/read.md', 'links/limited', 'links/read']);
      assert.deepEqual(compiled.deniedPaths, [
        '.agentreadonly',
        'links/blocked',
        'links/secret',
        'private/key',
      ]);
      assert.ok(!compiled.scopes.includes('relayfile:fs:write:/links/read'));
    } finally {
      await workspace.cleanup();
    }
  }
);

test.skipIf(process.platform === 'win32')(
  'unresolved and unwalked targets remain visible to deny-only directory ACLs',
  async () => {
    const workspace = await createWorkspace({
      'project/.git/state': '',
      'project/src/ok': '',
      'project-other/outside': '',
    });
    try {
      const root = path.join(workspace.dir, 'project');
      const links = path.join(root, 'links');
      await mkdir(links);
      await symlink('../../project-other/outside', path.join(links, 'escape'));
      await symlink('../missing', path.join(links, 'missing'));
      await symlink('cycle', path.join(links, 'cycle'));
      await symlink('../.git/state', path.join(links, 'state'));
      await symlink('../src', path.join(links, 'directory'), 'dir');
      const alias = path.join(workspace.dir, 'alias');
      await symlink(root, alias, 'dir');
      await symlink('src/ok', path.join(root, 'local'));
      const compiled = compileAgentScopes({
        agentName: 'builder',
        workspace: 'relay-test',
        projectDir: alias,
        permissions: { access: 'full' },
      });
      assert.deepEqual(compiled.readonlyPaths, []);
      assert.deepEqual(compiled.readwritePaths, ['local', 'src/ok']);
      assert.deepEqual(compiled.deniedPaths, [
        'links/cycle',
        'links/directory',
        'links/escape',
        'links/missing',
        'links/state',
      ]);
      assert.deepEqual(compiled.acl['/links'], ['deny:agent:builder']);
      assert.ok(compiled.scopes.every((scope) => !scope.includes('/links/')));
    } finally {
      await workspace.cleanup();
    }
  }
);

test('an explicit read restores the preset when both inherited dotfiles match', async () => {
  const workspace = await createWorkspace({
    '.agentignore': 'settings.json\n',
    '.agentreadonly': 'settings.json\n',
    'settings.json': '{}',
  });
  try {
    const compiled = compileAgentScopes({
      agentName: 'builder',
      workspace: 'relay-test',
      projectDir: workspace.dir,
      permissions: { access: 'readwrite', files: { read: ['settings.json'] } },
    });
    assert.ok(compiled.scopes.includes('relayfile:fs:write:/settings.json'));
  } finally {
    await workspace.cleanup();
  }
});
