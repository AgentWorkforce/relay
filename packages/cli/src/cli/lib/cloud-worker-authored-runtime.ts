import { createRequire } from 'node:module';
import { lstat, mkdir, readFile, rename, rm, symlink } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { SURFACE_PACKAGES } from '../commands/product-surfaces.js';
import { isCompiledStandalone, provisionSurfacePackage } from './product-surface-store.js';

/**
 * Surface linked into hosted runs that started before receipts recorded a
 * version. Flows refuses to resume a run on any other Surface.
 */
export const UNRECORDED_SURFACE_VERSION = '2.0.66';

async function packageVersion(root: string): Promise<string | undefined> {
  const manifest = await readFile(path.join(root, 'package.json'), 'utf8').catch(() => '{}');
  return (JSON.parse(manifest) as { version?: string }).version;
}

/** Install one exact Surface release beside the other provisioned packages. */
async function provisionSurface(version: string): Promise<string> {
  // The store's progress notice describes the standalone binary, not a resume.
  const root = await provisionSurfacePackage(
    { name: '@relayflows/surface', range: version },
    { notify: () => undefined }
  );
  return path.join(root, 'node_modules', '@relayflows', 'surface');
}

const surfaceLink = (workflowPath: string) =>
  path.join(path.dirname(workflowPath), 'node_modules', '@relayflows', 'surface');

/**
 * Whether the worker linked a Surface into this run, even if its target is gone.
 *
 * @param workflowPath - The run's materialized workflow.
 * @returns False for a real directory, which belongs to the assignment.
 */
export async function hasLinkedSurface(workflowPath: string): Promise<boolean> {
  return (await lstatIfPresent(surfaceLink(workflowPath)))?.isSymbolicLink() ?? false;
}

async function lstatIfPresent(file: string) {
  return lstat(file).catch((error: NodeJS.ErrnoException) => {
    if (error.code !== 'ENOENT') throw error;
    return undefined;
  });
}

async function linkSurface(root: string, link: string): Promise<void> {
  // No overwrite on an existing path or a concurrent creator. Windows junctions
  // provide the same package-directory resolution without symlink privileges.
  await symlink(root, link, process.platform === 'win32' ? 'junction' : 'dir');
}

/**
 * Point a paused run back at the Surface it started on.
 *
 * The worker links its own installed Surface into a run, so upgrading the CLI
 * changes the bytes behind that link while the journal still pins the old ones.
 * A missing link is recreated: an earlier restore may have stopped halfway.
 * A real directory belongs to the assignment and is left alone.
 *
 * @param workflowPath - The run's materialized workflow.
 * @param version - Exact Surface version the worker linked when the run started.
 * @param provision - Installs that version and returns its package directory.
 * @returns Nothing; the link shows `version` once this resolves.
 */
export async function restoreWorkerSurface(
  workflowPath: string,
  version: string,
  provision: (version: string) => Promise<string> = provisionSurface
): Promise<void> {
  const link = surfaceLink(workflowPath);
  const stat = await lstatIfPresent(link);
  if (stat && !stat.isSymbolicLink()) return;
  if (stat && (await packageVersion(link)) === version) return;
  const root = await provision(version);
  // A cached installation may no longer match its directory name. Check
  // before replacing the link or the runner can persist the wrong pin.
  const installed = await packageVersion(root);
  if (installed !== version) {
    throw new Error(
      `Expected @relayflows/surface@${version}, found ${installed ?? 'no version'} in the worker store.`
    );
  }
  if (!stat) {
    await linkSurface(root, path.join(await surfaceLinkDirectory(workflowPath), 'surface'));
    return;
  }
  // Swap in one step so a crash never leaves the run without a Surface. Windows
  // cannot rename over a junction, so there the missing-link case covers it.
  const next = `${link}.next`;
  await rm(next, { force: true });
  await linkSurface(root, next);
  if (process.platform === 'win32') await rm(link);
  await rename(next, link);
}

/** Create the directory that holds the Surface link, refusing linked parents. */
async function surfaceLinkDirectory(workflowPath: string): Promise<string> {
  let directory = path.dirname(workflowPath);
  for (const part of ['node_modules', '@relayflows']) {
    directory = path.join(directory, part);
    await mkdir(directory).catch((error: NodeJS.ErrnoException) => {
      if (error.code !== 'EEXIST') throw error;
    });
    // Do not write through a code archive's link into another dependency tree.
    const stat = await lstat(directory);
    if (!stat.isDirectory() || stat.isSymbolicLink()) {
      throw new Error('The assignment runtime directory must be a directory, not a link.');
    }
  }
  return directory;
}

async function installedSurfaceRoot(): Promise<string> {
  let sdkEntry: string;
  try {
    sdkEntry = fileURLToPath(import.meta.resolve('@relayflows/sdk/relay-cli'));
  } catch (error) {
    if (!isCompiledStandalone()) throw error;
    const root = await provisionSurfacePackage(SURFACE_PACKAGES['@relayflows/sdk/relay-cli']!);
    sdkEntry = path.join(root, 'node_modules', '@relayflows', 'sdk', 'dist', 'relay-cli.js');
  }
  // Resolve through the pinned SDK, including npm's nested dependency layout.
  const runtime = createRequire(pathToFileURL(sdkEntry)).resolve('@relayflows/surface/runtime');
  for (let root = path.dirname(runtime); ; root = path.dirname(root)) {
    const manifest = await readFile(path.join(root, 'package.json'), 'utf8').catch(() => '{}');
    if (JSON.parse(manifest).name === '@relayflows/surface') return root;
    if (path.dirname(root) === root) throw new Error('Cannot locate the installed Relayflows Surface.');
  }
}

/**
 * Give an isolated authored assignment the CLI's pinned Surface when it has none.
 *
 * @param workflowPath - The run's materialized workflow.
 * @returns The Surface version behind the worker's link, new or already there,
 *   or undefined when the assignment supplies its own.
 */
export async function prepareWorkerAuthoredRuntime(workflowPath: string): Promise<string | undefined> {
  const require = createRequire(pathToFileURL(workflowPath));
  try {
    require.resolve('@relayflows/surface/runtime');
    // The SDK validates the assignment's own Surface; never replace it.
    return (await hasLinkedSurface(workflowPath)) ? packageVersion(surfaceLink(workflowPath)) : undefined;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'MODULE_NOT_FOUND') throw error;
  }

  // A broken/incompatible supplied package must fail as supplied, rather than
  // silently changing the authored flow's dependency and authority.
  for (const directory of require.resolve.paths('@relayflows/surface') ?? []) {
    if (await lstatIfPresent(path.join(directory, '@relayflows', 'surface')))
      throw new Error('The assignment supplies a Surface package that cannot resolve its runtime.');
  }

  const root = await installedSurfaceRoot();
  await linkSurface(root, path.join(await surfaceLinkDirectory(workflowPath), 'surface'));
  return packageVersion(root);
}
