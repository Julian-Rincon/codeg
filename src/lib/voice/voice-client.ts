// Thin fetch client for the local `phantom-voice` speech backend (STT/TTS).
// This is a SEPARATE local service from the codeg server, but reuses the same
// bearer token the web UI already stores for codeg itself (`codeg_token`) —
// see the contract note in `use-voice-live.ts`. Every call takes an
// AbortSignal so the caller (the voice state machine) can cancel a stale
// request on barge-in / voice-mode close without leaking a pending fetch.

import { getCodegToken } from "@/lib/transport/web-auth"

/** Default local endpoint for the voice backend. Kept as a single constant
 *  (rather than scattering the literal) so a future settings toggle only
 *  needs to change the resolution of this one value. */
export const PHANTOM_VOICE_BASE_URL = "http://127.0.0.1:3091"

export class VoiceServiceError extends Error {
  readonly status?: number
  readonly cause?: unknown
  constructor(message: string, options?: { status?: number; cause?: unknown }) {
    super(message)
    this.name = "VoiceServiceError"
    this.status = options?.status
    this.cause = options?.cause
  }
}

export interface VoiceHealth {
  status: string
  stt: { model: string; device: string }
  tts: { engine: string; voices: { es: string; en: string } }
}

export type VoiceLang = "es" | "en" | "auto"

export interface SttResult {
  text: string
  language: string
  duration_ms: number
  elapsed_ms: number
}

export interface TtsRequest {
  text: string
  lang: "es" | "en"
  voice?: string
  speed?: number
  /** Agent whose voice to use (`agentType`); phantom-voice maps it to a voice. */
  persona?: string
  /** Lets phantom-voice detect conversations in the NEXUS folder. */
  conversationId?: number
}

export interface VoiceClientOptions {
  baseUrl?: string
  signal?: AbortSignal
}

function authHeaders(): Record<string, string> {
  const token = getCodegToken()
  return token ? { Authorization: `Bearer ${token}` } : {}
}

const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "[::1]", "::1"])

/** Where the voice service lives as seen from this page. On the PC itself the
 *  page is served from loopback and the service is at its own port; opened
 *  from another device (the phone, through `tailscale serve`) that loopback
 *  address would point at the phone, so the service is reached through the
 *  same origin under `/voice`, which the tailnet proxy maps to it. */
export function voiceBaseUrlFor(loc: {
  hostname: string
  origin: string
}): string {
  return LOOPBACK_HOSTS.has(loc.hostname)
    ? PHANTOM_VOICE_BASE_URL
    : `${loc.origin}/voice`
}

function resolveBaseUrl(baseUrl?: string): string {
  if (baseUrl) return baseUrl
  if (typeof window === "undefined") return PHANTOM_VOICE_BASE_URL
  return voiceBaseUrlFor(window.location)
}

/** GET /health — used to gate opening voice mode: if this fails, the UI must
 *  show a clear "local voice service isn't running" message, never crash. */
export async function checkVoiceHealth(
  options: VoiceClientOptions = {}
): Promise<VoiceHealth> {
  let res: Response
  try {
    res = await fetch(`${resolveBaseUrl(options.baseUrl)}/health`, {
      method: "GET",
      headers: authHeaders(),
      signal: options.signal,
    })
  } catch (err) {
    throw new VoiceServiceError("Voice service unreachable", { cause: err })
  }
  if (!res.ok) {
    throw new VoiceServiceError(`Voice service health check failed`, {
      status: res.status,
    })
  }
  return (await res.json()) as VoiceHealth
}

/** POST /stt — `audio` must be `audio/webm;codecs=opus` (what
 *  `MediaRecorder` produces by default in Chromium/Brave). */
export async function transcribeAudio(
  audio: Blob,
  options: VoiceClientOptions & { lang?: VoiceLang } = {}
): Promise<SttResult> {
  const url = new URL(`${resolveBaseUrl(options.baseUrl)}/stt`)
  if (options.lang) url.searchParams.set("lang", options.lang)

  let res: Response
  try {
    res = await fetch(url, {
      method: "POST",
      headers: {
        ...authHeaders(),
        "Content-Type": audio.type || "audio/webm;codecs=opus",
      },
      body: audio,
      signal: options.signal,
    })
  } catch (err) {
    throw new VoiceServiceError("Speech-to-text request failed", {
      cause: err,
    })
  }
  if (!res.ok) {
    throw new VoiceServiceError("Speech-to-text request failed", {
      status: res.status,
    })
  }
  return (await res.json()) as SttResult
}

/** POST /tts — returns the raw `audio/wav` body as a Blob, ready for an
 *  `HTMLAudioElement` src via `URL.createObjectURL`. */
export async function synthesizeSpeech(
  request: TtsRequest,
  options: VoiceClientOptions = {}
): Promise<Blob> {
  let res: Response
  try {
    res = await fetch(`${resolveBaseUrl(options.baseUrl)}/tts`, {
      method: "POST",
      headers: {
        ...authHeaders(),
        "Content-Type": "application/json",
      },
      body: JSON.stringify(request),
      signal: options.signal,
    })
  } catch (err) {
    throw new VoiceServiceError("Text-to-speech request failed", {
      cause: err,
    })
  }
  if (!res.ok) {
    throw new VoiceServiceError("Text-to-speech request failed", {
      status: res.status,
    })
  }
  return await res.blob()
}

/** One sentence-sized piece of a streamed synthesis. */
export interface SpeechPhrase {
  blob: Blob
  text: string
  index: number
  count: number
  engine: string
}

function base64ToBlob(b64: string, type: string): Blob {
  const bin = atob(b64)
  const bytes = new Uint8Array(bin.length)
  for (let i = 0; i < bin.length; i += 1) bytes[i] = bin.charCodeAt(i)
  return new Blob([bytes], { type })
}

/** POST /tts/stream — NDJSON, one `audio` line (base64 WAV) per phrase as the
 *  server synthesizes it, then a `done` line. Yields each phrase as soon as
 *  its line is complete so playback can start on the first one. A phrase the
 *  server could not synthesize (`error` line) is skipped, not thrown. */
export async function* synthesizeSpeechStream(
  request: TtsRequest,
  options: VoiceClientOptions = {}
): AsyncGenerator<SpeechPhrase> {
  let res: Response
  try {
    res = await fetch(`${resolveBaseUrl(options.baseUrl)}/tts/stream`, {
      method: "POST",
      headers: {
        ...authHeaders(),
        "Content-Type": "application/json",
      },
      body: JSON.stringify(request),
      signal: options.signal,
    })
  } catch (err) {
    throw new VoiceServiceError("Text-to-speech request failed", {
      cause: err,
    })
  }
  if (!res.ok || !res.body) {
    throw new VoiceServiceError("Text-to-speech request failed", {
      status: res.status,
    })
  }
  const reader = res.body.getReader()
  const decoder = new TextDecoder()
  let buffered = ""
  const parse = (line: string): SpeechPhrase | null => {
    if (!line.trim()) return null
    let msg: {
      type?: string
      wav_b64?: string
      text?: string
      i?: number
      n?: number
      engine?: string
    }
    try {
      msg = JSON.parse(line)
    } catch {
      return null
    }
    if (msg.type !== "audio" || !msg.wav_b64) return null
    return {
      blob: base64ToBlob(msg.wav_b64, "audio/wav"),
      text: msg.text ?? "",
      index: msg.i ?? 0,
      count: msg.n ?? 1,
      engine: msg.engine ?? "",
    }
  }
  try {
    for (;;) {
      const { value, done } = await reader.read()
      if (done) break
      buffered += decoder.decode(value, { stream: true })
      let nl: number
      while ((nl = buffered.indexOf("\n")) >= 0) {
        const phrase = parse(buffered.slice(0, nl))
        buffered = buffered.slice(nl + 1)
        if (phrase) yield phrase
      }
    }
    const last = parse(buffered + decoder.decode())
    if (last) yield last
  } catch (err) {
    if (err instanceof VoiceServiceError) throw err
    throw new VoiceServiceError("Text-to-speech stream interrupted", {
      cause: err,
    })
  } finally {
    void reader.cancel().catch(() => {})
  }
}

/** A queue of audio blobs that fills in the background and is read in order. */
export type SpeechAudioStream = AsyncIterable<Blob>

/** Start synthesizing `request` right away and return its audio as an
 *  in-order stream of blobs. Prefers /tts/stream (first phrase in a second or
 *  two); if the server predates it (404/405) the whole text comes back from
 *  /tts as a single blob. Reading is lazy but fetching is eager, so calling
 *  this early "prefetches" the next sentence while the current one plays.
 *  Errors surface when the consumer reaches them. */
export function streamSpeech(
  request: TtsRequest,
  options: VoiceClientOptions = {}
): SpeechAudioStream {
  const ready: Blob[] = []
  let finished = false
  let failure: unknown = null
  let wake: (() => void) | null = null
  const notify = () => {
    const w = wake
    wake = null
    w?.()
  }
  void (async () => {
    let got = 0
    try {
      for await (const phrase of synthesizeSpeechStream(request, options)) {
        got += 1
        ready.push(phrase.blob)
        notify()
      }
    } catch (err) {
      const old =
        err instanceof VoiceServiceError &&
        (err.status === 404 || err.status === 405)
      if (old && got === 0) {
        try {
          ready.push(await synthesizeSpeech(request, options))
        } catch (err2) {
          failure = err2
        }
      } else {
        failure = err
      }
    } finally {
      finished = true
      notify()
    }
  })()
  return {
    async *[Symbol.asyncIterator]() {
      for (;;) {
        const next = ready.shift()
        if (next) {
          yield next
          continue
        }
        if (finished) {
          if (failure) throw failure
          return
        }
        await new Promise<void>((resolve) => {
          wake = resolve
        })
      }
    },
  }
}

/** Map the app's next-intl locale to the voice backend's TTS language code.
 *  Only `es`/`en` are supported server-side, so every other UI locale falls
 *  back to English (matches the spec: "es -> es, else en"). STT itself
 *  always requests `lang: "auto"` regardless of UI locale — the user may
 *  speak either language and the backend detects it. */
export function resolveTtsLang(locale: string): "es" | "en" {
  return locale.toLowerCase().startsWith("es") ? "es" : "en"
}
