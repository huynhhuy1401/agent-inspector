// Orca refuses a panel request whose answer is over 1 MiB. remora's answers that can grow past that
// are cut to size here: a long session's trace goes to the panel in pieces, and the detail of a step
// that started thousands of processes keeps only the processes that fit.

/** The most one answer carries, leaving room under Orca's 1 MiB for what Orca wraps around it. */
export const ANSWER_BYTES = 768 * 1024

const bytes = (v: unknown) => Buffer.byteLength(JSON.stringify(v))

/** Splits a trace's spans into pieces that each fit in one answer. The first piece has the newest
 *  spans and travels with everything else in the trace; each later piece is older. Every piece
 *  keeps the spans in their original order. */
export function splitSpans<T>(trace: { spans: T[] }, limit = ANSWER_BYTES): T[][] {
  const pieces: T[][] = []
  let piece: T[] = []
  let used = 0
  // The first piece shares its answer with the rest of the trace; later ones with a token only.
  let room = limit - bytes({ ...trace, spans: [], rest: 'token-0000000000000-000000' })
  for (let i = trace.spans.length - 1; i >= 0; i--) {
    const size = bytes(trace.spans[i]) + 1 // and its comma
    if (piece.length && used + size > room) {
      pieces.push(piece.reverse())
      piece = []
      used = 0
      room = limit - bytes({ spans: [], rest: 'token-0000000000000-000000' })
    }
    piece.push(trace.spans[i])
    used += size
  }
  pieces.push(piece.reverse())
  return pieces
}

type Proc = { alive?: boolean; orphan?: boolean; ports?: unknown[] }

/** A step's detail, cut to fit one answer by leaving out processes: the ones still running, left
 *  behind or listening are kept first. `procs_omitted` says how many were left out. */
export function fitDetail<D extends { procs: Proc[] }>(detail: D, limit = ANSWER_BYTES): D & { procs_omitted?: number } {
  if (bytes(detail) <= limit) return detail
  let room = limit - bytes({ ...detail, procs: [], procs_omitted: detail.procs.length })
  const notable = (p: Proc) => Boolean(p.alive || p.orphan || p.ports?.length)
  const order = detail.procs.map((p, i) => i).sort((a, b) => Number(notable(detail.procs[b])) - Number(notable(detail.procs[a])) || a - b)
  const keep = new Set<number>()
  for (const i of order) {
    const size = bytes(detail.procs[i]) + 1
    if (size > room) continue
    keep.add(i)
    room -= size
  }
  return { ...detail, procs: detail.procs.filter((_, i) => keep.has(i)), procs_omitted: detail.procs.length - keep.size }
}
