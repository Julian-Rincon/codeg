// The voice-live state machine: idle -> listening -> transcribing ->
// thinking -> speaking -> listening (continuous conversation), driven by a
// real mic (VAD) and the local phantom-voice STT/TTS backend.
//
// Decoupled from the composer's send path on purpose: the caller supplies
// `sendText`, which the composer wires to the EXACT SAME `onSend` callback
// Enter/the send button already use (see `message-input.tsx`), so a voice
// turn behaves identically to a typed one (same agent, permissions, history).
// Likewise `liveAssistantText`/`isAgentBusy` are read by the caller from the
// conversation runtime store and passed in, rather than this hook reaching
// into app state itself — keeps it testable and reusable.
//
// Audio levels (`micLevelRef`/`ttsLevelRef`) are exposed as REFS, not React
// state: they update on every animation frame and are meant to be read
// directly by the orb's own rAF loop, not to trigger a React re-render per
// frame.

"use client"

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from "react"
import {
  checkVoiceHealth,
  resolveTtsLang,
  streamSpeech,
  synthesizeSpeech,
  type SpeechAudioStream,
  transcribeAudio,
  type VoiceClientOptions,
} from "@/lib/voice/voice-client"
import {
  computeRms,
  createInitialVadState,
  stepVad,
  type VadEvent,
  type VadState,
} from "@/lib/voice/vad"
import { SentenceChunker } from "@/lib/voice/sentence-chunker"
import {
  SUMMARY_NOTE,
  SpokenBudget,
  loadSpokenSummaryConfig,
} from "@/lib/voice/spoken-summary"
import { shouldSendUtterance } from "@/lib/voice/utterance-filter"

/** Spoken the moment an instruction is accepted, so the user knows it landed
 *  before the agent's first sentence (which can take a while) arrives. */
const ACK_TEXT: Record<"es" | "en", string> = {
  es: "Entendido.",
  en: "Got it.",
}

/** A voice turn the agent never picks up (send failed, nothing to run) must
 *  not leave the overlay "thinking" forever. */
const TURN_START_TIMEOUT_MS = 15_000

/** The recorder runs before speech is detected, so the first syllable is not
 *  lost; while nobody talks it restarts this often to drop the old silence. */
const PREROLL_MAX_MS = 1_000

/** `shouldSendUtterance` measures the clip including its closing silence. */
const UTTERANCE_TAIL_MS = 700

export type VoicePhase =
  | "checking-health"
  | "unavailable"
  | "listening"
  | "transcribing"
  | "thinking"
  | "speaking"

export type VoiceUnavailableReason =
  | "service-unreachable"
  | "mic-permission-denied"

export interface UseVoiceLiveOptions {
  /** App locale (next-intl `useLocale()`). Drives TTS language selection. */
  locale: string
  /** `true` while the active connection has a turn in flight
   *  (`conn.status === "prompting"`). */
  isAgentBusy: boolean
  /** Accumulated plain text of the assistant's current streaming turn ("" when
   *  no turn is live). The hook diffs this against what it already spoke. */
  liveAssistantText: string
  /** A permission/question/plan-approval is blocking the agent. */
  awaitingUserAction: boolean
  /** Deliver transcribed text through the SAME path as typing + Enter. */
  sendText: (text: string) => void
  /** The composer's existing cancel/stop-turn function, if the session has
   *  one. Wired to the explicit "stop" UI action only — barge-in never calls
   *  this automatically. */
  onCancelTurn?: () => void
  /** Spoken in place of a fenced code block ("Code block.", localized). */
  codeBlockNote: string
  /** Spoken once when the agent blocks on a permission/question
   *  ("I need your permission on screen.", localized). */
  permissionCue: string
  /** Override for tests / alternate deployments. */
  baseUrl?: string
  /** Agent of the conversation (`agentType`): picks that agent's voice. */
  persona?: string | null
  /** Conversation id, so a conversation in the NEXUS folder speaks as NEXUS. */
  conversationId?: number | null
}

export interface UseVoiceLiveResult {
  isOpen: boolean
  open: () => void
  close: () => void
  /** Alias for `close`, named for the UI's "end voice mode" control / Esc. */
  endVoiceMode: () => void
  phase: VoicePhase
  /** 0..1, updated every animation frame — read directly, not reactive. */
  micLevelRef: RefObject<number>
  /** 0..1, updated every animation frame — read directly, not reactive. */
  ttsLevelRef: RefObject<number>
  muted: boolean
  toggleMute: () => void
  /** Stop TTS playback/queue immediately; does not end voice mode or cancel
   *  the agent turn. */
  stopSpeaking: () => void
  /** Stop TTS AND cancel the in-flight agent turn (via `onCancelTurn`), when
   *  one is available. */
  cancelTurn: () => void
  lastUserTranscript: string
  /** The sentence currently being spoken (or about to play next). */
  spokenCaption: string
  awaitingUserAction: boolean
  unavailableReason: VoiceUnavailableReason | null
}

interface TtsQueueItem {
  id: string
  text: string
  /** Pre-synthesized single clip (the acknowledgement). */
  blobPromise?: Promise<Blob | null>
  /** Phrases of this sentence, already being fetched from /tts/stream. */
  audio?: SpeechAudioStream
}

async function* singleClip(clip: Promise<Blob | null>): AsyncGenerator<Blob> {
  const blob = await clip
  if (blob) yield blob
}

let ttsIdCounter = 0
function nextTtsId(): string {
  ttsIdCounter += 1
  return `voice-tts-${ttsIdCounter}`
}

function isAbortError(err: unknown): boolean {
  return err instanceof DOMException && err.name === "AbortError"
}

// Scales AnalyserNode RMS (typically well under 1.0 for normal speech) into
// a roomier 0..1 range for visual feedback (orb pulse), rather than the raw
// signal, which tends to only occupy the low end of the range visually.
const MIC_LEVEL_GAIN = 6
const TTS_LEVEL_GAIN = 3.5
const MIC_POLL_FFT_SIZE = 1024
const TTS_POLL_FFT_SIZE = 512

type AudioCtxCtor = typeof AudioContext

function getAudioContextCtor(): AudioCtxCtor | null {
  if (typeof window === "undefined") return null
  return (
    window.AudioContext ||
    (window as unknown as { webkitAudioContext?: AudioCtxCtor })
      .webkitAudioContext ||
    null
  )
}

function pickRecorderMimeType(): string | undefined {
  if (typeof MediaRecorder === "undefined") return undefined
  if (MediaRecorder.isTypeSupported?.("audio/webm;codecs=opus")) {
    return "audio/webm;codecs=opus"
  }
  return undefined
}

let chimeCtx: AudioContext | null = null

/** Two soft rising notes: "your turn". Best effort — no audio, no chime. */
function playListeningChime(): void {
  try {
    const Ctor = getAudioContextCtor()
    if (!Ctor) return
    chimeCtx = chimeCtx ?? new Ctor()
    const ctx = chimeCtx
    const t0 = ctx.currentTime
    for (const [i, freq] of [660, 880].entries()) {
      const osc = ctx.createOscillator()
      const gain = ctx.createGain()
      const start = t0 + i * 0.11
      osc.type = "sine"
      osc.frequency.value = freq
      gain.gain.setValueAtTime(0, start)
      gain.gain.linearRampToValueAtTime(0.06, start + 0.015)
      gain.gain.exponentialRampToValueAtTime(0.0001, start + 0.16)
      osc.connect(gain).connect(ctx.destination)
      osc.start(start)
      osc.stop(start + 0.18)
    }
  } catch {
    // The cue is a nicety; voice mode works without it.
  }
}

export function useVoiceLive(options: UseVoiceLiveOptions): UseVoiceLiveResult {
  const {
    locale,
    isAgentBusy,
    liveAssistantText,
    awaitingUserAction,
    sendText,
    onCancelTurn,
    codeBlockNote,
    permissionCue,
    baseUrl,
    persona = null,
    conversationId = null,
  } = options

  const [isOpen, setIsOpen] = useState(false)
  const [phase, setPhase] = useState<VoicePhase>("checking-health")
  const [muted, setMuted] = useState(false)
  const [lastUserTranscript, setLastUserTranscript] = useState("")
  const [spokenCaption, setSpokenCaption] = useState("")
  const [unavailableReason, setUnavailableReason] =
    useState<VoiceUnavailableReason | null>(null)

  // Mirrors of state/props read from async callbacks and the rAF loop, which
  // would otherwise close over stale values.
  const isOpenRef = useRef(false)
  const phaseRef = useRef<VoicePhase>("checking-health")
  const mutedRef = useRef(false)
  const isAgentBusyRef = useRef(isAgentBusy)
  const localeRef = useRef(locale)
  const voiceIdentityRef = useRef<{
    persona?: string
    conversationId?: number
  }>({})
  const sendTextRef = useRef(sendText)
  const onCancelTurnRef = useRef(onCancelTurn)
  const codeBlockNoteRef = useRef(codeBlockNote)
  const permissionCueRef = useRef(permissionCue)
  const suppressSpeechForTurnRef = useRef(false)
  const prevAwaitingRef = useRef(false)
  const prevBusyRef = useRef(isAgentBusy)
  /** A voice-sent instruction is waiting for (or in) its agent turn. */
  const turnPendingRef = useRef(false)
  const turnStartTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  /** The acknowledgement clip, synthesized once per voice session. */
  const ackBlobRef = useRef<Promise<Blob | null> | null>(null)

  useEffect(() => {
    isAgentBusyRef.current = isAgentBusy
  }, [isAgentBusy])
  useEffect(() => {
    localeRef.current = locale
  }, [locale])
  useEffect(() => {
    voiceIdentityRef.current = {
      ...(persona ? { persona } : {}),
      ...(conversationId != null ? { conversationId } : {}),
    }
  }, [persona, conversationId])
  useEffect(() => {
    sendTextRef.current = sendText
  }, [sendText])
  useEffect(() => {
    onCancelTurnRef.current = onCancelTurn
  }, [onCancelTurn])
  useEffect(() => {
    codeBlockNoteRef.current = codeBlockNote
  }, [codeBlockNote])
  useEffect(() => {
    permissionCueRef.current = permissionCue
  }, [permissionCue])

  const setPhaseState = useCallback((next: VoicePhase) => {
    const prev = phaseRef.current
    phaseRef.current = next
    setPhase(next)
    // Back to listening after Phantom answered: a soft cue, so the user knows
    // it is their turn again without watching the screen.
    if (next === "listening" && (prev === "speaking" || prev === "thinking")) {
      playListeningChime()
    }
  }, [])

  // Mic capture + VAD
  const micStreamRef = useRef<MediaStream | null>(null)
  const audioCtxRef = useRef<AudioContext | null>(null)
  const micAnalyserRef = useRef<AnalyserNode | null>(null)
  const micDataRef = useRef<Float32Array | null>(null)
  const micRafRef = useRef<number | null>(null)
  const vadStateRef = useRef<VadState>(createInitialVadState())
  const micLevelRef = useRef(0)

  // Utterance recording
  const mediaRecorderRef = useRef<MediaRecorder | null>(null)
  const recordedChunksRef = useRef<Blob[]>([])
  const recorderStartedAtRef = useRef(0)
  const sttAbortRef = useRef<AbortController | null>(null)

  // Sentence chunking + TTS playback
  const chunkerRef = useRef<SentenceChunker | null>(null)
  const spokenBudgetRef = useRef<SpokenBudget | null>(null)
  // Aborts every in-flight /tts/stream request: a stale prefetch must not keep
  // the speech server busy once the user barges in or closes voice mode.
  const ttsFetchAbortRef = useRef<AbortController | null>(null)
  const ttsQueueRef = useRef<TtsQueueItem[]>([])
  const ttsRunningRef = useRef(false)
  const ttsAbortRef = useRef<AbortController | null>(null)
  const ttsAudioElRef = useRef<HTMLAudioElement | null>(null)
  const ttsAudioCtxRef = useRef<AudioContext | null>(null)
  const ttsAnalyserRef = useRef<AnalyserNode | null>(null)
  const ttsDataRef = useRef<Float32Array | null>(null)
  const ttsRafRef = useRef<number | null>(null)
  const ttsLevelRef = useRef(0)

  const clientOpts = useCallback(
    (signal?: AbortSignal): VoiceClientOptions => ({ baseUrl, signal }),
    [baseUrl]
  )

  // --- TTS level metering (own rAF loop, paused when nothing is playing) ---
  const stopTtsLevelLoop = useCallback(() => {
    if (ttsRafRef.current != null) {
      cancelAnimationFrame(ttsRafRef.current)
      ttsRafRef.current = null
    }
    ttsLevelRef.current = 0
  }, [])

  const runTtsLevelLoop = useCallback(() => {
    const analyser = ttsAnalyserRef.current
    const data = ttsDataRef.current
    if (!analyser || !data) return
    analyser.getFloatTimeDomainData(data)
    const rms = computeRms(data)
    ttsLevelRef.current = Math.min(1, rms * TTS_LEVEL_GAIN)
    // eslint-disable-next-line react-hooks/immutability -- self-scheduling rAF loop
    ttsRafRef.current = requestAnimationFrame(runTtsLevelLoop)
  }, [])

  const ensureTtsAudioGraph = useCallback((): HTMLAudioElement | null => {
    if (ttsAudioElRef.current) return ttsAudioElRef.current
    if (typeof Audio === "undefined") return null
    const audioEl = new Audio()
    ttsAudioElRef.current = audioEl
    const Ctor = getAudioContextCtor()
    if (!Ctor) return audioEl
    try {
      const ctx = ttsAudioCtxRef.current ?? new Ctor()
      ttsAudioCtxRef.current = ctx
      // A given <audio> element can only ever be wrapped by ONE
      // MediaElementAudioSourceNode — the element is created once and reused
      // across the whole voice session (src is swapped per clip) precisely
      // so this only runs once.
      const source = ctx.createMediaElementSource(audioEl)
      const analyser = ctx.createAnalyser()
      analyser.fftSize = TTS_POLL_FFT_SIZE
      source.connect(analyser)
      analyser.connect(ctx.destination)
      ttsAnalyserRef.current = analyser
      ttsDataRef.current = new Float32Array(analyser.fftSize)
    } catch {
      // Web Audio graph is a progressive enhancement for the orb's level
      // meter; playback itself (below) doesn't depend on it.
    }
    return audioEl
  }, [])

  const playBlob = useCallback(
    (blob: Blob, signal: AbortSignal): Promise<void> => {
      const audioEl = ensureTtsAudioGraph()
      if (!audioEl) return Promise.resolve()
      const url = URL.createObjectURL(blob)
      audioEl.src = url
      runTtsLevelLoop()
      return new Promise((resolve) => {
        let settled = false
        const finish = () => {
          if (settled) return
          settled = true
          audioEl.removeEventListener("ended", onEnded)
          audioEl.removeEventListener("error", onEnded)
          signal.removeEventListener("abort", onAbort)
          URL.revokeObjectURL(url)
          stopTtsLevelLoop()
          resolve()
        }
        const onEnded = () => finish()
        const onAbort = () => {
          audioEl.pause()
          finish()
        }
        audioEl.addEventListener("ended", onEnded)
        audioEl.addEventListener("error", onEnded)
        signal.addEventListener("abort", onAbort)
        void audioEl.play().catch(() => finish())
      })
    },
    [ensureTtsAudioGraph, runTtsLevelLoop, stopTtsLevelLoop]
  )

  const stopSpeakingInternal = useCallback(() => {
    ttsAbortRef.current?.abort()
    ttsFetchAbortRef.current?.abort()
    ttsFetchAbortRef.current = null
    ttsQueueRef.current = []
    const audioEl = ttsAudioElRef.current
    if (audioEl) {
      audioEl.pause()
      audioEl.removeAttribute("src")
    }
    stopTtsLevelLoop()
    setSpokenCaption("")
  }, [stopTtsLevelLoop])

  const startSentenceAudio = useCallback(
    (text: string): SpeechAudioStream => {
      if (!ttsFetchAbortRef.current) {
        ttsFetchAbortRef.current = new AbortController()
      }
      return streamSpeech(
        {
          text,
          lang: resolveTtsLang(localeRef.current),
          ...voiceIdentityRef.current,
        },
        clientOpts(ttsFetchAbortRef.current.signal)
      )
    },
    [clientOpts]
  )

  /** Start fetching the next two queued sentences while the current one plays
   *  (the server synthesizes streams one at a time, in arrival order). */
  const prefetchUpcoming = useCallback(() => {
    for (const next of ttsQueueRef.current.slice(0, 2)) {
      if (!next.audio && !next.blobPromise) {
        next.audio = startSentenceAudio(next.text)
      }
    }
  }, [startSentenceAudio])

  const runTtsQueue = useCallback(async () => {
    if (ttsRunningRef.current) return
    ttsRunningRef.current = true
    try {
      while (ttsQueueRef.current.length > 0) {
        if (mutedRef.current || suppressSpeechForTurnRef.current) {
          ttsQueueRef.current = []
          break
        }
        const item = ttsQueueRef.current[0]
        setSpokenCaption(item.text)
        setPhaseState("speaking")
        const controller = new AbortController()
        ttsAbortRef.current = controller
        const source: SpeechAudioStream =
          item.audio ??
          (item.blobPromise
            ? singleClip(item.blobPromise)
            : startSentenceAudio(item.text))
        // Drop the item we are about to speak, then kick off the next
        // prefetches so they are ready by the time THIS sentence finishes.
        ttsQueueRef.current = ttsQueueRef.current.slice(1)
        prefetchUpcoming()
        try {
          // Each phrase plays as soon as it arrives; the rest keep coming.
          for await (const blob of source) {
            if (controller.signal.aborted) break
            await playBlob(blob, controller.signal)
            if (controller.signal.aborted) break
          }
        } catch {
          // synth failed for this sentence: skip, try the next
        }
        if (controller.signal.aborted) break
      }
    } finally {
      ttsRunningRef.current = false
      if (isOpenRef.current && !suppressSpeechForTurnRef.current) {
        if (ttsQueueRef.current.length === 0) {
          setPhaseState(
            isAgentBusyRef.current || turnPendingRef.current
              ? "thinking"
              : "listening"
          )
          setSpokenCaption("")
        }
      }
    }
  }, [playBlob, prefetchUpcoming, setPhaseState, startSentenceAudio])

  const enqueueSentence = useCallback(
    (text: string, blobPromise?: Promise<Blob | null>) => {
      const trimmed = text.trim()
      if (!trimmed) return
      ttsQueueRef.current = [
        ...ttsQueueRef.current,
        { id: nextTtsId(), text: trimmed, blobPromise },
      ]
      prefetchUpcoming()
      void runTtsQueue()
    },
    [prefetchUpcoming, runTtsQueue]
  )

  const clearTurnPending = useCallback(() => {
    turnPendingRef.current = false
    if (turnStartTimerRef.current != null) {
      clearTimeout(turnStartTimerRef.current)
      turnStartTimerRef.current = null
    }
  }, [])

  const markTurnPending = useCallback(() => {
    clearTurnPending()
    turnPendingRef.current = true
    turnStartTimerRef.current = setTimeout(() => {
      turnStartTimerRef.current = null
      if (!turnPendingRef.current || isAgentBusyRef.current) return
      turnPendingRef.current = false
      if (
        isOpenRef.current &&
        phaseRef.current === "thinking" &&
        !ttsRunningRef.current
      ) {
        setPhaseState("listening")
      }
    }, TURN_START_TIMEOUT_MS)
  }, [clearTurnPending, setPhaseState])

  // --- Utterance recording (one MediaRecorder per utterance, started early) ---
  const startRecordingUtterance = useCallback(() => {
    const stream = micStreamRef.current
    if (!stream || typeof MediaRecorder === "undefined") return
    try {
      const mimeType = pickRecorderMimeType()
      const recorder = mimeType
        ? new MediaRecorder(stream, { mimeType })
        : new MediaRecorder(stream)
      // Per recorder: a stopped one delivers its data after the next started.
      const chunks: Blob[] = []
      recordedChunksRef.current = chunks
      recorder.ondataavailable = (e: BlobEvent) => {
        if (e.data.size > 0) chunks.push(e.data)
      }
      mediaRecorderRef.current = recorder
      recorderStartedAtRef.current = performance.now()
      recorder.start()
    } catch {
      // Recorder failed to start (unsupported format, device gone mid-call
      // etc.) — the VAD keeps running and simply won't capture this
      // utterance; the user can just speak again.
    }
  }, [])

  const transcribeUtterance = useCallback(
    async (blob: Blob, speechMs: number) => {
      // While Phantom is thinking or speaking the overlay keeps showing that;
      // only an utterance that turns out to be real speech interrupts it.
      const prevPhase = phaseRef.current
      const agentBusy =
        prevPhase === "thinking" ||
        prevPhase === "speaking" ||
        ttsQueueRef.current.length > 0
      if (!agentBusy) setPhaseState("transcribing")
      const controller = new AbortController()
      sttAbortRef.current = controller
      try {
        const result = await transcribeAudio(blob, {
          lang: "auto",
          ...clientOpts(controller.signal),
        })
        const text = result.text.trim()
        if (!isOpenRef.current) return
        const real = shouldSendUtterance({
          text,
          language: result.language ?? "",
          durationMs: speechMs + UTTERANCE_TAIL_MS,
          agentBusy,
          expectedLang: resolveTtsLang(localeRef.current),
        })
        if (!real) {
          // Noise, an echo of our own voice or a Whisper hallucination: drop
          // it and carry on with whatever was happening.
          if (!agentBusy) setPhaseState("listening")
          return
        }
        // Barge-in, only now that we know the user really spoke.
        if (agentBusy) stopSpeakingInternal()
        setLastUserTranscript(text)
        chunkerRef.current = new SentenceChunker({
          codeBlockNote: codeBlockNoteRef.current,
        })
        spokenBudgetRef.current = new SpokenBudget(loadSpokenSummaryConfig())
        suppressSpeechForTurnRef.current = false
        setSpokenCaption("")
        setPhaseState("thinking")
        markTurnPending()
        sendTextRef.current(text)
        enqueueSentence(
          ACK_TEXT[resolveTtsLang(localeRef.current)],
          ackBlobRef.current ?? undefined
        )
      } catch (err) {
        if (isAbortError(err)) return
        if (isOpenRef.current && !agentBusy) setPhaseState("listening")
      }
    },
    [
      clientOpts,
      enqueueSentence,
      markTurnPending,
      setPhaseState,
      stopSpeakingInternal,
    ]
  )

  /** Stop the current recorder; transcribe its clip when `speechMs` is given,
   *  drop it otherwise. */
  const stopRecordingUtterance = useCallback(
    (speechMs?: number) => {
      const recorder = mediaRecorderRef.current
      mediaRecorderRef.current = null
      if (!recorder || recorder.state === "inactive") return
      const chunks = recordedChunksRef.current
      recorder.onstop = () => {
        if (speechMs == null) return
        const blob = new Blob(chunks, {
          type: recorder.mimeType || "audio/webm;codecs=opus",
        })
        if (blob.size > 0) void transcribeUtterance(blob, speechMs)
      }
      try {
        recorder.stop()
      } catch {
        // Already stopped/inactive — nothing to clean up.
      }
    },
    [transcribeUtterance]
  )

  const handleVadEvent = useCallback(
    (event: VadEvent) => {
      if (!event) return
      // Nothing to do on speech-start: the recorder is already running.
      // Barge-in waits for the transcript (transcribeUtterance): stopping on
      // raw energy let a cough, the keyboard or our own voice from the
      // speakers silence a reply before it was heard.
      if (event.type === "speech-end") {
        stopRecordingUtterance(event.durationMs)
      } else if (event.type === "speech-rejected") {
        stopRecordingUtterance()
      }
    },
    [stopRecordingUtterance]
  )

  // --- Mic level + VAD poll loop ---
  const runMicLoop = useCallback(() => {
    const analyser = micAnalyserRef.current
    const data = micDataRef.current
    if (!analyser || !data) return
    analyser.getFloatTimeDomainData(data)
    const rms = computeRms(data)
    if (mutedRef.current) {
      micLevelRef.current = 0
      // Nothing said while muted may be kept or sent.
      stopRecordingUtterance()
      vadStateRef.current = {
        ...createInitialVadState(),
        noiseFloor: vadStateRef.current.noiseFloor,
      }
    } else {
      micLevelRef.current = Math.min(1, rms * MIC_LEVEL_GAIN)
      const now = performance.now()
      const { state, event } = stepVad(vadStateRef.current, rms, now)
      vadStateRef.current = state
      handleVadEvent(event)
      const stale = now - recorderStartedAtRef.current >= PREROLL_MAX_MS
      if (state.phase === "idle" && stale) stopRecordingUtterance()
      if (!mediaRecorderRef.current) startRecordingUtterance()
    }
    // eslint-disable-next-line react-hooks/immutability -- self-scheduling rAF loop
    micRafRef.current = requestAnimationFrame(runMicLoop)
  }, [handleVadEvent, startRecordingUtterance, stopRecordingUtterance])

  const startMic = useCallback(async () => {
    // Echo cancellation keeps Phantom's own voice out of the VAD; noise
    // suppression and AGC keep keyboard clicks from reading as speech.
    const stream = await navigator.mediaDevices.getUserMedia({
      audio: {
        echoCancellation: true,
        noiseSuppression: true,
        autoGainControl: true,
      },
    })
    micStreamRef.current = stream
    const Ctor = getAudioContextCtor()
    if (Ctor) {
      const ctx = audioCtxRef.current ?? new Ctor()
      if (ctx.state === "suspended") await ctx.resume().catch(() => {})
      audioCtxRef.current = ctx
      const source = ctx.createMediaStreamSource(stream)
      const analyser = ctx.createAnalyser()
      analyser.fftSize = MIC_POLL_FFT_SIZE
      source.connect(analyser)
      micAnalyserRef.current = analyser
      micDataRef.current = new Float32Array(analyser.fftSize)
    }
    vadStateRef.current = createInitialVadState()
    chunkerRef.current = new SentenceChunker({
      codeBlockNote: codeBlockNoteRef.current,
    })
    spokenBudgetRef.current = new SpokenBudget(loadSpokenSummaryConfig())
    suppressSpeechForTurnRef.current = false
    micRafRef.current = requestAnimationFrame(runMicLoop)
  }, [runMicLoop])

  const teardown = useCallback(() => {
    if (micRafRef.current != null) cancelAnimationFrame(micRafRef.current)
    micRafRef.current = null
    stopTtsLevelLoop()
    if (
      mediaRecorderRef.current &&
      mediaRecorderRef.current.state !== "inactive"
    ) {
      mediaRecorderRef.current.onstop = null
      try {
        mediaRecorderRef.current.stop()
      } catch {
        // Already stopped.
      }
    }
    mediaRecorderRef.current = null
    recordedChunksRef.current = []
    micStreamRef.current?.getTracks().forEach((track) => track.stop())
    micStreamRef.current = null
    micAnalyserRef.current = null
    micDataRef.current = null
    sttAbortRef.current?.abort()
    ttsAbortRef.current?.abort()
    ttsFetchAbortRef.current?.abort()
    ttsFetchAbortRef.current = null
    ttsQueueRef.current = []
    const audioEl = ttsAudioElRef.current
    if (audioEl) {
      audioEl.pause()
      audioEl.removeAttribute("src")
    }
    micLevelRef.current = 0
    ttsLevelRef.current = 0
    suppressSpeechForTurnRef.current = false
    chunkerRef.current = null
    spokenBudgetRef.current = null
    clearTurnPending()
  }, [clearTurnPending, stopTtsLevelLoop])

  const open = useCallback(() => {
    if (isOpenRef.current) return
    isOpenRef.current = true
    setIsOpen(true)
    setUnavailableReason(null)
    setLastUserTranscript("")
    setSpokenCaption("")
    setPhaseState("checking-health")

    void (async () => {
      try {
        await checkVoiceHealth(clientOpts())
      } catch {
        if (!isOpenRef.current) return
        setUnavailableReason("service-unreachable")
        setPhaseState("unavailable")
        return
      }
      try {
        await startMic()
      } catch {
        if (!isOpenRef.current) return
        setUnavailableReason("mic-permission-denied")
        setPhaseState("unavailable")
        return
      }
      if (!isOpenRef.current) return
      ackBlobRef.current = synthesizeSpeech(
        {
          text: ACK_TEXT[resolveTtsLang(localeRef.current)],
          lang: resolveTtsLang(localeRef.current),
          ...voiceIdentityRef.current,
        },
        clientOpts()
      ).catch(() => null)
      setPhaseState("listening")
    })()
  }, [clientOpts, setPhaseState, startMic])

  const close = useCallback(() => {
    if (!isOpenRef.current) {
      setIsOpen(false)
      return
    }
    isOpenRef.current = false
    teardown()
    setIsOpen(false)
    setPhaseState("checking-health")
  }, [setPhaseState, teardown])

  const toggleMute = useCallback(() => {
    mutedRef.current = !mutedRef.current
    setMuted(mutedRef.current)
    if (mutedRef.current) micLevelRef.current = 0
  }, [])

  const stopSpeaking = useCallback(() => {
    stopSpeakingInternal()
    suppressSpeechForTurnRef.current = true
    if (isOpenRef.current) setPhaseState("listening")
  }, [setPhaseState, stopSpeakingInternal])

  /** Explicit "stop" UI action: stops TTS AND cancels the in-flight agent
   *  turn via the composer's existing cancel function, when one is wired.
   *  Unlike barge-in (which only stops playback), this is a deliberate user
   *  action — safe to actually interrupt the agent. */
  const cancelTurn = useCallback(() => {
    stopSpeakingInternal()
    suppressSpeechForTurnRef.current = true
    onCancelTurnRef.current?.()
    if (isOpenRef.current) setPhaseState("listening")
  }, [setPhaseState, stopSpeakingInternal])

  // Feed the sentence chunker as the assistant's turn streams in.
  useEffect(() => {
    if (!isOpen) return
    if (suppressSpeechForTurnRef.current) return
    if (phaseRef.current !== "thinking" && phaseRef.current !== "speaking") {
      return
    }
    const chunker = chunkerRef.current
    if (!chunker) return
    const budget = spokenBudgetRef.current
    for (const sentence of chunker.push(liveAssistantText)) {
      // A long reply is spoken as a short summary (its first sentences); the
      // detail stays written. `take` also drops markup that sounds bad aloud.
      const spoken = budget ? budget.take(sentence) : sentence
      if (spoken) enqueueSentence(spoken)
    }
  }, [isOpen, liveAssistantText, enqueueSentence])

  // Flush the trailing sentence fragment when the agent's turn ends.
  useEffect(() => {
    if (!prevBusyRef.current && isAgentBusy) clearTurnPending()
    if (prevBusyRef.current && !isAgentBusy && isOpenRef.current) {
      if (!suppressSpeechForTurnRef.current) {
        const budget = spokenBudgetRef.current
        const tail = chunkerRef.current?.flush() ?? null
        const spokenTail = tail ? (budget ? budget.take(tail) : tail) : null
        if (spokenTail) enqueueSentence(spokenTail)
        if (budget?.truncated) {
          enqueueSentence(SUMMARY_NOTE[resolveTtsLang(localeRef.current)])
          budget.reset()
        } else if (
          !spokenTail &&
          ttsQueueRef.current.length === 0 &&
          !ttsRunningRef.current
        ) {
          setPhaseState("listening")
        }
      }
    }
    prevBusyRef.current = isAgentBusy
  }, [isAgentBusy, clearTurnPending, enqueueSentence, setPhaseState])

  // Speak the permission/question cue once per rising edge.
  useEffect(() => {
    if (!isOpen) return
    if (awaitingUserAction && !prevAwaitingRef.current) {
      enqueueSentence(permissionCueRef.current)
    }
    prevAwaitingRef.current = awaitingUserAction
  }, [isOpen, awaitingUserAction, enqueueSentence])

  // Full teardown on unmount (e.g. the composer/tab closes with voice mode
  // still open).
  useEffect(() => {
    return () => {
      if (isOpenRef.current) teardown()
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- teardown-only cleanup, intentionally runs once
  }, [])

  return useMemo(
    () => ({
      isOpen,
      open,
      close,
      endVoiceMode: close,
      phase,
      micLevelRef,
      ttsLevelRef,
      muted,
      toggleMute,
      stopSpeaking,
      cancelTurn,
      lastUserTranscript,
      spokenCaption,
      awaitingUserAction,
      unavailableReason,
    }),
    [
      isOpen,
      open,
      close,
      phase,
      muted,
      toggleMute,
      stopSpeaking,
      cancelTurn,
      lastUserTranscript,
      spokenCaption,
      awaitingUserAction,
      unavailableReason,
    ]
  )
}
