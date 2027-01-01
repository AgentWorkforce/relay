// Replaces the built `dist/version.js`, which reads `package.json`, with the
// version itself, so that it stays right when a program bundles this package.
// Part of the build: a release sets the version first and builds after.
import fs from 'node:fs';

const { version } = JSON.parse(fs.readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
const built = new URL('../dist/version.js', import.meta.url);
if (!version || !fs.existsSync(built)) throw new Error('No version, or dist/version.js was not built');
fs.writeFileSync(built, `export const PACKAGE_VERSION = ${JSON.stringify(version)};\n`);
// It described the file that was replaced.
fs.rmSync(new URL('../dist/version.js.map', import.meta.url), { force: true });
