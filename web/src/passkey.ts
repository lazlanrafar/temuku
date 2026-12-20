import { api } from './api'

/** Passkeys through the browser's WebAuthn. The hub takes the public key as SPKI, so this sends no CBOR. */
export const passkeysWork = typeof window !== 'undefined' && 'PublicKeyCredential' in window

const b64 = (b: ArrayBuffer) => btoa(String.fromCharCode(...new Uint8Array(b))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')
const bytes = (s: string) => Uint8Array.from(atob(s.replace(/-/g, '+').replace(/_/g, '/')), (c) => c.charCodeAt(0))

type Challenge = { challenge: string; rp_id: string }

/** Makes a passkey on this device for the logged-in user and adds it to the hub. */
export async function addPasskey(name: string, user: { id: string; username: string }, known: string[]) {
  const c = await api<Challenge>('POST', '/passkeys/challenge')
  const made = (await navigator.credentials.create({
    publicKey: {
      challenge: bytes(c.challenge),
      rp: { id: c.rp_id, name: 'Temuku' },
      user: { id: new TextEncoder().encode(user.id), name: user.username, displayName: user.username },
      pubKeyCredParams: [{ type: 'public-key', alg: -7 }, { type: 'public-key', alg: -8 }],
      authenticatorSelection: { residentKey: 'required', userVerification: 'required' },
      excludeCredentials: known.map((id) => ({ type: 'public-key', id: bytes(id) })),
      attestation: 'none',
      timeout: 120_000,
    },
  }).catch((e: unknown) => {
    if (e instanceof DOMException && e.name === 'NotAllowedError') throw new Error('No passkey was made: the prompt was closed or timed out. Try again.')
    if (e instanceof DOMException && e.name === 'InvalidStateError') throw new Error('This device already holds a passkey for you here.')
    throw e
  })) as PublicKeyCredential | null
  if (!made) return
  const r = made.response as AuthenticatorAttestationResponse
  const key = r.getPublicKey()
  if (!key) throw new Error('This browser cannot hand over the key. Update it, or use another browser.')
  await api('POST', '/passkeys', {
    name,
    id: b64(made.rawId),
    client_data: b64(r.clientDataJSON),
    authenticator_data: b64(r.getAuthenticatorData()),
    public_key: b64(key),
    alg: r.getPublicKeyAlgorithm(),
  })
}

/** Logs in with a passkey of this device or a phone nearby. False when the person closed the prompt. */
export async function passkeyLogin(): Promise<boolean> {
  const c = await api<Challenge>('POST', '/passkey/challenge')
  const got = (await navigator.credentials
    .get({ publicKey: { challenge: bytes(c.challenge), rpId: c.rp_id, userVerification: 'required', timeout: 120_000 } })
    .catch((e: unknown) => {
      if (e instanceof DOMException && e.name === 'NotAllowedError') return null
      throw e
    })) as PublicKeyCredential | null
  if (!got) return false
  const r = got.response as AuthenticatorAssertionResponse
  await api('POST', '/passkey/login', { id: b64(got.rawId), client_data: b64(r.clientDataJSON), authenticator_data: b64(r.authenticatorData), signature: b64(r.signature) })
  return true
}
