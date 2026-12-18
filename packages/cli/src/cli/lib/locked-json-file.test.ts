import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { expect, it, vi } from 'vitest';

import { withFileLock, writeFileAtomically } from './locked-json-file.js';

it('recovers one abandoned lock without removing a successor lock', () => {
  const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-lock-recovery-'));
  const file = path.join(folder, 'state.json');
  const lock = `${file}.lock`;
  const recovery = `${lock}.recovering`;
  try {
    fs.mkdirSync(lock);
    fs.writeFileSync(path.join(lock, 'owner'), '999999999');
    fs.writeFileSync(recovery, 'another recovery');
    expect(() => withFileLock(file, () => undefined, 20)).toThrow(/Timed out waiting/);
    expect(fs.existsSync(lock)).toBe(true);

    fs.rmSync(recovery);
    expect(withFileLock(file, () => 42, 100)).toBe(42);
    expect(fs.existsSync(lock)).toBe(false);
    expect(fs.existsSync(recovery)).toBe(false);
  } finally {
    fs.rmSync(folder, { recursive: true, force: true });
  }
});

it('recovers an abandoned recovery marker and its original lock', () => {
  const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-lock-abandoned-marker-'));
  const file = path.join(folder, 'state.json');
  const lock = `${file}.lock`;
  const recovery = `${lock}.recovering`;
  try {
    fs.mkdirSync(lock);
    fs.writeFileSync(path.join(lock, 'owner'), '999999999');
    fs.writeFileSync(recovery, JSON.stringify({ pid: 999999999, token: 'former-owner' }));
    expect(withFileLock(file, () => 42, 100)).toBe(42);
    expect(fs.existsSync(lock)).toBe(false);
    expect(fs.existsSync(recovery)).toBe(false);
  } finally {
    fs.rmSync(folder, { recursive: true, force: true });
  }
});

it('does not reclaim another live recovery owner', () => {
  const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-lock-live-marker-'));
  const file = path.join(folder, 'state.json');
  const lock = `${file}.lock`;
  const recovery = `${lock}.recovering`;
  try {
    fs.mkdirSync(lock);
    fs.writeFileSync(path.join(lock, 'owner'), '999999999');
    const marker = JSON.stringify({ pid: process.pid, token: 'live-owner' });
    fs.writeFileSync(recovery, marker);
    expect(() => withFileLock(file, () => undefined, 20)).toThrow(/Timed out waiting/);
    expect(fs.readFileSync(recovery, 'utf8')).toBe(marker);
    expect(fs.existsSync(lock)).toBe(true);
  } finally {
    fs.rmSync(folder, { recursive: true, force: true });
  }
});

it('removes a temporary file when an atomic write fails after creation', () => {
  const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-atomic-write-'));
  const file = path.join(folder, 'state.json');
  const write = fs.writeFileSync;
  try {
    vi.spyOn(fs, 'writeFileSync').mockImplementation((target, contents, options) => {
      write(target, contents, options);
      if (typeof target === 'number') throw new Error('write failed');
    });
    expect(() => writeFileAtomically(file, 'partial')).toThrow('write failed');
    expect(fs.readdirSync(folder)).toEqual([]);
  } finally {
    vi.restoreAllMocks();
    fs.rmSync(folder, { recursive: true, force: true });
  }
});
