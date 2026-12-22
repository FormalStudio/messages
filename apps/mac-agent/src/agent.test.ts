import { mkdtempSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { describe, expect, test } from 'bun:test'
import { loadOrCreateConfig } from './agent'

const dir = mkdtempSync(path.join(tmpdir(), 'mac-agent-config-'))
const configPath = path.join(dir, 'agent.json')
const tokenFile = path.join(dir, 'token')

describe('loadOrCreateConfig', () => {
  test('makes a token once and keeps it', async () => {
    const fresh = path.join(dir, 'fresh', 'agent.json')
    const { token } = await loadOrCreateConfig(fresh)
    expect(token).toHaveLength(64)
    expect((await loadOrCreateConfig(fresh)).token).toBe(token)
  })

  test('takes the token from tokenFile over the one in agent.json', async () => {
    await Bun.write(tokenFile, 'from-the-file\n')
    await Bun.write(configPath, JSON.stringify({ token: 'old', tokenFile, host: '127.0.0.1', keepFindMyOpen: false }))
    expect(await loadOrCreateConfig(configPath)).toEqual({ token: 'from-the-file', port: 1236, host: '127.0.0.1', keepFindMyOpen: false })
  })

  test('does not start on another token while tokenFile is missing or empty', async () => {
    await Bun.write(tokenFile, '\n')
    await expect(loadOrCreateConfig(configPath)).rejects.toThrow(/is empty/)
    await Bun.write(configPath, JSON.stringify({ token: 'old', tokenFile: path.join(dir, 'missing') }))
    await expect(loadOrCreateConfig(configPath)).rejects.toThrow()
  })
})
