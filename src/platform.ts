// What differs between Windows, Linux and macOS for the worker: where the daemon listens, and how
// to find programs when Orca's PATH is short. Pure functions, so tests can ask about any platform.
import { existsSync } from 'node:fs'
import { homedir } from 'node:os'
import { posix } from 'node:path'

type Env = Record<string, string | undefined>

/** The daemon's endpoint: the named pipe on Windows, `<data dir>/remora.sock` elsewhere. Keep it
 *  in step with `ipc::endpoint()` and `store::data_dir()` in daemon/src. */
export function defaultEndpoint(platform: string = process.platform, env: Env = process.env, home: string = homedir()): string {
  if (platform === 'win32') return '\\\\.\\pipe\\remora'
  const data =
    env.REMORA_DATA_DIR ||
    (platform === 'darwin' ? posix.join(home, 'Library', 'Application Support', 'remora') : posix.join(home, '.local', 'state', 'remora'))
  return posix.join(data, 'remora.sock')
}

/** Apps started from the macOS Dock or a Linux desktop menu get a short PATH, without the folders
 *  where installers put command-line tools, so a bare program name is looked up there too. */
export function resolveExe(
  exe: string,
  platform: string = process.platform,
  env: Env = process.env,
  home: string = homedir(),
  exists: (path: string) => boolean = existsSync,
): string {
  if (platform === 'win32' || exe.includes('/')) return exe
  const usual = [posix.join(home, '.local', 'bin'), posix.join(home, '.cargo', 'bin'), '/opt/homebrew/bin', '/usr/local/bin']
  for (const dir of [...(env.PATH ?? '').split(':'), ...usual]) {
    if (dir && exists(posix.join(dir, exe))) return posix.join(dir, exe)
  }
  return exe
}
