import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { decryptCacheFile, extractSymmetricKey, loadSymmetricKey } from './cache'
import { chacha20Poly1305Encrypt } from './chacha'
import { asRecord, parseBinaryPlist } from './plist'
import { type Writable, writeBinaryPlist } from './plist.fixture'

const KEY = Uint8Array.from({ length: 32 }, (_, index) => (index * 5 + 1) % 256)
const EXPECTED_KEY_B64 = Buffer.from(KEY).toString('base64')

let workDir: string

beforeEach(() => {
  workDir = mkdtempSync(path.join(tmpdir(), 'findmy-cache-'))
})

afterEach(() => {
  rmSync(workDir, { recursive: true, force: true })
})

function plistFile(name: string, value: Writable): string {
  const file = path.join(workDir, name)
  writeFileSync(file, writeBinaryPlist(value), { mode: 0o600 })
  return file
}

/** A cache as Find My seals one: nonce, ciphertext and tag in one piece, beside a signature. */
function sealedFile(payload: Uint8Array): string {
  const nonce = Uint8Array.from({ length: 12 }, (_, index) => index + 1)
  const encryptedData = new Uint8Array([...nonce, ...chacha20Poly1305Encrypt(KEY, nonce, payload)])
  return plistFile('devices-cache.plist', { signature: new Uint8Array(64), encryptedData })
}

describe('extractSymmetricKey', () => {
  test('reads a raw 32-byte key stored directly under symmetricKey', () => {
    const plist = parseBinaryPlist(writeBinaryPlist({ symmetricKey: KEY }))
    const key = extractSymmetricKey(plist)
    expect(key).not.toBeNull()
    expect(Buffer.from(key!).toString('base64')).toBe(EXPECTED_KEY_B64)
  })

  test('reads a key nested under symmetricKey.key.data', () => {
    const plist = parseBinaryPlist(writeBinaryPlist({ symmetricKey: { key: { data: KEY } } }))
    const key = extractSymmetricKey(plist)
    expect(key).not.toBeNull()
    expect(Buffer.from(key!).toString('base64')).toBe(EXPECTED_KEY_B64)
  })

  test('reads a base64-encoded string key', () => {
    const key = extractSymmetricKey(EXPECTED_KEY_B64)
    expect(key).not.toBeNull()
    expect(Buffer.from(key!).toString('base64')).toBe(EXPECTED_KEY_B64)
  })

  test('rejects a key of the wrong length', () => {
    expect(extractSymmetricKey(new Uint8Array(16))).toBeNull()
  })

  test('rejects a plist with no symmetricKey at all', () => {
    expect(extractSymmetricKey({ somethingElse: 1 })).toBeNull()
  })
})

describe('loadSymmetricKey', () => {
  test('loads the flat form from a bplist file', () => {
    expect(loadSymmetricKey(plistFile('key-flat.plist', { symmetricKey: KEY }))).toEqual(KEY)
  })
})

describe('decryptCacheFile', () => {
  const devices: Writable[] = [
    { baUUID: 'TEST-0001', name: 'Test Headphones', location: { latitude: 10.5, longitude: -20.25 } },
    { baUUID: 'TEST-0002', name: 'Test Keys' },
  ]

  test('decrypts a {signature, encryptedData} bplist and parses the plist or JSON inside', () => {
    for (const payload of [writeBinaryPlist(devices), new TextEncoder().encode(JSON.stringify(devices))]) {
      const read = decryptCacheFile(sealedFile(payload), KEY) as unknown[]
      expect(Array.isArray(read)).toBe(true)
      expect(read).toHaveLength(2)
      const first = asRecord(read[0] as never)
      expect(first!.baUUID).toBe('TEST-0001')
      expect(first!.name).toBe('Test Headphones')
      expect(first!.location).toEqual({ latitude: 10.5, longitude: -20.25 })
    }
  })

  test('throws when the key is wrong (authentication failure)', () => {
    const wrongKey = new Uint8Array(32).fill(7)
    const file = sealedFile(writeBinaryPlist(devices))
    expect(() => decryptCacheFile(file, wrongKey)).toThrow(/authentication failed/)
  })
})
