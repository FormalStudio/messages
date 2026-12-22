import { chmodSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, statSync, symlinkSync, writeFileSync } from 'node:fs'
import * as crypto from 'node:crypto'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { describe, expect, mock, test } from 'bun:test'
import { authorized, loadOrCreateConfig, readTokenFile } from './agent'

/** A directory of its own for every test, with `agent.json` and `token` in it when they are given. */
function setup({ config, token }: { config?: object; token?: string }) {
  const dir = mkdtempSync(path.join(tmpdir(), 'mac-agent-config-'))
  const configPath = path.join(dir, 'agent.json')
  const tokenFile = path.join(dir, 'token')
  if (token !== undefined) writeFileSync(tokenFile, token, { mode: 0o600 })
  if (config) writeFileSync(configPath, JSON.stringify({ tokenFile, ...config }), { mode: 0o600 })
  return { dir, configPath, tokenFile }
}

describe('loadOrCreateConfig', () => {
  test('makes a token once and keeps it', async () => {
    const fresh = path.join(setup({}).dir, 'fresh', 'agent.json')
    const { token } = await loadOrCreateConfig(fresh)
    expect(token).toHaveLength(64)
    expect((await loadOrCreateConfig(fresh)).token).toBe(token)
    expect(statSync(fresh).mode & 0o777).toBe(0o600)
  })

  test('puts a fresh token in a private file, whatever the config was before', async () => {
    const { dir, configPath } = setup({})
    writeFileSync(configPath, JSON.stringify({ port: 4000 }))
    chmodSync(configPath, 0o644)
    const before = statSync(configPath).ino
    const { token, port } = await loadOrCreateConfig(configPath)
    expect(port).toBe(4000)
    const now = statSync(configPath)
    expect(now.mode & 0o777).toBe(0o600)
    // Whoever had the old file open does not see the token either.
    expect(now.ino).not.toBe(before)
    expect(JSON.parse(readFileSync(configPath, 'utf8'))).toMatchObject({ token, port: 4000 })
    expect(readdirSync(dir)).toEqual(['agent.json'])
  })

  test('takes the token from tokenFile over the one in agent.json', async () => {
    const { configPath } = setup({ token: 'from-the-file\n', config: { token: 'old', host: '127.0.0.1', keepFindMyOpen: false } })
    expect(await loadOrCreateConfig(configPath)).toEqual({ token: 'from-the-file', port: 1236, host: '127.0.0.1', keepFindMyOpen: false })
  })

  test('does not start on another token while tokenFile is missing or empty', async () => {
    await expect(loadOrCreateConfig(setup({ token: '\n', config: { token: 'old' } }).configPath)).rejects.toThrow(/is empty/)
    await expect(loadOrCreateConfig(setup({ config: { token: 'old' } }).configPath)).rejects.toThrow(/ENOENT/)
  })
})

describe('readTokenFile', () => {
  test('refuses a file that is open to others, straight or through a link', async () => {
    const { dir, tokenFile } = setup({ token: 'secret\n' })
    const link = path.join(dir, 'link')
    symlinkSync(tokenFile, link)
    for (const file of [tokenFile, link]) {
      for (const mode of [0o644, 0o640, 0o660, 0o602]) {
        chmodSync(tokenFile, mode)
        await expect(readTokenFile(file)).rejects.toThrow(/open to others/)
      }
      chmodSync(tokenFile, 0o400)
      expect(await readTokenFile(file)).toBe('secret')
    }
  })

  test('refuses a file of another user', async () => {
    const { tokenFile } = setup({ token: 'secret\n' })
    await expect(readTokenFile(tokenFile, process.getuid!() + 1)).rejects.toThrow(/another user/)
  })

  test('refuses what is no file, without waiting on a pipe', async () => {
    const { dir } = setup({})
    const [pipe, folder] = [path.join(dir, 'pipe'), path.join(dir, 'folder')]
    expect(Bun.spawnSync(['mkfifo', '-m', '600', pipe]).exitCode).toBe(0)
    mkdirSync(folder, { mode: 0o700 })
    for (const file of [pipe, folder, '/dev/null']) await expect(readTokenFile(file)).rejects.toThrow(/not a regular file/)
  })
})

describe('authorized', () => {
  const asks = (authorization?: string) => authorized(new Request('http://mac/health', { headers: authorization ? { authorization } : {} }), 'secret')

  test('takes the token and nothing near it', () => {
    expect(asks('Bearer secret')).toBe(true)
    for (const other of [undefined, 'secret', 'Bearer secre', 'Bearer secret2', 'Bearer Secret']) expect(asks(other)).toBe(false)
  })

  test('leaves the comparison to one that takes as long for every token', () => {
    const { timingSafeEqual } = crypto
    const compared = mock(timingSafeEqual)
    mock.module('node:crypto', () => ({ ...crypto, timingSafeEqual: compared }))
    try {
      expect(asks('Bearer Xecret')).toBe(false)
      expect(asks('Bearer secreX')).toBe(false)
      expect(asks('Bearer secret')).toBe(true)
      expect(compared).toHaveBeenCalledTimes(3)
    } finally {
      mock.module('node:crypto', () => ({ ...crypto, timingSafeEqual }))
    }
  })
})
