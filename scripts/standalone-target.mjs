/** Whether this host can execute a Bun standalone target. */
export function canRunStandaloneTarget(
  target,
  platform = process.platform,
  arch = process.arch,
  rosettaAvailable = false
) {
  const [runtime, targetPlatform, targetArch] = target.split('-');
  if (runtime !== 'bun' || targetPlatform !== (platform === 'win32' ? 'windows' : platform)) return false;
  return (
    targetArch === arch ||
    (platform === 'darwin' && arch === 'arm64' && targetArch === 'x64' && rosettaAvailable)
  );
}
