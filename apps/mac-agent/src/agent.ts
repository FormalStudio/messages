/**
 * Runs on the Mac. Serves the friend and device locations `findmy/index.ts`
 * decrypts, over HTTP, so the client's `MacAgentClient` (crates/core/src/agent.rs)
 * can reach them from the Linux desktop.
 */

import { randomBytes, timingSafeEqual } from 'node:crypto'
import { constants } from 'node:fs'
import { mkdir, open, rename, rm } from 'node:fs/promises'
import { homedir } from 'node:os'
import path from 'node:path'
import { subscribeFindMy } from './findmy/feed'
import { cachedDevices, cachedFriends, keyAvailability } from './findmy/index'
import { findMyRunning, keepFindMyOpen } from './findmy/refresher'
import { mapKitRenderer, SnapshotCache, snapshotResponse } from './maps/snapshot'
import { pinnedOnMac } from './pinning'
import { loadPrefs, updatePrefs } from './prefs'

const MAX_PREFS_BODY_BYTES = 1024 * 1024

class BodyTooLargeError extends Error {}

interface AgentConfig {
  token: string
  /** Holds the token in place of `token`, for a secret manager that writes it. */
  tokenFile?: string
  port: number
  host: string
  /** Keeps FindMy.app running hidden, which is the only thing that keeps its caches current. Set false to leave the app alone. */
  keepFindMyOpen?: boolean
}

const configDir = path.join(homedir(), '.config', 'messages')
const configPath = path.join(configDir, 'agent.json')

/** `tokenFile` can be a link, as a secret manager leaves one. All that counts is what it opens. */
export async function readTokenFile(tokenFile: string, me = process.getuid?.()): Promise<string> {
  // Opening a pipe would wait for whoever writes to it.
  const file = await open(tokenFile, constants.O_RDONLY | constants.O_NONBLOCK)
  try {
    const found = await file.stat()
    if (!found.isFile()) throw new Error(`mac-agent: ${tokenFile} is not a regular file`)
    if (found.uid !== me) throw new Error(`mac-agent: ${tokenFile} belongs to another user`)
    if (found.mode & 0o077) throw new Error(`mac-agent: ${tokenFile} is open to others, make it private (chmod 600)`)
    const token = (await file.readFile('utf8')).trim()
    if (!token) throw new Error(`mac-agent: ${tokenFile} is empty`)
    return token
  } finally {
    await file.close()
  }
}

/** A file of its own takes the place of `file`, whose mode and readers would otherwise get to the new content. */
async function replacePrivately(file: string, content: string): Promise<void> {
  await mkdir(path.dirname(file), { recursive: true, mode: 0o700 })
  const temp = `${file}.${randomBytes(6).toString('hex')}.tmp`
  try {
    const out = await open(temp, 'wx', 0o600)
    try {
      await out.writeFile(content)
      await out.sync()
    } finally {
      await out.close()
    }
    await rename(temp, file)
  } catch (error) {
    await rm(temp, { force: true })
    throw error
  }
}

export async function loadOrCreateConfig(configPath: string): Promise<AgentConfig> {
  const file = Bun.file(configPath)
  const stored = (await file.exists()) ? ((await file.json()) as Partial<AgentConfig>) : {}
  const settings = { port: stored.port ?? 1236, host: stored.host ?? '0.0.0.0', keepFindMyOpen: stored.keepFindMyOpen ?? true }
  // Thrown rather than replaced with a fresh token: no client would know that one, and launchd
  // starts the agent again once the file is there.
  const token = stored.tokenFile ? await readTokenFile(stored.tokenFile) : stored.token
  if (token) return { token, ...settings }
  const config: AgentConfig = { token: randomBytes(32).toString('hex'), ...settings }
  await replacePrivately(configPath, `${JSON.stringify(config, null, 2)}\n`)
  console.log(`mac-agent: wrote a config with a fresh token to ${configPath}`)
  return config
}

function json(body: unknown, init: ResponseInit = {}): Response {
  return new Response(JSON.stringify(body), { ...init, headers: { 'content-type': 'application/json', ...init.headers } })
}

export function authorized(request: Request, token: string): boolean {
  const given = Buffer.from(request.headers.get('authorization') ?? '')
  const wanted = Buffer.from(`Bearer ${token}`)
  return given.length === wanted.length && timingSafeEqual(given, wanted)
}

function errorResponse(error: unknown): Response {
  return json({ error: error instanceof Error ? error.message : String(error) }, { status: 503 })
}

/** Reads the body as text, aborting once it exceeds `maxBytes` rather than trusting `content-length`. */
async function readCappedBody(request: Request, maxBytes: number): Promise<string> {
  const reader = request.body?.getReader()
  if (!reader) return ''
  const chunks: Uint8Array[] = []
  let total = 0
  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    total += value.byteLength
    if (total > maxBytes) {
      await reader.cancel()
      throw new BodyTooLargeError('request body exceeds 1 MB')
    }
    chunks.push(value)
  }
  const buffer = new Uint8Array(total)
  let offset = 0
  for (const chunk of chunks) {
    buffer.set(chunk, offset)
    offset += chunk.byteLength
  }
  return new TextDecoder().decode(buffer)
}

/** A comment line often enough that a connection dropped in between is noticed rather than sat on. */
const KEEPALIVE_MS = 20_000

/** Server-sent events: one message per Find My write, plus the current state on connect. */
function findMyStream(): Response {
  const encoder = new TextEncoder()
  let unsubscribe = () => {}
  let keepalive: ReturnType<typeof setInterval> | null = null

  const stream = new ReadableStream({
    start(controller) {
      const write = (chunk: string) => {
        try {
          controller.enqueue(encoder.encode(chunk))
        } catch {
          // The client hung up between the write and `cancel`; the unsubscribe below is enough.
        }
      }
      unsubscribe = subscribeFindMy((snapshot) => write(`data: ${JSON.stringify(snapshot)}\n\n`))
      keepalive = setInterval(() => write(': keepalive\n\n'), KEEPALIVE_MS)
    },
    cancel() {
      unsubscribe()
      if (keepalive) clearInterval(keepalive)
    },
  })

  return new Response(stream, {
    headers: { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' },
  })
}

function prefsResponse(prefs: { chats: unknown; gifs: unknown }): Response {
  const mac = pinnedOnMac()
  return json({ chats: prefs.chats, gifs: prefs.gifs, macPinned: mac.identifiers, macPinnedAt: mac.updatedAt })
}

export async function startAgent(): Promise<ReturnType<typeof Bun.serve>> {
  const config = await loadOrCreateConfig(configPath)
  if (config.keepFindMyOpen !== false) keepFindMyOpen()
  const snapshots = new SnapshotCache(mapKitRenderer(path.join(configDir, 'bin')))

  const server = Bun.serve({
    hostname: config.host,
    port: config.port,
    async fetch(request, server) {
      const url = new URL(request.url)

      if (request.method === 'GET' && url.pathname === '/health') return json({ ok: true, keys: keyAvailability(), prefs: true, snapshots: true, findMyOpen: findMyRunning() })

      if (!authorized(request, config.token)) return json({ error: 'unauthorized' }, { status: 401 })

      if (request.method === 'GET' && url.pathname === '/prefs') {
        try {
          return prefsResponse(await loadPrefs(configDir))
        } catch (error) {
          return errorResponse(error)
        }
      }

      if (request.method === 'PUT' && url.pathname === '/prefs') {
        try {
          const body = JSON.parse(await readCappedBody(request, MAX_PREFS_BODY_BYTES)) as unknown
          if (typeof body !== 'object' || body === null || Array.isArray(body)) return json({ error: 'expected an object with a chats field' }, { status: 400 })
          const chats = (body as { chats?: unknown }).chats
          if (typeof chats !== 'object' || chats === null || Array.isArray(chats)) return json({ error: 'expected an object with a chats field' }, { status: 400 })
          // An older client sends no `gifs` field at all; treat that as "no change" rather than wiping the server's favorites.
          const gifsField = (body as { gifs?: unknown }).gifs
          const gifs = typeof gifsField === 'object' && gifsField !== null && !Array.isArray(gifsField) ? (gifsField as Record<string, unknown>) : {}
          return prefsResponse(await updatePrefs(configDir, { chats: chats as Record<string, unknown>, gifs }))
        } catch (error) {
          if (error instanceof BodyTooLargeError) return json({ error: error.message }, { status: 413 })
          return json({ error: 'invalid JSON body' }, { status: 400 })
        }
      }

      if (request.method === 'GET' && url.pathname === '/findmy/friends') {
        try {
          return json(await cachedFriends())
        } catch (error) {
          return errorResponse(error)
        }
      }

      if (request.method === 'GET' && url.pathname === '/findmy/devices') {
        try {
          return json(cachedDevices())
        } catch (error) {
          return errorResponse(error)
        }
      }

      if (request.method === 'GET' && url.pathname === '/findmy/snapshot') return snapshotResponse(url.searchParams, snapshots)

      if (request.method === 'GET' && url.pathname === '/findmy/stream') {
        // A stream between two Find My writes reads as idle, and Bun closes an idle connection after ten seconds.
        server.timeout(request, 0)
        return findMyStream()
      }

      return json({ error: 'not found' }, { status: 404 })
    },
  })

  console.log(`mac-agent: listening on ${config.host}:${config.port}`)
  return server
}

if (import.meta.main) await startAgent()
