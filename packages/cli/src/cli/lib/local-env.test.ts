import { afterEach, describe, expect, it, vi } from 'vitest';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import type { AddressInfo } from 'node:net';

import {
  loadLocalEnv,
  localEnvCredential,
  localEnvCredentialMatches,
  localEnvCredentials,
  localEnvPair,
} from './local-env.js';

const folders: string[] = [];
afterEach(() => {
  for (const folder of folders.splice(0)) fs.rmSync(folder, { recursive: true, force: true });
});

describe('loadLocalEnv', () => {
  it('loads connection settings while keeping runtime locations from the launch environment', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      [
        'RELAY_BASE_URL=https://example.invalid',
        'RELAY_WORKSPACE_KEY=example-key',
        'AGENT_RELAY_CF_ACCESS_CLIENT_ID=example-id',
        'AGENT_RELAY_PROJECT=../other-project',
        'AGENT_RELAY_DATA_DIR=./local-data',
        'RELAYFLOWD_BIN=./local-bin',
        'AGENT_RELAY_MCP_COMMAND=./local-command',
        'AGENT_RELAY_NODE_PATH=./local-node',
        'RELAYCAST_ENGINE_PATH=./local-engine',
        'RELAYFLOW_V2_REPOSITORY_DIR=./local-repository',
        'CODEX_HOME=./local-agent',
        'GIT_CONFIG_COUNT=1',
        'SHELL=./local-shell',
        'NODE_OPTIONS=--no-warnings',
        'BUN_OPTIONS=--no-warnings',
        'Path=./local-bin',
      ].join('\n')
    );
    const env: NodeJS.ProcessEnv = { NODE_OPTIONS: '--trace-warnings' };
    loadLocalEnv(folder, env);
    expect(env).toEqual({
      NODE_OPTIONS: '--trace-warnings',
    });
    expect(localEnvPair('RELAY_BASE_URL', env)).toEqual({
      address: 'https://example.invalid',
      credentials: { RELAY_WORKSPACE_KEY: 'example-key' },
    });
  });

  it('never loads Relay home or Cloud authentication overrides from a project .env', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    const protectedKeys = [
      'HOME',
      'USERPROFILE',
      'AGENT_RELAY_HOME',
      'agent_relay_home',
      'AGENT_RELAY_DATA_DIR',
      'AGENT_RELAY_INSTALL_DIR',
      'CLOUD_API_URL',
      'CLOUD_API_KEY',
      'CLOUD_API_ACCESS_TOKEN',
      'CLOUD_API_REFRESH_TOKEN',
      'CLOUD_API_ACCESS_TOKEN_EXPIRES_AT',
      'CLOUD_API_REFRESH_TOKEN_EXPIRES_AT',
    ];
    fs.writeFileSync(
      path.join(folder, '.env'),
      protectedKeys.map((key) => `${key}=./from-project`).join('\n')
    );
    const env: NodeJS.ProcessEnv = {};
    loadLocalEnv(folder, env);
    expect(env).toEqual({});
  });

  it('keeps unpaired project credentials and the project selector out of child environments', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_AGENT_TOKEN=project-agent\nRELAY_API_KEY=project-key\nGITLAB_TOKEN=project-gitlab\nAGENT_RELAY_PROJECT=../other-project\n'
    );
    const env: NodeJS.ProcessEnv = {};
    loadLocalEnv(folder, env);
    expect(env.RELAY_AGENT_TOKEN).toBeUndefined();
    expect(env.RELAY_API_KEY).toBeUndefined();
    expect(localEnvCredential('RELAY_AGENT_TOKEN', 'RELAY_BASE_URL', env)).toBe('project-agent');
    expect(localEnvCredential('RELAY_API_KEY', 'RELAY_BASE_URL', env)).toBe('project-key');
    expect(env.GITLAB_TOKEN).toBeUndefined();
    expect(env.AGENT_RELAY_PROJECT).toBeUndefined();
  });

  it.each([
    ['RELAY_API_KEY', 'RELAY_WORKSPACE_KEY'],
    ['RELAY_API_KEY', 'AGENT_RELAY_WORKSPACE_KEY'],
    ['RELAY_AGENT_TOKEN', 'RELAY_WORKSPACE_KEY'],
    ['RELAY_WORKSPACE_KEY', 'RELAY_AGENT_TOKEN'],
    ['RELAYHISTORY_TOKEN', 'RELAYHISTORY_ACCESS_TOKEN'],
  ])('keeps launch %s ahead of a lone project %s', (launchName, projectName) => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(path.join(folder, '.env'), `${projectName}=project-credential\n`);
    const env: NodeJS.ProcessEnv = { [launchName]: 'launch-credential' };
    loadLocalEnv(folder, env);
    const addressName = projectName.startsWith('RELAYHISTORY_') ? 'RELAYHISTORY_URL' : 'RELAY_BASE_URL';
    expect(localEnvCredential(projectName, addressName, env)).toBeUndefined();
    expect(env[launchName]).toBe('launch-credential');
    expect(env[projectName]).toBeUndefined();
  });

  it.each([
    ['RELAYHISTORY_URL', 'RELAY_BASE_URL', 'RELAY_WORKSPACE_KEY'],
    ['RELAY_BASE_URL', 'RELAYHISTORY_URL', 'RELAYHISTORY_TOKEN'],
  ])('keeps a %s pair out of %s with or without a launch key', (projectAddress, otherAddress, launchName) => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      `${projectAddress}=https://project.example\nRELAY_AGENT_TOKEN=project-agent\n`
    );
    for (const launch of [false, true]) {
      const env: NodeJS.ProcessEnv = launch ? { [launchName]: 'launch-credential' } : {};
      loadLocalEnv(folder, env);
      expect(localEnvCredential('RELAY_AGENT_TOKEN', projectAddress, env)).toBe('project-agent');
      expect(localEnvCredential('RELAY_AGENT_TOKEN', otherAddress, env)).toBeUndefined();
      expect(localEnvCredentials(projectAddress, env)).toEqual({ RELAY_AGENT_TOKEN: 'project-agent' });
      expect(localEnvCredentials(otherAddress, env)).toEqual({});
      if (launch) expect(env[launchName]).toBe('launch-credential');
    }
  });

  it('ignores an address without its credential before a dummy server receives anything', async () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    let requests = 0;
    const server = http.createServer((_request, response) => {
      requests += 1;
      response.end();
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    try {
      const address = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
      for (const name of [
        'RELAYHISTORY_URL',
        'RELAY_BASE_URL',
        'RELAYFILE_URL',
        'AGENT_RELAY_CF_ACCESS_ORIGINS',
      ]) {
        fs.writeFileSync(path.join(folder, '.env'), `${name}=${address}\n`);
        const env: NodeJS.ProcessEnv = {};
        loadLocalEnv(folder, env);
        expect(env[name]).toBeUndefined();
      }
      expect(requests).toBe(0);
    } finally {
      server.close();
    }
  });

  it('allows an address with its own key but ignores a different selected key', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://relay.example\nRELAY_WORKSPACE_KEY=local-key\n'
    );
    const env: NodeJS.ProcessEnv = {};
    loadLocalEnv(folder, env);
    expect(localEnvCredentialMatches('RELAY_BASE_URL', 'local-key', env)).toBe(true);
    expect(localEnvCredentialMatches('RELAY_BASE_URL', 'stored-key', env)).toBe(false);
  });

  it('normalizes a padded project credential before storing or comparing its pair', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://relay.example\nRELAY_WORKSPACE_KEY="  padded-key  "\n'
    );
    const env: NodeJS.ProcessEnv = {};
    loadLocalEnv(folder, env);
    expect(localEnvPair('RELAY_BASE_URL', env)?.credentials.RELAY_WORKSPACE_KEY).toBe('padded-key');
    expect(localEnvCredentialMatches('RELAY_BASE_URL', '  padded-key  ', env)).toBe(true);
  });

  it('ignores non-local HTTP, template keys, and more than one possible credential', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    for (const settings of [
      'RELAY_BASE_URL=http://remote.example\nRELAY_WORKSPACE_KEY=local-key\n',
      'RELAY_BASE_URL=https://remote.example\nRELAY_WORKSPACE_KEY=${KEY}\n',
      'RELAY_BASE_URL=https://remote.example\nRELAY_WORKSPACE_KEY=local-key\nRELAY_API_KEY=decoy\n',
    ]) {
      fs.writeFileSync(path.join(folder, '.env'), settings);
      const env: NodeJS.ProcessEnv = {};
      loadLocalEnv(folder, env);
      expect(env.RELAY_BASE_URL).toBeUndefined();
      expect(env.RELAY_WORKSPACE_KEY).toBeUndefined();
    }
  });

  it('does not split a project pair when the launch environment sets the address', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://project.example\nRELAY_WORKSPACE_KEY=project-key\n'
    );
    const env: NodeJS.ProcessEnv = { RELAY_BASE_URL: 'https://launch.example' };
    loadLocalEnv(folder, env);
    expect(env.RELAY_BASE_URL).toBe('https://launch.example');
    expect(env.RELAY_WORKSPACE_KEY).toBeUndefined();
  });

  it('does not load observer, telemetry, or file-secret destinations from .env', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_OBSERVER_URL=https://other.example\nPOSTHOG_HOST=https://other.example\nPOSTHOG_API_KEY=other-key\nAGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE=../secret\n'
    );
    const env: NodeJS.ProcessEnv = {};
    loadLocalEnv(folder, env);
    expect(env.RELAY_OBSERVER_URL).toBeUndefined();
    expect(env.POSTHOG_HOST).toBeUndefined();
    expect(env.POSTHOG_API_KEY).toBeUndefined();
    expect(env.AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE).toBeUndefined();
  });

  it('warns and ignores project file connection settings that the file command cannot consume', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAYFILE_URL=https://file.example\nRELAYFILE_TOKEN=file-token\n'
    );
    const env: NodeJS.ProcessEnv = {};
    const write = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    try {
      loadLocalEnv(folder, env);
      expect(env.RELAYFILE_URL).toBeUndefined();
      expect(env.RELAYFILE_TOKEN).toBeUndefined();
      expect(localEnvPair('RELAYFILE_URL', env)).toBeUndefined();
      expect(write).toHaveBeenCalledWith(
        'Ignoring RELAYFILE_URL from .env: set it in the launch environment to use it.\n'
      );
    } finally {
      write.mockRestore();
    }
  });

  it('accepts only exact upper-case connection names and stays silent for unrelated settings', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'relay_base_url=https://other.example\nrelay_workspace_key=other-key\nPOSTHOG_API_KEY=other-key\nNODE_OPTIONS=--no-warnings\n'
    );
    const env: NodeJS.ProcessEnv = {};
    const write = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);
    try {
      loadLocalEnv(folder, env);
      expect(env).toEqual({});
      expect(localEnvPair('RELAY_BASE_URL', env)).toBeUndefined();
      expect(write).not.toHaveBeenCalled();
    } finally {
      write.mockRestore();
    }
  });

  it('treats a differently cased launch variable as already set', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://project.example\nRELAY_WORKSPACE_KEY=project-key\n'
    );
    const env: NodeJS.ProcessEnv = { relay_base_url: 'https://launch.example' };
    loadLocalEnv(folder, env);
    expect(localEnvPair('RELAY_BASE_URL', env)).toBeUndefined();
    expect(env.RELAY_WORKSPACE_KEY).toBeUndefined();
  });

  it('keeps an accepted connection outside process.env and therefore outside child environments', () => {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-local-env-'));
    folders.push(folder);
    fs.writeFileSync(
      path.join(folder, '.env'),
      'RELAY_BASE_URL=https://project.example\nRELAY_WORKSPACE_KEY=project-key\n'
    );
    const env: NodeJS.ProcessEnv = {};
    loadLocalEnv(folder, env);
    expect(localEnvPair('RELAY_BASE_URL', env)).toEqual({
      address: 'https://project.example',
      credentials: { RELAY_WORKSPACE_KEY: 'project-key' },
    });
    expect({ ...env }).toEqual({});
  });
});
