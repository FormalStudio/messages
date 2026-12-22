import { chmodSync, mkdtempSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { describe, expect, test } from 'bun:test'
import { authorized, loadOrCreateConfig } from './agent'

const dir = mkdtempSync(path.join(tmpdir(), 'mac-agent-config-'))
const configPath = path.join(dir, 'agent.json')
const tokenFile = path.join(dir, 'token')

describe('loadOrCreateConfig', () => {
  test('makes a token once and keeps it', async () => {
    const fresh = path.join(dir, 'fresh', 'agent.json')
    const { token } = await loadOrCreateConfig(fresh)
    expect(token).toHaveLength(64)
    expect((await loadOrCreateConfig(fresh)).token).toBe(token)
    expect(statSync(fresh).mode & 0o777).toBe(0o600)
  })

  test('takes the token from tokenFile over the one in agent.json', async () => {
    writeFileSync(tokenFile, 'from-the-file\n', { mode: 0o600 })
    await Bun.write(configPath, JSON.stringify({ token: 'old', tokenFile, host: '127.0.0.1', keepFindMyOpen: false }))
    expect(await loadOrCreateConfig(configPath)).toEqual({ token: 'from-the-file', port: 1236, host: '127.0.0.1', keepFindMyOpen: false })
  })

  test('does not start on another token while tokenFile is missing or empty', async () => {
    await Bun.write(tokenFile, '\n')
    await expect(loadOrCreateConfig(configPath)).rejects.toThrow(/is empty/)
    await Bun.write(configPath, JSON.stringify({ token: 'old', tokenFile: path.join(dir, 'missing') }))
    await expect(loadOrCreateConfig(configPath)).rejects.toThrow()
  })

  test('refuses a tokenFile that others can read or that is no file', async () => {
    await Bun.write(tokenFile, 'secret\n')
    await Bun.write(configPath, JSON.stringify({ tokenFile }))
    for (const mode of [0o644, 0o640, 0o660]) {
      chmodSync(tokenFile, mode)
      await expect(loadOrCreateConfig(configPath)).rejects.toThrow(/read by others/)
    }
    chmodSync(tokenFile, 0o400)
    expect((await loadOrCreateConfig(configPath)).token).toBe('secret')
    await Bun.write(configPath, JSON.stringify({ tokenFile: '/dev/null' }))
    await expect(loadOrCreateConfig(configPath)).rejects.toThrow(/not a regular file/)
  })
})

describe('authorized', () => {
  test('takes the token and nothing near it', () => {
    const asks = (authorization?: string) => authorized(new Request('http://mac/health', { headers: authorization ? { authorization } : {} }), 'secret')
    expect(asks('Bearer secret')).toBe(true)
    for (const other of [undefined, 'secret', 'Bearer secre', 'Bearer secret2', 'Bearer Secret']) expect(asks(other)).toBe(false)
  })
})
