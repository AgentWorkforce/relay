import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

function within(file, folder) {
  const relative = path.relative(folder, file);
  return (
    relative === '' ||
    (relative !== '..' && !relative.startsWith(`..${path.sep}`) && !path.isAbsolute(relative))
  );
}

function canonical(file) {
  try {
    return fs.realpathSync(file);
  } catch {
    return undefined;
  }
}

function projectFolder(dir) {
  const start = canonical(dir);
  if (!start) return undefined;
  let packageRoot;
  for (let current = start; ; current = path.dirname(current)) {
    if (fs.existsSync(path.join(current, '.git'))) return current;
    if (fs.existsSync(path.join(current, 'package.json'))) packageRoot = current;
    const parent = path.dirname(current);
    if (parent === current) return packageRoot;
  }
}

/** Find a lasting CLI without consulting the opened project's package executables. */
export function stableRelayCli(env, extensionDir) {
  const openedProject = projectFolder(env.PWD || '');
  const extension = canonical(extensionDir);
  const names = process.platform === 'win32' ? ['agent-relay.exe', 'agent-relay.cmd'] : ['agent-relay'];
  const safeDirs = (env.PATH || '').split(path.delimiter).filter((dir) => {
    const realDir = canonical(dir);
    return Boolean(
      realDir &&
      !(openedProject && within(realDir, openedProject)) &&
      !(extension && within(realDir, extension)) &&
      !/(^|[\\/])node_modules[\\/]\.bin$/i.test(realDir) &&
      !/(^|[\\/])(?:_npx|bunx-[^\\/]+)([\\/]|$)/i.test(realDir)
    );
  });
  for (const dir of safeDirs) {
    for (const name of names) {
      const file = path.join(dir, name);
      const target = canonical(file);
      if (!target) continue;
      try {
        if (!fs.statSync(target).isFile()) continue;
      } catch {
        continue;
      }
      if (process.platform !== 'win32') {
        try {
          fs.accessSync(target, fs.constants.X_OK);
        } catch {
          continue;
        }
      }
      if (
        /(^|[\\/])(?:_npx|bunx-[^\\/]+)([\\/]|$)/i.test(target) ||
        (openedProject && within(target, openedProject)) ||
        (extension && within(target, extension))
      )
        continue;
      return { file: target, path: safeDirs.join(path.delimiter) };
    }
  }
  return undefined;
}

/** The child must never resolve npm packages from a project folder. */
export function relayChildOptions(env, extensionDir) {
  const launcher = stableRelayCli(env, extensionDir);
  if (!launcher) {
    throw new Error('Install Agent Relay globally with npm install -g agent-relay, then restart Gemini.');
  }
  const script =
    process.platform === 'win32' && launcher.file.toLowerCase().endsWith('.cmd')
      ? canonical(
          path.join(path.dirname(launcher.file), 'node_modules', 'agent-relay', 'dist', 'cli', 'index.js')
        )
      : undefined;
  const openedProject = projectFolder(env.PWD || '');
  const extension = canonical(extensionDir);
  if (
    process.platform === 'win32' &&
    launcher.file.toLowerCase().endsWith('.cmd') &&
    (!script || (openedProject && within(script, openedProject)) || (extension && within(script, extension)))
  ) {
    throw new Error('Install Agent Relay globally with npm install -g agent-relay, then restart Gemini.');
  }
  return {
    command: script ? process.execPath : launcher.file,
    args: script ? [script, 'mcp'] : ['mcp'],
    options: {
      stdio: 'inherit',
      cwd: os.homedir(),
      env: Object.fromEntries(
        Object.entries({ ...env, PATH: launcher.path }).filter(([name]) => !/^npm_config_/i.test(name))
      ),
    },
  };
}
