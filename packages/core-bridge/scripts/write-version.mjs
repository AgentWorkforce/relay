// Replaces the built `dist/version.js`, which reads `package.json`, with the
// version itself, so that it stays right when a program bundles this package.
// Part of the build: a release sets the version first and builds after.
import fs from 'node:fs';

const { version } = JSON.parse(fs.readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
if (!version) throw new Error('package.json has no version');
// The map describes the file replaced here. Without one, `tsc` did not build it, and this throws.
fs.rmSync(new URL('../dist/version.js.map', import.meta.url));
fs.writeFileSync(
  new URL('../dist/version.js', import.meta.url),
  `export const PACKAGE_VERSION = ${JSON.stringify(version)};\n`
);
