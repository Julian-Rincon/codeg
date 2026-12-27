import { describe, expect, it, vi } from "vitest"

import {
  createReadAloud,
  readingKey,
  splitForSpeech,
} from "@/lib/voice/read-aloud"

describe("splitForSpeech", () => {
  it("agrupa frases sin pasar el máximo y sin perder texto", () => {
    const text = Array.from(
      { length: 30 },
      (_, i) => `Esta es la frase número ${i}.`
    ).join(" ")
    const chunks = splitForSpeech(text, { max: 120 })
    expect(chunks.length).toBeGreaterThan(1)
    expect(chunks.every((c) => c.length <= 120)).toBe(true)
    expect(chunks.join(" ").replace(/\s+/g, " ")).toBe(text)
  })

  it("cambia los bloques de código por una nota", () => {
    const chunks = splitForSpeech("Mira:\n```py\nprint(1)\n```\nListo.", {
      codeBlockNote: "Bloque de código.",
    })
    const joined = chunks.join(" ")
    expect(joined).toContain("Bloque de código.")
    expect(joined).not.toContain("print(1)")
  })

  it("parte una frase gigante por palabras", () => {
    const chunks = splitForSpeech("palabra ".repeat(200).trim() + ".", {
      max: 100,
    })
    expect(chunks.every((c) => c.length <= 100)).toBe(true)
  })

  it("texto vacío no produce nada", () => {
    expect(splitForSpeech("   ")).toEqual([])
  })
})

function fakeAudio() {
  const played: string[] = []
  class Audio {
    src = ""
    onended: (() => void) | null = null
    onerror: (() => void) | null = null
    play() {
      played.push(this.src)
      queueMicrotask(() => this.onended?.())
      return Promise.resolve()
    }
    pause() {}
  }
  return { Audio, played }
}

describe("createReadAloud", () => {
  it("sintetiza y reproduce cada trozo en orden con la identidad de voz", async () => {
    const synth = vi.fn(async (req: { text: string }) => new Blob([req.text]))
    const { Audio, played } = fakeAudio()
    let n = 0
    const player = createReadAloud({
      synthesize: synth,
      createAudio: () => new Audio() as unknown as HTMLAudioElement,
      createUrl: () => `blob:${n++}`,
      revokeUrl: () => {},
    })
    const states: string[] = []
    await player.play(
      "Uno. Dos.",
      {
        lang: "es",
        persona: "open_code",
        conversationId: 9,
        max: 5,
      },
      (s) => states.push(s)
    )
    expect(synth).toHaveBeenCalledTimes(2)
    expect(synth.mock.calls[0][0]).toMatchObject({
      text: "Uno.",
      lang: "es",
      persona: "open_code",
      conversationId: 9,
    })
    expect(played).toEqual(["blob:0", "blob:1"])
    expect(states[0]).toBe("loading")
    expect(states[states.length - 1]).toBe("idle")
  })

  it("stop corta la lectura y no sigue sintetizando", async () => {
    let release: (b: Blob) => void = () => {}
    const synth = vi.fn(
      () => new Promise<Blob>((resolve) => (release = resolve))
    )
    const { Audio, played } = fakeAudio()
    const player = createReadAloud({
      synthesize: synth,
      createAudio: () => new Audio() as unknown as HTMLAudioElement,
      createUrl: () => "blob:x",
      revokeUrl: () => {},
    })
    const done = player.play("Uno. Dos. Tres.", { lang: "es", max: 5 })
    player.stop()
    release(new Blob(["x"]))
    await done
    expect(played).toEqual([])
  })

  it("si la síntesis falla, termina en error sin lanzar", async () => {
    const player = createReadAloud({
      synthesize: async () => {
        throw new Error("down")
      },
      createAudio: () => fakeAudio().Audio as unknown as HTMLAudioElement,
      createUrl: () => "blob:x",
      revokeUrl: () => {},
    })
    const states: string[] = []
    await player.play("Hola.", { lang: "es" }, (s) => states.push(s))
    expect(states[states.length - 1]).toBe("error")
  })
})

describe("createReadAloud — una lectura a la vez", () => {
  it("empezar otra lectura deja la anterior en idle", async () => {
    const synth = vi.fn(() => new Promise<Blob>(() => {}))
    const { Audio } = fakeAudio()
    const player = createReadAloud({
      synthesize: synth,
      createAudio: () => new Audio() as unknown as HTMLAudioElement,
      createUrl: () => "blob:x",
      revokeUrl: () => {},
    })
    const first: string[] = []
    void player.play("Uno.", { lang: "es" }, (s) => first.push(s))
    void player.play("Dos.", { lang: "es" }, () => {})
    expect(first).toEqual(["loading", "idle"])
  })
})

describe("createReadAloud — lee hasta el final", () => {
  const texts = (synth: { mock: { calls: unknown[][] } }) =>
    synth.mock.calls.map((c) => (c[0] as { text: string }).text)

  function playerWith(
    synthesize: (req: { text: string }) => Promise<Blob>,
    createAudio?: () => HTMLAudioElement
  ) {
    const { Audio, played } = fakeAudio()
    let n = 0
    const player = createReadAloud({
      synthesize,
      createAudio:
        createAudio ?? (() => new Audio() as unknown as HTMLAudioElement),
      createUrl: () => `blob:${n++}`,
      revokeUrl: () => {},
    })
    return { player, played }
  }

  it("un trozo que falla dos veces se salta y sigue con el resto", async () => {
    const synth = vi.fn(async (req: { text: string }) => {
      if (req.text === "Dos.") throw new Error("boom")
      return new Blob([req.text])
    })
    const { player, played } = playerWith(synth)
    const states: string[] = []
    await player.play("Uno. Dos. Tres.", { lang: "es", max: 5 }, (s) =>
      states.push(s)
    )
    expect(texts(synth)).toEqual(["Uno.", "Dos.", "Dos.", "Tres."])
    expect(played).toHaveLength(2)
    expect(states[states.length - 1]).toBe("idle")
  })

  it("un audio que se queda pegado no detiene la lectura", async () => {
    vi.useFakeTimers()
    try {
      const played: string[] = []
      const { player } = playerWith(
        async (req) => new Blob([req.text]),
        () => {
          const audio = {
            src: "",
            paused: false,
            currentTime: 1,
            onended: null as (() => void) | null,
            play() {
              played.push(audio.src)
              if (played.length > 1) queueMicrotask(() => audio.onended?.())
              return Promise.resolve()
            },
            pause() {},
          }
          return audio as unknown as HTMLAudioElement
        }
      )
      const done = player.play("Uno. Dos.", { lang: "es", max: 5 })
      await vi.advanceTimersByTimeAsync(12_000)
      await done
      expect(played).toHaveLength(2)
    } finally {
      vi.useRealTimers()
    }
  })

  it("el estado se consulta por lectura y solo su conversación la detiene", async () => {
    const { player } = playerWith(() => new Promise<Blob>(() => {}))
    const seen = vi.fn()
    const unsubscribe = player.subscribe(seen)
    void player.play("Uno.", { lang: "es", conversationId: 7 })
    expect(player.stateOf(readingKey("Uno.", 7))).toBe("loading")
    expect(player.stateOf(readingKey("Otro.", 7))).toBe("idle")
    // El botón se desmonta y otra conversación se cierra: sigue leyendo.
    unsubscribe()
    player.stopConversation(8)
    expect(player.stateOf(readingKey("Uno.", 7))).toBe("loading")
    player.stopConversation(7)
    expect(player.stateOf(readingKey("Uno.", 7))).toBe("idle")
  })
})
