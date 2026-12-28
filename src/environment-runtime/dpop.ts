import { p256 } from '@noble/curves/nist.js'
import { sha256 } from '@noble/hashes/sha2.js'
import {
  clientPrivateStoreRead,
  clientPrivateStoreWrite,
  normalizeTlsFingerprint,
  safeIsTauriRuntime,
} from '../api/environmentContracts'

export interface DpopPublicJwk {
  readonly kty: 'EC'
  readonly crv: 'P-256'
  readonly x: string
  readonly y: string
}

export interface DpopProofKey {
  readonly publicJwk: DpopPublicJwk
  readonly thumbprint: string
  readonly verificationCode: string
  readonly sign: (signingInput: Uint8Array) => Promise<Uint8Array>
}

export const PAIRING_CODE_ALPHABET = '23456789ABCDEFGHJKLMNPQRSTUVWXYZ'
const BASE64URL_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_'

const DPOP_IDB_NAME = 'kivio:cloud-auth'
const DPOP_IDB_VERSION = 1
const DPOP_IDB_STORE = 'keys'
const DPOP_IDB_KEY_ID = 'relay-dpop-proof-key'

export function base64UrlEncode(bytes: Uint8Array): string {
  let binary = ''
  for (let i = 0; i < bytes.length; i += 1) {
    binary += String.fromCharCode(bytes[i]!)
  }
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '')
}

function utf8Bytes(text: string): Uint8Array {
  return new TextEncoder().encode(text)
}

function hasSubtleCrypto(): boolean {
  return (
    typeof globalThis.crypto?.subtle?.digest === 'function' &&
    typeof globalThis.crypto?.subtle?.generateKey === 'function' &&
    typeof globalThis.crypto?.subtle?.exportKey === 'function' &&
    typeof globalThis.crypto?.subtle?.importKey === 'function' &&
    typeof globalThis.crypto?.subtle?.sign === 'function'
  )
}

function base64UrlDecode(encoded: string): Uint8Array | null {
  if (!encoded || !/^[A-Za-z0-9_-]+$/.test(encoded)) return null
  try {
    const padded =
      encoded.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - (encoded.length % 4)) % 4)
    const binary = atob(padded)
    const bytes = new Uint8Array(binary.length)
    for (let i = 0; i < binary.length; i += 1) {
      bytes[i] = binary.charCodeAt(i)
    }
    return bytes
  } catch {
    return null
  }
}

export async function sha256Base64Url(input: string | Uint8Array): Promise<string> {
  const data = typeof input === 'string' ? utf8Bytes(input) : input
  if (hasSubtleCrypto()) {
    const copy = new Uint8Array(data.byteLength)
    copy.set(data)
    const digest = await crypto.subtle.digest('SHA-256', copy)
    return base64UrlEncode(new Uint8Array(digest))
  }
  return base64UrlEncode(sha256(data))
}

/**
 * RFC 7638 JWK SHA-256 thumbprint over required EC members in lexicographic order.
 */
export async function computeDpopJwkThumbprint(jwk: DpopPublicJwk): Promise<string> {
  const canonical = JSON.stringify({
    crv: jwk.crv,
    kty: jwk.kty,
    x: jwk.x,
    y: jwk.y,
  })
  return sha256Base64Url(canonical)
}

/**
 * Derives an 8-character short verification code (`XXXX-XXXX`) from the DPoP JWK thumbprint.
 * Matches `kivio-link-proto` `connect_device_verification_code` byte-for-byte.
 */
export function connectDeviceVerificationCode(proofKeyThumbprint: string): string {
  let code = ''
  for (const ch of proofKeyThumbprint.slice(0, 8)) {
    const idx = Math.max(0, BASE64URL_ALPHABET.indexOf(ch))
    code += PAIRING_CODE_ALPHABET[idx % PAIRING_CODE_ALPHABET.length]!
  }
  return `${code.slice(0, 4)}-${code.slice(4)}`
}

export function normalizeDpopHtu(rawUrl: string): string | null {
  try {
    const parsed = new URL(rawUrl)
    parsed.hash = ''
    parsed.search = ''
    return parsed.toString()
  } catch {
    return null
  }
}

function randomUuidV4(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID()
  }
  const bytes = new Uint8Array(16)
  crypto.getRandomValues(bytes)
  bytes[6] = (bytes[6]! & 0x0f) | 0x40
  bytes[8] = (bytes[8]! & 0x3f) | 0x80
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`
}

export async function createDpopProof(input: {
  readonly method: string
  readonly url: string
  readonly accessToken?: string
  readonly key: DpopProofKey
  readonly nowMs?: number
}): Promise<string> {
  const htu = normalizeDpopHtu(input.url)
  if (htu === null) {
    throw new Error(`Invalid DPoP target URL: ${input.url}`)
  }
  const headerSegment = base64UrlEncode(
    utf8Bytes(
      JSON.stringify({
        typ: 'dpop+jwt',
        alg: 'ES256',
        jwk: input.key.publicJwk,
      }),
    ),
  )
  const ath = input.accessToken ? await sha256Base64Url(input.accessToken) : undefined
  const payloadSegment = base64UrlEncode(
    utf8Bytes(
      JSON.stringify({
        htm: input.method.toUpperCase(),
        htu,
        jti: randomUuidV4(),
        iat: Math.floor((input.nowMs ?? Date.now()) / 1000),
        ...(ath ? { ath } : {}),
      }),
    ),
  )
  const signingInput = utf8Bytes(`${headerSegment}.${payloadSegment}`)
  const signature = await input.key.sign(signingInput)
  return `${headerSegment}.${payloadSegment}.${base64UrlEncode(signature)}`
}

interface StoredBrowserCryptoKeyRecord {
  readonly privateKey: CryptoKey
  readonly publicJwk: DpopPublicJwk
  readonly thumbprint: string
}

interface StoredBrowserJwkRecord {
  readonly privateJwk: JsonWebKey
  readonly publicJwk: DpopPublicJwk
  readonly thumbprint: string
}

type StoredBrowserDpopRecord = StoredBrowserCryptoKeyRecord | StoredBrowserJwkRecord

interface StoredDesktopDpopJwkRecord {
  readonly privateJwk: JsonWebKey
  readonly publicJwk: DpopPublicJwk
  readonly thumbprint: string
}

function extractP256SecretKey(privateJwk: JsonWebKey | undefined): Uint8Array | null {
  if (!privateJwk || typeof privateJwk.d !== 'string') return null
  const bytes = base64UrlDecode(privateJwk.d)
  if (!bytes || bytes.length !== 32 || !p256.utils.isValidSecretKey(bytes)) return null
  return bytes
}

function isValidPublicJwk(value: unknown): value is DpopPublicJwk {
  if (typeof value !== 'object' || value === null) return false
  const rec = value as Record<string, unknown>
  return (
    rec.kty === 'EC' &&
    rec.crv === 'P-256' &&
    typeof rec.x === 'string' &&
    rec.x.length > 0 &&
    typeof rec.y === 'string' &&
    rec.y.length > 0
  )
}

function openDpopIndexedDb(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const req = indexedDB.open(DPOP_IDB_NAME, DPOP_IDB_VERSION)
    req.addEventListener('error', () => reject(req.error ?? new Error('IndexedDB open failed')))
    req.addEventListener('upgradeneeded', () => {
      if (!req.result.objectStoreNames.contains(DPOP_IDB_STORE)) {
        req.result.createObjectStore(DPOP_IDB_STORE)
      }
    })
    req.addEventListener('success', () => resolve(req.result))
  })
}

async function readIndexedDbDpopRecord(): Promise<StoredBrowserDpopRecord | null> {
  if (typeof indexedDB === 'undefined') return null
  let db: IDBDatabase | null = null
  try {
    db = await openDpopIndexedDb()
    const result = await new Promise<unknown>((resolve, reject) => {
      const tx = db!.transaction(DPOP_IDB_STORE, 'readonly')
      const req = tx.objectStore(DPOP_IDB_STORE).get(DPOP_IDB_KEY_ID)
      req.addEventListener('error', () => reject(req.error))
      req.addEventListener('success', () => resolve(req.result))
    })
    if (
      typeof result === 'object' &&
      result !== null &&
      'publicJwk' in result &&
      'thumbprint' in result
    ) {
      const rec = result as Record<string, unknown>
      if (isValidPublicJwk(rec.publicJwk) && typeof rec.thumbprint === 'string') {
        if ('privateKey' in rec && rec.privateKey) {
          return {
            privateKey: rec.privateKey as CryptoKey,
            publicJwk: rec.publicJwk,
            thumbprint: rec.thumbprint,
          }
        }
        if ('privateJwk' in rec && typeof rec.privateJwk === 'object' && rec.privateJwk !== null) {
          return {
            privateJwk: rec.privateJwk as JsonWebKey,
            publicJwk: rec.publicJwk,
            thumbprint: rec.thumbprint,
          }
        }
      }
    }
    return null
  } catch {
    return null
  } finally {
    db?.close()
  }
}

async function writeIndexedDbDpopRecord(record: StoredBrowserDpopRecord): Promise<void> {
  if (typeof indexedDB === 'undefined') return
  let db: IDBDatabase | null = null
  try {
    db = await openDpopIndexedDb()
    await new Promise<void>((resolve, reject) => {
      const tx = db!.transaction(DPOP_IDB_STORE, 'readwrite')
      tx.addEventListener('error', () => reject(tx.error))
      tx.addEventListener('complete', () => resolve())
      tx.objectStore(DPOP_IDB_STORE).put(record, DPOP_IDB_KEY_ID)
    })
  } catch {
    // Keep in-memory non-extractable key when IndexedDB is unavailable (e.g. private browsing / jsdom)
  } finally {
    db?.close()
  }
}

function makeProofKey(privateKey: CryptoKey, publicJwk: DpopPublicJwk, thumbprint: string): DpopProofKey {
  return {
    publicJwk,
    thumbprint,
    verificationCode: connectDeviceVerificationCode(thumbprint),
    sign: async (signingInput: Uint8Array) => {
      const copy = new Uint8Array(signingInput.byteLength)
      copy.set(signingInput)
      const sig = await crypto.subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, privateKey, copy)
      return new Uint8Array(sig)
    },
  }
}

function makeFallbackProofKey(
  secretKey: Uint8Array,
  publicJwk: DpopPublicJwk,
  thumbprint: string,
): DpopProofKey {
  const keyCopy = new Uint8Array(secretKey)
  return {
    publicJwk,
    thumbprint,
    verificationCode: connectDeviceVerificationCode(thumbprint),
    sign: async (signingInput: Uint8Array) => {
      const sig = p256.sign(signingInput, keyCopy, {
        prehash: true,
        lowS: true,
        format: 'compact',
      })
      return new Uint8Array(sig)
    },
  }
}

async function generateFallbackKeyMaterial(): Promise<{
  secretKey: Uint8Array
  privateJwk: JsonWebKey
  publicJwk: DpopPublicJwk
  thumbprint: string
}> {
  const secretKey = p256.utils.randomSecretKey()
  const uncompressed = p256.getPublicKey(secretKey, false)
  if (uncompressed.length !== 65 || uncompressed[0] !== 0x04) {
    throw new Error('Generated P-256 public key is invalid')
  }
  const x = base64UrlEncode(uncompressed.subarray(1, 33))
  const y = base64UrlEncode(uncompressed.subarray(33, 65))
  const d = base64UrlEncode(secretKey)
  const publicJwk: DpopPublicJwk = { kty: 'EC', crv: 'P-256', x, y }
  const privateJwk: JsonWebKey = { kty: 'EC', crv: 'P-256', x, y, d, ext: true }
  const thumbprint = await computeDpopJwkThumbprint(publicJwk)
  return { secretKey, privateJwk, publicJwk, thumbprint }
}

async function generateFreshKeyMaterial(): Promise<{
  privateKeyNonExtractable: CryptoKey
  privateJwk: JsonWebKey
  publicJwk: DpopPublicJwk
  thumbprint: string
}> {
  const generated = (await crypto.subtle.generateKey(
    { name: 'ECDSA', namedCurve: 'P-256' },
    true,
    ['sign', 'verify'],
  )) as CryptoKeyPair
  const privateJwk = await crypto.subtle.exportKey('jwk', generated.privateKey)
  const exportedPub = await crypto.subtle.exportKey('jwk', generated.publicKey)
  if (!isValidPublicJwk({ kty: exportedPub.kty, crv: exportedPub.crv, x: exportedPub.x, y: exportedPub.y })) {
    throw new Error('Generated P-256 JWK is invalid')
  }
  const publicJwk: DpopPublicJwk = {
    kty: 'EC',
    crv: 'P-256',
    x: exportedPub.x!,
    y: exportedPub.y!,
  }
  const privateKeyNonExtractable = await crypto.subtle.importKey(
    'jwk',
    privateJwk,
    { name: 'ECDSA', namedCurve: 'P-256' },
    false,
    ['sign'],
  )
  const thumbprint = await computeDpopJwkThumbprint(publicJwk)
  return { privateKeyNonExtractable, privateJwk, publicJwk, thumbprint }
}

let cachedKeyPromise: Promise<DpopProofKey> | null = null

/**
 * Loads or creates the device's persistent ES256 DPoP keypair:
 * - Desktop (`isTauriRuntime()`): persisted in `app_data_dir()/kivio_link/client_dpop_key.json`
 *   (0700/0600 atomic JSON via Desktop IPC, ZERO OS Keychain!).
 * - Web/PWA (secure context): stored as a non-extractable (`extractable: false`) WebCrypto `CryptoKey` in IndexedDB.
 * - Web on plain HTTP LAN (`crypto.subtle` unavailable): uses a pure-JS P-256 fallback persisted as JWK in IndexedDB.
 */
export function loadOrCreateDpopProofKey(): Promise<DpopProofKey> {
  if (cachedKeyPromise) return cachedKeyPromise
  cachedKeyPromise = (async () => {
    const subtleAvailable = hasSubtleCrypto()
    if (safeIsTauriRuntime()) {
      const raw = await clientPrivateStoreRead('dpop_key')
      if (raw !== null) {
        // Only an absent record permits creation. A malformed record or a
        // temporary import failure must not invalidate existing pairings.
        try {
          const { privateJwk, publicJwk, thumbprint } = JSON.parse(raw) as StoredDesktopDpopJwkRecord
          if (isValidPublicJwk(publicJwk) && privateJwk?.x === publicJwk.x && privateJwk.y === publicJwk.y) {
            const computed = await computeDpopJwkThumbprint(publicJwk)
            if (!thumbprint || computed === thumbprint) {
              if (subtleAvailable) {
                const imported = await crypto.subtle.importKey(
                  'jwk', privateJwk, { name: 'ECDSA', namedCurve: 'P-256' }, false, ['sign'],
                )
                return makeProofKey(imported, publicJwk, computed)
              }
              const secretKey = extractP256SecretKey(privateJwk)
              if (secretKey) {
                return makeFallbackProofKey(secretKey, publicJwk, computed)
              }
            }
          }
        } catch {
          // Surface a single message without including private key material.
        }
        throw new Error('无法读取已保存的设备身份。已保留原记录，请检查本机私有存储或恢复备份。')
      }
      if (subtleAvailable) {
        const fresh = await generateFreshKeyMaterial()
        const record: StoredDesktopDpopJwkRecord = {
          privateJwk: fresh.privateJwk,
          publicJwk: fresh.publicJwk,
          thumbprint: fresh.thumbprint,
        }
        await clientPrivateStoreWrite('dpop_key', JSON.stringify(record))
        return makeProofKey(fresh.privateKeyNonExtractable, fresh.publicJwk, fresh.thumbprint)
      }
      const fresh = await generateFallbackKeyMaterial()
      const record: StoredDesktopDpopJwkRecord = {
        privateJwk: fresh.privateJwk,
        publicJwk: fresh.publicJwk,
        thumbprint: fresh.thumbprint,
      }
      await clientPrivateStoreWrite('dpop_key', JSON.stringify(record))
      return makeFallbackProofKey(fresh.secretKey, fresh.publicJwk, fresh.thumbprint)
    }

    const existing = await readIndexedDbDpopRecord()
    if (existing) {
      if ('privateKey' in existing && subtleAvailable) {
        return makeProofKey(existing.privateKey, existing.publicJwk, existing.thumbprint)
      }
      if ('privateJwk' in existing) {
        const secretKey = extractP256SecretKey(existing.privateJwk)
        if (secretKey) {
          if (subtleAvailable) {
            try {
              const imported = await crypto.subtle.importKey(
                'jwk', existing.privateJwk, { name: 'ECDSA', namedCurve: 'P-256' }, false, ['sign'],
              )
              return makeProofKey(imported, existing.publicJwk, existing.thumbprint)
            } catch {
              // Fall through to pure-JS signer with the same key material.
            }
          }
          return makeFallbackProofKey(secretKey, existing.publicJwk, existing.thumbprint)
        }
      }
    }
    if (subtleAvailable) {
      const fresh = await generateFreshKeyMaterial()
      await writeIndexedDbDpopRecord({
        privateKey: fresh.privateKeyNonExtractable,
        publicJwk: fresh.publicJwk,
        thumbprint: fresh.thumbprint,
      })
      return makeProofKey(fresh.privateKeyNonExtractable, fresh.publicJwk, fresh.thumbprint)
    }
    const fresh = await generateFallbackKeyMaterial()
    await writeIndexedDbDpopRecord({
      privateJwk: fresh.privateJwk,
      publicJwk: fresh.publicJwk,
      thumbprint: fresh.thumbprint,
    })
    return makeFallbackProofKey(fresh.secretKey, fresh.publicJwk, fresh.thumbprint)
  })().catch((error) => {
    cachedKeyPromise = null
    throw error
  })
  return cachedKeyPromise
}

export function resetDpopKeyCacheForTest(): void {
  cachedKeyPromise = null
}

export interface ParsedPairingUrlFragment {
  readonly secret: string
  readonly hostUrl: string | null
  readonly label: string | null
  readonly tlsFingerprint?: string
}

/**
 * Parses a pairing secret (and optional `&fp=sha256:<64-hex>` / `&pin=sha256:<64-hex>` TLS pin)
 * from a URL string (either `#pair=<secret>` or a full pairing link
 * `https://.../pair?host=<url>&label=<name>#pair=<secret>&fp=sha256:...`) without mutating history.
 */
export function parsePairingInput(rawInput: string, defaultOrigin?: string): ParsedPairingUrlFragment | null {
  const trimmed = rawInput.trim()
  if (!trimmed) return null

  if (/^#pair(?:=|$)/.test(trimmed)) {
    const params = new URLSearchParams(trimmed.slice(1))
    const secret = params.get('pair')?.trim() ?? ''
    if (!secret) return null
    const tlsFingerprint = normalizeTlsFingerprint(params.get('fp') ?? params.get('pin'))
    return {
      secret,
      hostUrl: defaultOrigin ?? null,
      label: null,
      ...(tlsFingerprint ? { tlsFingerprint } : {}),
    }
  }

  try {
    const parsed = new URL(trimmed)
    const hashParams = new URLSearchParams(parsed.hash.replace(/^#/, ''))
    const secret = (hashParams.get('pair') ?? parsed.searchParams.get('pair') ?? '').trim()
    if (!secret) return null
    const explicitHost = parsed.searchParams.get('host')?.trim() || null
    const label = parsed.searchParams.get('label')?.trim() || null
    const hostUrl = explicitHost ?? `${parsed.origin}${parsed.pathname.replace(/\/pair\/?$/, '/')}`
    const tlsFingerprint = normalizeTlsFingerprint(
      hashParams.get('fp') ??
        hashParams.get('pin') ??
        parsed.searchParams.get('fp') ??
        parsed.searchParams.get('pin'),
    )
    return {
      secret,
      hostUrl,
      label,
      ...(tlsFingerprint ? { tlsFingerprint } : {}),
    }
  } catch {
    return null
  }
}

/**
 * Extracts `#pair=<secret>` (and optional `&fp=`/`&pin=` and `?host=`/`?label=`) from `window.location`
 * and IMMEDIATELY scrubs the secret from the URL bar using `history.replaceState`
 * so the pairing secret never leaks via Referer, history, or screenshots.
 */
export function consumeWindowPairingFragment(
  win: Pick<Window, 'location' | 'history'> | undefined = typeof window !== 'undefined' ? window : undefined,
): ParsedPairingUrlFragment | null {
  if (!win) return null
  const rawHash = win.location.hash
  if (!rawHash || !rawHash.includes('pair=')) return null
  const params = new URLSearchParams(rawHash.slice(1))
  const secret = params.get('pair')?.trim() ?? ''
  if (!secret) return null
  const searchParams = new URLSearchParams(win.location.search)
  const tlsFingerprint = normalizeTlsFingerprint(
    params.get('fp') ??
      params.get('pin') ??
      searchParams.get('fp') ??
      searchParams.get('pin'),
  )

  params.delete('pair')
  params.delete('fp')
  params.delete('pin')
  const remainingHash = params.toString()
  const hostParam = searchParams.get('host')?.trim() || null
  const labelParam = searchParams.get('label')?.trim() || null
  if (hostParam) {
    searchParams.delete('host')
    searchParams.delete('label')
  }
  const nextSearch = searchParams.toString()
  const cleanUrl =
    win.location.pathname +
    (nextSearch ? `?${nextSearch}` : '') +
    (remainingHash ? `#${remainingHash}` : '')
  win.history.replaceState(win.history.state, '', cleanUrl)

  return {
    secret,
    hostUrl: hostParam ?? win.location.origin,
    label: labelParam,
    ...(tlsFingerprint ? { tlsFingerprint } : {}),
  }
}
