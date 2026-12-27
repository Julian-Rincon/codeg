// "Listen" for a finished reply: read a written answer aloud with the voice of
// the agent that wrote it, outside voice mode. The text is cut into sentence
// groups small enough for the cloned-voice engine (which caps a request at
// ~600 characters), synthesized one ahead of playback, and played in order.
// One reading at a time app-wide: starting another stops the current one.

import { SentenceChunker } from "@/lib/voice/sentence-chunker"
import { synthesizeSpeech, type TtsRequest } from "@/lib/voice/voice-client"

export type ReadAloudState = "idle" | "loading" | "playing" | "error"

/** Below the 600-char cap of the cloned-voice engine, with room for the
 *  server-side normalization that lengthens technical terms. */
const DEFAULT_MAX = 400

interface SplitOptions {
  max?: number
  codeBlockNote?: string
}

function hardSplit(sentence: string, max: number): string[] {
  const out: string[] = []
  let cur = ""
  for (const word of sentence.split(/\s+/)) {
    if (!word) continue
    if (cur && cur.length + 1 + word.length > max) {
      out.push(cur)
      cur = ""
    }
    cur = cur ? `${cur} ${word}` : word.slice(0, max)
  }
  if (cur) out.push(cur)
  return out
}

/** Sentence groups of at most `max` characters, code blocks replaced by a note. */
export function splitForSpeech(
  text: string,
  { max = DEFAULT_MAX, codeBlockNote }: SplitOptions = {}
): string[] {
  const chunker = new SentenceChunker({ codeBlockNote })
  const sentences = [...chunker.push(text)]
  const tail = chunker.flush()
  if (tail) sentences.push(tail)

  const chunks: string[] = []
  let cur = ""
  for (const raw of sentences) {
    const sentence = raw.trim()
    if (!sentence) continue
    for (const piece of sentence.length > max
      ? hardSplit(sentence, max)
      : [sentence]) {
      if (cur && cur.length + 1 + piece.length > max) {
        chunks.push(cur)
        cur = ""
      }
      cur = cur ? `${cur} ${piece}` : piece
    }
  }
  if (cur) chunks.push(cur)
  return chunks
}

export interface ReadAloudOptions extends SplitOptions {
  lang: TtsRequest["lang"]
  persona?: string | null
  conversationId?: number | null
}

interface ReadAloudDeps {
  synthesize: (req: TtsRequest) => Promise<Blob>
  createAudio: () => HTMLAudioElement
  createUrl: (blob: Blob) => string
  revokeUrl: (url: string) => void
}

/** Audio that stops advancing without ending or failing is given up on. */
const STALL_MS = 8000
const STALL_CHECK_MS = 1000
/** A synthesis that never answers must not hold the rest of the reading. */
const SYNTH_TIMEOUT_MS = 120_000

function withTimeout<T>(work: Promise<T>, ms: number): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("synthesis timeout")), ms)
    work.then(resolve, reject).finally(() => clearTimeout(timer))
  })
}

/** Identifies a reading across mounts of its button: the message list is
 *  virtualized, so the button goes away while its reply is still being read. */
export function readingKey(
  text: string,
  conversationId?: number | null
): string {
  return `${conversationId ?? ""}:${text}`
}

export function createReadAloud(deps: ReadAloudDeps) {
  let generation = 0
  let current: HTMLAudioElement | null = null
  let finishCurrent: (() => void) | null = null
  let notifyCurrent: ((state: ReadAloudState) => void) | null = null
  let reading: {
    key: string
    conversationId: number | null
    state: ReadAloudState
  } | null = null
  const listeners = new Set<() => void>()

  function setReading(next: typeof reading) {
    reading = next
    for (const listener of listeners) listener()
  }

  function stop() {
    generation++
    current?.pause()
    current = null
    finishCurrent?.()
    finishCurrent = null
    // The reading being cut off must not stay "playing" in its button.
    notifyCurrent?.("idle")
    notifyCurrent = null
    if (reading) setReading(null)
  }

  /** Stop only if what is being read belongs to this conversation. */
  function stopConversation(conversationId?: number | null) {
    if (reading && reading.conversationId === (conversationId ?? null)) stop()
  }

  function subscribe(listener: () => void) {
    listeners.add(listener)
    return () => {
      listeners.delete(listener)
    }
  }

  function stateOf(key: string): ReadAloudState {
    return reading?.key === key ? reading.state : "idle"
  }

  /** Resolves true when the chunk was heard to its end. */
  function playBlob(blob: Blob, isLive: () => boolean): Promise<boolean> {
    return new Promise((resolve) => {
      if (!isLive()) return resolve(false)
      const url = deps.createUrl(blob)
      const audio = deps.createAudio()
      current = audio
      let lastTime = -1
      let stalledMs = 0
      const finish = (heard: boolean) => {
        clearInterval(watchdog)
        audio.onended = null
        audio.onerror = null
        finishCurrent = null
        deps.revokeUrl(url)
        resolve(heard)
      }
      const watchdog = setInterval(() => {
        if (audio.paused || audio.currentTime !== lastTime) {
          lastTime = audio.currentTime
          stalledMs = 0
          return
        }
        stalledMs += STALL_CHECK_MS
        if (stalledMs < STALL_MS) return
        audio.pause()
        finish(false)
      }, STALL_CHECK_MS)
      finishCurrent = () => finish(false)
      audio.onended = () => finish(true)
      audio.onerror = () => finish(false)
      audio.src = url
      audio.play().catch(() => finish(false))
    })
  }

  /** One retry, then null: a lost chunk must not take the rest with it. */
  async function synthesizeChunk(
    req: TtsRequest,
    isLive: () => boolean
  ): Promise<Blob | null> {
    for (let attempt = 0; attempt < 2 && isLive(); attempt++) {
      try {
        return await withTimeout(deps.synthesize(req), SYNTH_TIMEOUT_MS)
      } catch {
        // Retried once; the caller skips the chunk after that.
      }
    }
    return null
  }

  async function play(
    text: string,
    options: ReadAloudOptions,
    onState: (state: ReadAloudState) => void = () => {}
  ): Promise<void> {
    stop()
    const mine = ++generation
    const isLive = () => mine === generation
    const conversationId = options.conversationId ?? null
    const key = readingKey(text, conversationId)
    const report = (state: ReadAloudState) => {
      setReading({ key, conversationId, state })
      onState(state)
    }
    const chunks = splitForSpeech(text, options)
    if (chunks.length === 0) return onState("idle")
    notifyCurrent = onState

    const synthesize = (chunk: string) =>
      synthesizeChunk(
        {
          text: chunk,
          lang: options.lang,
          ...(options.persona ? { persona: options.persona } : {}),
          ...(options.conversationId != null
            ? { conversationId: options.conversationId }
            : {}),
        },
        isLive
      )

    report("loading")
    let heard = 0
    let next = synthesize(chunks[0])
    for (let i = 0; i < chunks.length; i++) {
      const blob = await next
      if (!isLive()) return
      // Synthesize the following chunk while this one plays.
      if (i + 1 < chunks.length) next = synthesize(chunks[i + 1])
      if (!blob) {
        // Nothing has worked yet: the service is down, do not try them all.
        if (heard === 0) break
        continue
      }
      report("playing")
      if (await playBlob(blob, isLive)) heard++
      if (!isLive()) return
    }
    current = null
    notifyCurrent = null
    report(heard > 0 ? "idle" : "error")
  }

  return { play, stop, stopConversation, subscribe, stateOf }
}

/** App-wide reader backed by phantom-voice. */
export const readAloud = createReadAloud({
  synthesize: (req) => synthesizeSpeech(req),
  createAudio: () => new Audio(),
  createUrl: (blob) => URL.createObjectURL(blob),
  revokeUrl: (url) => URL.revokeObjectURL(url),
})
