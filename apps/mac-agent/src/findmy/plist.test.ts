import { describe, expect, test } from 'bun:test'
import { asNumber, asRecord, asString, isBinaryPlist, parseBinaryPlist, parsePayload } from './plist'
import { writeBinaryPlist } from './plist.fixture'

describe('parseBinaryPlist', () => {
  // Byte for byte what the format's description gives for {"a": 1}, so the reader is not only held
  // against the writer of the other tests.
  test('reads a file written out by hand', () => {
    const header = [0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30]
    const objects = [0xd1, 0x01, 0x02, 0x51, 0x61, 0x10, 0x01]
    const offsets = [0x08, 0x0b, 0x0d]
    const trailer = new Uint8Array(32)
    trailer.set([1, 1], 6)
    trailer[15] = 3
    trailer[31] = header.length + objects.length
    expect(parseBinaryPlist(Uint8Array.from([...header, ...objects, ...offsets, ...trailer]))).toEqual({ a: 1 })
  })

  test('reads strings, unicode, integers, reals, bools, nesting and arrays', () => {
    const bytes = writeBinaryPlist({
      string: 'plain words',
      unicode: 'naïve 🧭 text',
      int: 200,
      negInt: -12,
      bigInt: 2 ** 40,
      real: 2.71828,
      bool_t: true,
      bool_f: false,
      array: ['x', 'y'],
      emptyArray: [],
      emptyDict: {},
      nested: { a: 5, b: [6, 7], c: 'z' },
    })
    expect(isBinaryPlist(bytes)).toBe(true)
    const value = asRecord(parseBinaryPlist(bytes))
    expect(value).not.toBeNull()
    expect(asString(value!.string)).toBe('plain words')
    expect(asString(value!.unicode)).toBe('naïve 🧭 text')
    expect(asNumber(value!.int)).toBe(200)
    expect(asNumber(value!.negInt)).toBe(-12)
    expect(asNumber(value!.bigInt)).toBe(2 ** 40)
    expect(asNumber(value!.real)).toBeCloseTo(2.71828, 5)
    expect(value!.bool_t).toBe(true)
    expect(value!.bool_f).toBe(false)
    expect(value!.array).toEqual(['x', 'y'])
    expect(value!.emptyArray).toEqual([])
    expect(asRecord(value!.emptyDict)).toEqual({})
    const nested = asRecord(value!.nested)
    expect(asNumber(nested!.a)).toBe(5)
    expect(nested!.b).toEqual([6, 7])
    expect(asString(nested!.c)).toBe('z')
  })

  test('reads dates, data, a long (20-element) array and a signed 8-byte integer', () => {
    const date = new Date('2030-01-02T03:04:05.000Z')
    const data = new Uint8Array([0, 1, 127, 128, 255])
    const longArray = Array.from({ length: 20 }, (_, index) => index * 3)
    const value = asRecord(parseBinaryPlist(writeBinaryPlist({ date, data, longArray, bigNegative: -(2n ** 62n) })))
    expect(value).not.toBeNull()
    expect(value!.date).toEqual(date)
    expect(value!.data).toEqual(data)
    expect(value!.longArray).toEqual(longArray)
    expect(asNumber(value!.bigNegative)).toBe(-(2 ** 62))
  })
})

describe('parsePayload', () => {
  test('accepts a binary plist', () => {
    const value = asRecord(parsePayload(writeBinaryPlist({ string: 'plain words' })))
    expect(asString(value!.string)).toBe('plain words')
  })

  test('accepts JSON', () => {
    const value = asRecord(parsePayload(new TextEncoder().encode('{"latitude": 37.5, "longitude": -122.1}')))
    expect(asNumber(value!.latitude)).toBe(37.5)
  })

  test('rejects anything else', () => {
    expect(() => parsePayload(new TextEncoder().encode('not a plist'))).toThrow()
  })
})

describe('asString', () => {
  test('treats the literal "$null" as absent, matching keyed-archiver output', () => {
    expect(asString('$null')).toBeUndefined()
    expect(asString('')).toBeUndefined()
    expect(asString('ok')).toBe('ok')
  })
})
