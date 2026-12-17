import { act, renderHook, waitFor } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { useVoiceLive } from "./use-voice-live"

const mockCheckVoiceHealth = vi.fn()
const mockTranscribeAudio = vi.fn()
const mockSynthesizeSpeech = vi.fn()

vi.mock("@/lib/voice/voice-client", async () => {
  const actual = await vi.importActual<
    typeof import("@/lib/voice/voice-client")
  >("@/lib/voice/voice-client")
  return {
    ...actual,
    checkVoiceHealth: (...args: unknown[]) => mockCheckVoiceHealth(...args),
    transcribeAudio: (...args: unknown[]) => mockTranscribeAudio(...args),
    synthesizeSpeech: (...args: unknown[]) => mockSynthesizeSpeech(...args),
    // Eager like the real one: the request starts when the stream is created.
    streamSpeech: (...args: unknown[]) => {
      const clip = Promise.resolve(mockSynthesizeSpeech(...args)).catch(
        () => null
      )
      return {
        async *[Symbol.asyncIterator]() {
          const blob = await clip
          if (blob) yield blob
        },
      }
    },
  }
})

// --- Controllable browser API mocks ---------------------------------------

/** Shared amplitude the mock AnalyserNode reports on the NEXT frame pump —
 *  lets a test drive the VAD deterministically without a real mic. */
let mockAnalyserAmplitude = 0

class MockAnalyserNode {
  fftSize = 1024
  connect() {}
  getFloatTimeDomainData(arr: Float32Array) {
    arr.fill(mockAnalyserAmplitude)
  }
}

class MockAudioContext {
  state = "running"
  destination = {}
  createMediaStreamSource() {
    return { connect: () => {} }
  }
  createMediaElementSource() {
    return { connect: () => {} }
  }
  createAnalyser() {
    return new MockAnalyserNode()
  }
  resume() {
    return Promise.resolve()
  }
}

class MockAudioElement {
  src = ""
  private listeners: Record<string, Array<() => void>> = {}
  addEventListener(type: string, cb: () => void) {
    ;(this.listeners[type] ??= []).push(cb)
  }
  removeEventListener(type: string, cb: () => void) {
    this.listeners[type] = (this.listeners[type] ?? []).filter((l) => l !== cb)
  }
  removeAttribute() {
    this.src = ""
  }
  pause() {}
  play() {
    // Auto-"end" playback on the next microtask so queue-draining tests
    // don't hang waiting for a real audio element.
    queueMicrotask(() => this.listeners.ended?.forEach((cb) => cb()))
    return Promise.resolve()
  }
}

class MockMediaRecorder {
  static isTypeSupported() {
    return true
  }
  state: "inactive" | "recording" = "inactive"
  mimeType = "audio/webm;codecs=opus"
  ondataavailable: ((e: { data: Blob }) => void) | null = null
  onstop: (() => void) | null = null
  static instances: MockMediaRecorder[] = []
  start() {
    this.state = "recording"
    MockMediaRecorder.instances.push(this)
  }
  stop() {
    this.state = "inactive"
    this.ondataavailable?.({
      data: new Blob(["fake-audio"], { type: "audio/webm;codecs=opus" }),
    })
    this.onstop?.()
  }
}

// Every pending frame callback by id: the hook runs the mic loop and, while
// it speaks, a separate TTS level loop at the same time.
let rafCallbacks = new Map<number, FrameRequestCallback>()
let rafId = 0
let clockMs = 0

function pumpFrame(amplitude: number, advanceMs: number) {
  mockAnalyserAmplitude = amplitude
  clockMs += advanceMs
  const pending = [...rafCallbacks.values()]
  rafCallbacks = new Map()
  for (const cb of pending) cb(clockMs)
}

function baseOptions(
  overrides: Partial<Parameters<typeof useVoiceLive>[0]> = {}
) {
  return {
    locale: "en",
    isAgentBusy: false,
    liveAssistantText: "",
    awaitingUserAction: false,
    sendText: vi.fn(),
    codeBlockNote: "Code block.",
    permissionCue: "I need your permission on screen.",
    ...overrides,
  }
}

beforeEach(() => {
  mockAnalyserAmplitude = 0
  MockMediaRecorder.instances = []
  rafCallbacks = new Map()
  rafId = 0
  clockMs = 0
  // jsdom doesn't implement the Blob URL registry; the hook only needs a
  // unique-ish string to assign as the mock <audio>'s `src`.
  URL.createObjectURL ??= vi.fn(() => "blob:mock-url")
  URL.revokeObjectURL ??= vi.fn()
  mockCheckVoiceHealth.mockReset().mockResolvedValue({
    status: "ok",
    stt: { model: "m", device: "cpu" },
    tts: { engine: "e", voices: { es: "es", en: "en" } },
  })
  mockTranscribeAudio.mockReset().mockResolvedValue({
    text: "what is on my screen",
    language: "en",
    duration_ms: 1500,
    elapsed_ms: 100,
  })
  mockSynthesizeSpeech
    .mockReset()
    .mockResolvedValue(new Blob(["wav"], { type: "audio/wav" }))

  vi.stubGlobal("navigator", {
    mediaDevices: {
      getUserMedia: vi.fn().mockResolvedValue({
        getTracks: () => [{ stop: vi.fn() }],
      }),
    },
  })
  vi.stubGlobal("AudioContext", MockAudioContext)
  vi.stubGlobal("Audio", MockAudioElement)
  vi.stubGlobal("MediaRecorder", MockMediaRecorder)
  vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback): number => {
    rafCallbacks.set(rafId + 1, cb)
    rafId += 1
    return rafId
  })
  vi.stubGlobal("cancelAnimationFrame", (id: number) => {
    rafCallbacks.delete(id)
  })
  vi.spyOn(performance, "now").mockImplementation(() => clockMs)
})

afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe("useVoiceLive — availability gating", () => {
  it("goes to unavailable/service-unreachable when the health check fails", async () => {
    mockCheckVoiceHealth.mockRejectedValue(new Error("offline"))
    const { result } = renderHook(() => useVoiceLive(baseOptions()))

    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("unavailable"))
    expect(result.current.unavailableReason).toBe("service-unreachable")
  })

  it("goes to unavailable/mic-permission-denied when getUserMedia is rejected", async () => {
    vi.stubGlobal("navigator", {
      mediaDevices: {
        getUserMedia: vi.fn().mockRejectedValue(new Error("denied")),
      },
    })
    const { result } = renderHook(() => useVoiceLive(baseOptions()))

    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("unavailable"))
    expect(result.current.unavailableReason).toBe("mic-permission-denied")
  })

  it("reaches listening once health + mic both succeed", async () => {
    const { result } = renderHook(() => useVoiceLive(baseOptions()))

    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("listening"))
    expect(result.current.isOpen).toBe(true)
  })
})

describe("useVoiceLive — open/close lifecycle", () => {
  it("stops mic tracks and resets phase on close", async () => {
    const stopTrack = vi.fn()
    vi.stubGlobal("navigator", {
      mediaDevices: {
        getUserMedia: vi
          .fn()
          .mockResolvedValue({ getTracks: () => [{ stop: stopTrack }] }),
      },
    })
    const { result } = renderHook(() => useVoiceLive(baseOptions()))

    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("listening"))

    act(() => result.current.close())
    expect(result.current.isOpen).toBe(false)
    expect(stopTrack).toHaveBeenCalled()
  })

  it("toggleMute flips the muted flag", async () => {
    const { result } = renderHook(() => useVoiceLive(baseOptions()))
    expect(result.current.muted).toBe(false)
    act(() => result.current.toggleMute())
    expect(result.current.muted).toBe(true)
    act(() => result.current.toggleMute())
    expect(result.current.muted).toBe(false)
  })
})

describe("useVoiceLive — full utterance -> send -> speak cycle", () => {
  it("detects speech via VAD, transcribes it, and sends it through sendText (the same path as typing + Enter)", async () => {
    const sendText = vi.fn()
    const { result } = renderHook(() => useVoiceLive(baseOptions({ sendText })))

    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("listening"))

    // Warm up the noise floor with a couple of silent frames, then speak.
    act(() => pumpFrame(0.0005, 50))
    act(() => pumpFrame(0.0005, 50))
    act(() => pumpFrame(0.5, 50)) // speech-start
    act(() => pumpFrame(0.5, 400)) // still speaking (400ms utterance)
    // Trailing silence past the 700ms hangover ends the utterance.
    act(() => pumpFrame(0.0005, 700))
    act(() => pumpFrame(0.0005, 700))

    await waitFor(() => expect(mockTranscribeAudio).toHaveBeenCalled())
    await waitFor(() =>
      expect(sendText).toHaveBeenCalledWith("what is on my screen")
    )
    expect(result.current.lastUserTranscript).toBe("what is on my screen")
    // Confirms out loud that the instruction landed…
    await waitFor(() =>
      expect(mockSynthesizeSpeech).toHaveBeenCalledWith(
        expect.objectContaining({ text: "Got it." }),
        expect.anything()
      )
    )
    // …and keeps waiting for the agent's answer instead of going back to
    // listening as if nothing had been asked.
    await waitFor(() => expect(result.current.phase).toBe("thinking"))
  })

  it("ignores noise while the agent works instead of cutting its turn", async () => {
    const sendText = vi.fn()
    const { result } = renderHook(() =>
      useVoiceLive(baseOptions({ sendText, isAgentBusy: true }))
    )
    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("listening"))

    act(() => pumpFrame(0.0005, 50))
    act(() => pumpFrame(0.5, 50))
    act(() => pumpFrame(0.5, 400))
    act(() => pumpFrame(0.0005, 700))
    act(() => pumpFrame(0.0005, 700))
    await waitFor(() => expect(sendText).toHaveBeenCalledTimes(1))
    await waitFor(() => expect(result.current.phase).toBe("thinking"))

    // A ~1 s burst Whisper hears as a stray word (the 2026-10-02 incident).
    mockTranscribeAudio.mockResolvedValueOnce({
      text: "Oh.",
      language: "en",
      duration_ms: 900,
      elapsed_ms: 50,
    })
    act(() => pumpFrame(0.0005, 700))
    act(() => pumpFrame(0.0005, 700))
    act(() => pumpFrame(0.5, 50))
    act(() => pumpFrame(0.5, 400))
    act(() => pumpFrame(0.0005, 700))
    act(() => pumpFrame(0.0005, 700))
    await waitFor(() => expect(mockTranscribeAudio).toHaveBeenCalledTimes(2))
    expect(sendText).toHaveBeenCalledTimes(1)
    expect(result.current.phase).toBe("thinking")
  })

  it("speaks completed sentences as the assistant's live text streams in, then returns to listening", async () => {
    const { result, rerender } = renderHook(
      (props: Partial<Parameters<typeof useVoiceLive>[0]>) =>
        useVoiceLive(baseOptions({ isAgentBusy: true, ...props })),
      { initialProps: {} }
    )

    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("listening"))

    // Drive the hook into "thinking" the same way a real utterance would:
    // warm noise floor, speak, then go silent past the hangover.
    act(() => pumpFrame(0.0005, 50))
    act(() => pumpFrame(0.5, 50))
    act(() => pumpFrame(0.5, 400))
    act(() => pumpFrame(0.0005, 700))
    act(() => pumpFrame(0.0005, 700))
    await waitFor(() => expect(result.current.phase).toBe("thinking"))

    // Assistant streams a first complete sentence.
    rerender({ isAgentBusy: true, liveAssistantText: "Hello there." })
    await waitFor(() => expect(result.current.phase).toBe("speaking"))
    expect(mockSynthesizeSpeech).toHaveBeenCalledWith(
      expect.objectContaining({ text: "Hello there." }),
      expect.anything()
    )

    // Turn ends — the hook flushes and, once the queue drains, returns to
    // listening for the next turn (continuous conversation).
    rerender({ isAgentBusy: false, liveAssistantText: "Hello there." })
    await waitFor(() => expect(result.current.phase).toBe("listening"))
  })
})

describe("useVoiceLive — cancelTurn", () => {
  it("invokes the composer's onCancelTurn and stops speaking", async () => {
    const onCancelTurn = vi.fn()
    const { result } = renderHook(() =>
      useVoiceLive(baseOptions({ onCancelTurn }))
    )
    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("listening"))

    act(() => result.current.cancelTurn())
    expect(onCancelTurn).toHaveBeenCalled()
  })
})

describe("useVoiceLive — voz por agente", () => {
  it("manda persona y conversationId a /tts", async () => {
    const { result } = renderHook(() =>
      useVoiceLive(baseOptions({ persona: "open_code", conversationId: 91 }))
    )
    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("listening"))
    expect(mockSynthesizeSpeech).toHaveBeenCalledWith(
      expect.objectContaining({ persona: "open_code", conversationId: 91 }),
      expect.anything()
    )
  })

  it("no manda campos vacíos cuando no hay agente ni conversación", async () => {
    const { result } = renderHook(() => useVoiceLive(baseOptions()))
    act(() => result.current.open())
    await waitFor(() => expect(result.current.phase).toBe("listening"))
    const calls = mockSynthesizeSpeech.mock.calls
    const request = calls[calls.length - 1][0] as Record<string, unknown>
    expect("persona" in request).toBe(false)
    expect("conversationId" in request).toBe(false)
  })
})

describe("useVoiceLive — respuesta hablada corta", () => {
  const LONG = Array.from(
    { length: 6 },
    (_, i) =>
      `This is sentence number ${i + 1} of a deliberately long reply that keeps going and going.`
  ).join(" ")

  async function startTurn() {
    const hook = renderHook(
      (props: Partial<Parameters<typeof useVoiceLive>[0]>) =>
        useVoiceLive(baseOptions(props)),
      { initialProps: {} }
    )
    act(() => hook.result.current.open())
    await waitFor(() => expect(hook.result.current.phase).toBe("listening"))
    act(() => pumpFrame(0.0005, 50))
    act(() => pumpFrame(0.5, 50))
    act(() => pumpFrame(0.5, 400))
    act(() => pumpFrame(0.0005, 700))
    act(() => pumpFrame(0.0005, 700))
    await waitFor(() => expect(hook.result.current.phase).toBe("thinking"))
    // The agent picks the turn up: a real busy edge, like in the app.
    hook.rerender({ isAgentBusy: true, liveAssistantText: "" })
    return hook
  }

  const spokenTexts = () =>
    mockSynthesizeSpeech.mock.calls.map((c) => (c[0] as { text: string }).text)

  it("speaks the first sentences of a long reply, then points at the screen", async () => {
    const { rerender, result } = await startTurn()
    rerender({ isAgentBusy: true, liveAssistantText: LONG })
    await waitFor(() => expect(result.current.phase).toBe("speaking"))
    rerender({ isAgentBusy: false, liveAssistantText: LONG })
    await waitFor(() => expect(result.current.phase).toBe("listening"))

    const spoken = spokenTexts().filter((t) => t.startsWith("This is sentence"))
    expect(spoken.length).toBeGreaterThanOrEqual(2)
    expect(spoken.length).toBeLessThan(6)
    expect(spoken.join(" ").length).toBeLessThanOrEqual(350)
    expect(spoken[0]).toContain("sentence number 1")
    expect(spokenTexts()).toContain(
      "The rest of the answer is written on screen."
    )
  })

  it("speaks a short reply whole, without the note", async () => {
    const { rerender, result } = await startTurn()
    const short = "First short one. Second short one. Third short one."
    rerender({ isAgentBusy: true, liveAssistantText: short })
    await waitFor(() => expect(result.current.phase).toBe("speaking"))
    rerender({ isAgentBusy: false, liveAssistantText: short })
    await waitFor(() => expect(result.current.phase).toBe("listening"))
    const spoken = spokenTexts()
    expect(spoken).toEqual(
      expect.arrayContaining([
        "First short one.",
        "Second short one.",
        "Third short one.",
      ])
    )
    expect(spoken).not.toContain("The rest of the answer is written on screen.")
  })

  it("speaks the whole reply when the summary is turned off", async () => {
    localStorage.setItem(
      "phantom.voice.spokenSummary",
      JSON.stringify({ enabled: false })
    )
    try {
      const { rerender, result } = await startTurn()
      rerender({ isAgentBusy: true, liveAssistantText: LONG })
      await waitFor(() => expect(result.current.phase).toBe("speaking"))
      rerender({ isAgentBusy: false, liveAssistantText: LONG })
      await waitFor(() => expect(result.current.phase).toBe("listening"))
      const spoken = spokenTexts().filter((t) =>
        t.startsWith("This is sentence")
      )
      expect(spoken).toHaveLength(6)
    } finally {
      localStorage.removeItem("phantom.voice.spokenSummary")
    }
  })

  it("aborts the in-flight speech requests when the user stops the voice", async () => {
    const { rerender, result } = await startTurn()
    rerender({ isAgentBusy: true, liveAssistantText: "Hello there." })
    await waitFor(() => expect(result.current.phase).toBe("speaking"))
    const signals = mockSynthesizeSpeech.mock.calls
      .map((c) => (c[1] as { signal?: AbortSignal }).signal)
      .filter((sig): sig is AbortSignal => !!sig)
    expect(signals.length).toBeGreaterThan(0)
    act(() => result.current.stopSpeaking())
    expect(signals.every((sig) => sig.aborted)).toBe(true)
  })
})

describe("useVoiceLive — captura del micrófono", () => {
  async function listening() {
    const hook = renderHook(() => useVoiceLive(baseOptions()))
    act(() => hook.result.current.open())
    await waitFor(() => expect(hook.result.current.phase).toBe("listening"))
    return hook
  }
  const recording = () =>
    MockMediaRecorder.instances.filter((r) => r.state === "recording")

  it("is already recording when speech starts, so the first syllable is kept", async () => {
    await listening()
    act(() => pumpFrame(0.0005, 50))
    const [armed] = recording()
    expect(armed).toBeDefined()
    act(() => pumpFrame(0.5, 50))
    expect(recording()).toEqual([armed])
  })

  it("discards old silence instead of growing the clip forever", async () => {
    await listening()
    act(() => pumpFrame(0.0005, 50))
    const [first] = recording()
    act(() => pumpFrame(0.0005, 600))
    act(() => pumpFrame(0.0005, 600))
    expect(first.state).toBe("inactive")
    expect(recording()).toHaveLength(1)
    expect(mockTranscribeAudio).not.toHaveBeenCalled()
  })

  it("records and sends nothing while muted", async () => {
    const { result } = await listening()
    act(() => pumpFrame(0.0005, 50))
    act(() => pumpFrame(0.5, 50))
    act(() => result.current.toggleMute())
    act(() => pumpFrame(0.5, 400))
    expect(recording()).toHaveLength(0)
    act(() => result.current.toggleMute())
    act(() => pumpFrame(0.0005, 1300))
    expect(mockTranscribeAudio).not.toHaveBeenCalled()
  })
})
