// remora comes inside Agent Inspector: bin/ holds its release build for each platform, so installing
// the plugin is all it takes. The worker runs a copy kept in remora's data folder, never the file in
// the plugin folder: Windows cannot delete a program while it runs, and Orca has to be able to
// replace or remove the plugin folder (on an update or uninstall) while remora keeps running.
import { createHash } from 'node:crypto'
import { chmodSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'

/** The build in bin/ for each platform and CPU, named like the files on the releases page. */
const BUILDS: Record<string, string> = {
  'win32-x64': 'remora-x86_64-pc-windows-msvc.exe',
  // Windows 11 on Arm runs x64 programs.
  'win32-arm64': 'remora-x86_64-pc-windows-msvc.exe',
  'linux-x64': 'remora-x86_64-unknown-linux-musl',
  'darwin-arm64': 'remora-aarch64-apple-darwin',
}

const SYSTEMS: Record<string, string> = { win32: 'Windows', linux: 'Linux', darwin: 'macOS' }

export function bundledName(platform: string, arch: string): string | null {
  return BUILDS[`${platform}-${arch}`] ?? null
}

/** The plugin folder, which holds src/ and bin/. `AGENT_INSPECTOR_ROOT` points tests elsewhere. */
export function pluginRoot(): string {
  return process.env.AGENT_INSPECTOR_ROOT || fileURLToPath(new URL('..', import.meta.url))
}

export type Bundled = { exe: string; hash: string } | { missing: string }

const sha256 = (bytes: Buffer) => createHash('sha256').update(bytes).digest('hex')

/** Makes sure remora's data folder has a copy of the bundled build, in `bin/<hash>/`, and returns
 *  its path, or says why there is no build to copy. Throws when the copy cannot be written. */
export function prepareBundled(root: string, data: string, platform: string = process.platform, arch: string = process.arch): Bundled {
  const name = bundledName(platform, arch)
  if (!name) return { missing: `Agent Inspector has no remora build for ${SYSTEMS[platform] ?? platform} on ${arch} yet.` }
  const src = join(root, 'bin', name)
  if (!existsSync(src)) return { missing: `The plugin folder has no remora build: bin/${name} is missing.` }
  const bytes = readFileSync(src)
  const hash = sha256(bytes)
  const dir = join(data, 'bin', hash.slice(0, 12))
  const exe = join(dir, platform === 'win32' ? 'remora.exe' : 'remora')
  if (!existsSync(exe) || sha256(readFileSync(exe)) !== hash) {
    mkdirSync(dir, { recursive: true })
    // Written beside it and renamed, so a copy cut short never carries the real name.
    const part = `${exe}.${process.pid}.part`
    writeFileSync(part, bytes, { mode: 0o755 })
    renameSync(part, exe)
  }
  if (platform !== 'win32') chmodSync(exe, 0o755)
  return { exe, hash }
}

/** Deletes the copies of other builds. One that still runs (Windows) is left for next time. */
export function removeOldCopies(data: string, keepHash: string): void {
  const bin = join(data, 'bin')
  let names: string[]
  try {
    names = readdirSync(bin)
  } catch {
    return
  }
  for (const name of names) {
    if (!/^[0-9a-f]{12}$/.test(name) || keepHash.startsWith(name)) continue
    try {
      rmSync(join(bin, name), { recursive: true, force: true })
    } catch {
      // still running: removed after it quits, the next time remora starts
    }
  }
}
