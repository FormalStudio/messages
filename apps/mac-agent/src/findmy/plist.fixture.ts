/**
 * Writes the binary plists the tests read, laid out as CFBinaryPList.c lays them out: integers in
 * the fewest bytes, negative ones in 8, Latin text a byte a letter and any other as UTF-16.
 */

import { APPLE_EPOCH_OFFSET_MS, type PlistValue } from './plist'

function bigEndian(value: bigint, width: number): number[] {
  const out: number[] = []
  for (let shift = BigInt(width - 1) * 8n; shift >= 0n; shift -= 8n) out.push(Number((value >> shift) & 0xffn))
  return out
}

function integer(value: bigint): number[] {
  if (value < 0n) return [0x13, ...bigEndian(value, 8)]
  const power = value < 1n << 8n ? 0 : value < 1n << 16n ? 1 : value < 1n << 32n ? 2 : 3
  return [0x10 | power, ...bigEndian(value, 1 << power)]
}

function double(marker: number, value: number): number[] {
  const bytes = new Uint8Array(8)
  new DataView(bytes.buffer).setFloat64(0, value)
  return [marker, ...bytes]
}

function sized(kind: number, length: number): number[] {
  return length < 0x0f ? [kind | length] : [kind | 0x0f, ...integer(BigInt(length))]
}

/** A `bigint` is for integers a `number` cannot hold. */
export type Writable = PlistValue | bigint | Writable[] | { [key: string]: Writable }

export function writeBinaryPlist(root: Writable): Uint8Array {
  // References are 2 bytes wide, so what refers to others is written once their places are known.
  const objects: number[][] = []
  const add = (value: Writable): number => {
    const index = objects.push([]) - 1
    const refs = (indexes: number[]) => indexes.flatMap((ref) => bigEndian(BigInt(ref), 2))
    const encoded = (): number[] => {
      if (value === null) return [0x00]
      if (typeof value === 'boolean') return [value ? 0x09 : 0x08]
      if (typeof value === 'bigint') return integer(value)
      if (typeof value === 'number') return Number.isInteger(value) ? integer(BigInt(value)) : double(0x23, value)
      if (typeof value === 'string') {
        const units = Array.from({ length: value.length }, (_, at) => value.charCodeAt(at))
        if (units.every((unit) => unit < 0x80)) return [...sized(0x50, units.length), ...units]
        return [...sized(0x60, units.length), ...units.flatMap((unit) => bigEndian(BigInt(unit), 2))]
      }
      if (value instanceof Date) return double(0x33, (value.getTime() - APPLE_EPOCH_OFFSET_MS) / 1000)
      if (value instanceof Uint8Array) return [...sized(0x40, value.length), ...value]
      if (Array.isArray(value)) return [...sized(0xa0, value.length), ...refs(value.map(add))]
      const entries = Object.entries(value)
      const keys = entries.map(([key]) => add(key))
      return [...sized(0xd0, entries.length), ...refs(keys), ...refs(entries.map(([, item]) => add(item)))]
    }
    objects[index] = encoded()
    return index
  }
  add(root)

  const out = Array.from(new TextEncoder().encode('bplist00'))
  const offsets = objects.map((object) => {
    const at = out.length
    for (const byte of object) out.push(byte)
    return at
  })
  const table = out.length
  for (const offset of offsets) out.push(...bigEndian(BigInt(offset), 4))
  out.push(0, 0, 0, 0, 0, 0, 4, 2)
  out.push(...bigEndian(BigInt(objects.length), 8), ...bigEndian(0n, 8), ...bigEndian(BigInt(table), 8))
  return Uint8Array.from(out)
}
