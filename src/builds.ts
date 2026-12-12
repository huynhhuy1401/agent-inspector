// Agent Inspector reads everything from remora, a small program built from daemon/ in this
// repository. Orca's catalog lists no plugin that carries executables, so remora is not in the
// plugin: remora-builds.json names each release build on GitHub with its size and SHA-256, and the
// worker downloads the one for this computer the first time it needs it, refusing a file that does
// not match. It runs that copy from remora's data folder, in bin/<first 12 hex digits of the hash>/,
// never from the plugin folder, which Orca has to be able to replace while remora keeps running.
// A build in the plugin's own bin/ folder (a local build, for development) comes first.
import { createHash } from 'node:crypto'
import { lookup as dnsLookup } from 'node:dns'
import { chmodSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import { get as httpGet, type IncomingMessage } from 'node:http'
import { get as httpsGet } from 'node:https'
import type { LookupFunction } from 'node:net'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

/** The Rust target of the build each platform and CPU runs. */
const TARGETS: Record<string, string> = {
  'win32-x64': 'x86_64-pc-windows-msvc',
  // Windows 11 on Arm runs x64 programs.
  'win32-arm64': 'x86_64-pc-windows-msvc',
  'linux-x64': 'x86_64-unknown-linux-musl',
  'darwin-arm64': 'aarch64-apple-darwin',
}

const SYSTEMS: Record<string, string> = { win32: 'Windows', linux: 'Linux', darwin: 'macOS' }

/** One release build, as remora-builds.json names it. */
export type Pin = { file: string; url: string; size: number; sha256: string }

/** Where this computer's remora comes from (a local build or a release download) and where the
 *  copy it runs goes; or why there is none. */
export type Plan = { exe: string; hash: string; local: string } | { exe: string; hash: string; pin: Pin } | { missing: string }
export type Build = Exclude<Plan, { missing: string }>

/** A download that failed; `mismatch` when the file arrived but was not the expected one. */
export class DownloadError extends Error {
  mismatch: boolean
  constructor(message: string, mismatch = false) {
    super(message)
    this.mismatch = mismatch
  }
}

export function targetOf(platform: string, arch: string): string | null {
  return TARGETS[`${platform}-${arch}`] ?? null
}

/** The plugin folder, which holds remora-builds.json. `AGENT_INSPECTOR_ROOT` points tests elsewhere. */
export function pluginRoot(): string {
  return process.env.AGENT_INSPECTOR_ROOT || fileURLToPath(new URL('..', import.meta.url))
}

const sha256 = (bytes: Uint8Array) => createHash('sha256').update(bytes).digest('hex')

/** The build remora-builds.json names for a target; null when there is none or it is malformed. */
export function readPin(root: string, target: string): Pin | null {
  let p: any
  try {
    p = JSON.parse(readFileSync(join(root, 'remora-builds.json'), 'utf8'))?.builds?.[target]
  } catch {
    return null
  }
  const ok = p && typeof p.file === 'string' && typeof p.url === 'string' && Number.isSafeInteger(p.size) && p.size > 0 && /^[0-9a-f]{64}$/.test(p.sha256)
  return ok ? { file: p.file, url: p.url, size: p.size, sha256: p.sha256 } : null
}

/** Decides which remora build this computer runs. Hashes the local build when there is one. */
export function planBuild(root: string, data: string, platform: string = process.platform, arch: string = process.arch): Plan {
  const system = SYSTEMS[platform] ?? platform
  const target = targetOf(platform, arch)
  if (!target) return { missing: `Agent Inspector has no remora build for ${system} on ${arch} yet.` }
  const pin = readPin(root, target)
  const copy = (hash: string) => join(data, 'bin', hash.slice(0, 12), platform === 'win32' ? 'remora.exe' : 'remora')
  const local = join(root, 'bin', pin?.file ?? `remora-${target}${platform === 'win32' ? '.exe' : ''}`)
  if (existsSync(local)) {
    const hash = sha256(readFileSync(local))
    return { exe: copy(hash), hash, local }
  }
  if (pin) return { exe: copy(pin.sha256), hash: pin.sha256, pin }
  return { missing: `This copy of Agent Inspector names no remora build for ${system}: remora-builds.json has none for ${target}.` }
}

/** Makes sure the build's copy exists and is intact: copies the local build, or downloads the
 *  release build and checks its size and SHA-256 before anything is written. */
export async function fetchBuild(build: Build, onProgress?: (got: number, size: number) => void, platform: string = process.platform): Promise<void> {
  if (!existsSync(build.exe) || sha256(readFileSync(build.exe)) !== build.hash) {
    const bytes = 'local' in build ? readFileSync(build.local) : await download(build.pin, onProgress)
    mkdirSync(dirname(build.exe), { recursive: true })
    // Written beside it and renamed, so a copy cut short never carries the real name.
    const part = `${build.exe}.${process.pid}.part`
    writeFileSync(part, bytes, { mode: 0o755 })
    renameSync(part, build.exe)
  }
  if (platform !== 'win32') chmodSync(build.exe, 0o755)
}

/** How long a download may go without receiving a byte, from the first DNS lookup on. */
const STALL_MS = 30_000
const MAX_REDIRECTS = 5

/** IPv4 addresses first, then whatever the system resolves. GitHub's download hosts have no IPv6
 *  addresses, and on some networks the IPv6 (AAAA) query for them goes unanswered: the system
 *  lookup then takes 12 s, longer than fetch waits to connect, so fetch never reached GitHub. */
const lookupIPv4First = ((hostname: string, options: any, callback: (...args: any[]) => void) => {
  dnsLookup(hostname, { ...options, family: 4 }, (err: unknown, ...found: unknown[]) => (err ? dnsLookup(hostname, options, callback) : callback(null, ...found)))
}) as LookupFunction

/** GETs `url`, following redirects (GitHub sends release downloads on to another host). Resolves
 *  with the response and the host that sent it. */
function get(url: string, signal: AbortSignal, redirects = MAX_REDIRECTS): Promise<{ res: IncomingMessage; host: string }> {
  const u = new URL(url)
  if (u.protocol !== 'https:' && u.protocol !== 'http:') return Promise.reject(new DownloadError(`cannot download from ${u.protocol} URLs`))
  return new Promise((resolve, reject) => {
    const req = (u.protocol === 'https:' ? httpsGet : httpGet)(u, { lookup: lookupIPv4First, signal, headers: { 'user-agent': 'agent-inspector' } }, (res) => {
      const location = res.headers.location
      if (res.statusCode && res.statusCode >= 300 && res.statusCode < 400 && location) {
        res.resume()
        const next = new URL(location, u)
        if (!redirects) return reject(new DownloadError(`${u.host} redirected too many times`))
        if (u.protocol === 'https:' && next.protocol !== 'https:') return reject(new DownloadError(`${u.host} redirected to ${next.protocol} instead of https:`))
        return resolve(get(next.href, signal, redirects - 1))
      }
      resolve({ res, host: u.host })
    })
    req.on('error', reject)
  })
}

/** Why a request failed, in the network's own words, such as "getaddrinfo ENOTFOUND github.com". */
function reason(e: unknown): string {
  const err = e as { message?: string; code?: string } | undefined
  return err?.message || err?.code || String(e)
}

/** Downloads one release build into memory and checks its size and SHA-256. */
export async function download(pin: Pin, onProgress?: (got: number, size: number) => void): Promise<Uint8Array> {
  let host = new URL(pin.url).host
  const ctl = new AbortController()
  let timer = setTimeout(() => ctl.abort(), STALL_MS)
  const chunks: Uint8Array[] = []
  let got = 0
  try {
    const answer = await get(pin.url, ctl.signal)
    const res = answer.res
    host = answer.host
    if (res.statusCode !== 200) {
      res.resume()
      throw new DownloadError(`${host} answered ${res.statusCode} ${res.statusMessage ?? ''}`.trim())
    }
    for await (const chunk of res as AsyncIterable<Buffer>) {
      got += chunk.byteLength
      if (got > pin.size) {
        ctl.abort()
        throw new DownloadError(`${pin.file} is larger than the ${pin.size} bytes Agent Inspector expects`, true)
      }
      chunks.push(chunk)
      clearTimeout(timer)
      timer = setTimeout(() => ctl.abort(), STALL_MS)
      onProgress?.(got, pin.size)
    }
  } catch (e) {
    if (e instanceof DownloadError) throw e
    if (ctl.signal.aborted) throw new DownloadError(`the download from ${host} stalled for ${STALL_MS / 1000} s`)
    throw new DownloadError(got ? `the download from ${host} broke off: ${reason(e)}` : `could not reach ${host}: ${reason(e)}`)
  } finally {
    clearTimeout(timer)
  }
  const bytes = Buffer.concat(chunks)
  if (bytes.length !== pin.size) throw new DownloadError(`the download from ${host} stopped at ${bytes.length} of ${pin.size} bytes`)
  if (sha256(bytes) !== pin.sha256) throw new DownloadError(`${pin.file} does not match the SHA-256 Agent Inspector expects`, true)
  return bytes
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
