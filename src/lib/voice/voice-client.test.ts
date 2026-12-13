import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import {
  checkVoiceHealth,
  PHANTOM_VOICE_BASE_URL,
  voiceBaseUrlFor,
  resolveTtsLang,
  streamSpeech,
  synthesizeSpeech,
  synthesizeSpeechStream,
  transcribeAudio,
  VoiceServiceError,
} from "./voice-client"

const originalFetch = globalThis.fetch

beforeEach(() => {
  localStorage.setItem("codeg_token", "test-token")
})

afterEach(() => {
  globalThis.fetch = originalFetch
  localStorage.removeItem("codeg_token")
  vi.restoreAllMocks()
})

describe("checkVoiceHealth", () => {
  it("resolves with the parsed health payload on 200", async () => {
    const payload = {
      status: "ok",
      stt: { model: "whisper", device: "cuda" },
      tts: { engine: "piper", voices: { es: "es-voice", en: "en-voice" } },
    }
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: async () => payload,
    })
    globalThis.fetch = fetchMock as unknown as typeof fetch

    const health = await checkVoiceHealth()
    expect(health).toEqual(payload)
    expect(fetchMock).toHaveBeenCalledWith(
      `${PHANTOM_VOICE_BASE_URL}/health`,
      expect.objectContaining({
        method: "GET",
        headers: expect.objectContaining({
          Authorization: "Bearer test-token",
        }),
      })
    )
  })

  it("throws VoiceServiceError when the service is unreachable (network error)", async () => {
    globalThis.fetch = vi
      .fn()
      .mockRejectedValue(
        new TypeError("Failed to fetch")
      ) as unknown as typeof fetch

    await expect(checkVoiceHealth()).rejects.toBeInstanceOf(VoiceServiceError)
  })

  it("throws VoiceServiceError on a non-ok response", async () => {
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 503,
      json: async () => ({}),
    }) as unknown as typeof fetch

    await expect(checkVoiceHealth()).rejects.toMatchObject({
      status: 503,
    })
  })

  it("omits the Authorization header when no token is stored", async () => {
    localStorage.removeItem("codeg_token")
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: async () => ({ status: "ok" }),
    })
    globalThis.fetch = fetchMock as unknown as typeof fetch

    await checkVoiceHealth()
    const [, init] = fetchMock.mock.calls[0] as [string, RequestInit]
    expect(init.headers).not.toHaveProperty("Authorization")
  })
})

describe("transcribeAudio", () => {
  it("posts the raw blob and appends the lang query param", async () => {
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: async () => ({
        text: "hola",
        language: "es",
        duration_ms: 1200,
        elapsed_ms: 300,
      }),
    })
    globalThis.fetch = fetchMock as unknown as typeof fetch

    const blob = new Blob(["fake-audio"], { type: "audio/webm;codecs=opus" })
    const result = await transcribeAudio(blob, { lang: "auto" })

    expect(result.text).toBe("hola")
    const [url, init] = fetchMock.mock.calls[0] as [URL, RequestInit]
    expect(url.toString()).toBe(`${PHANTOM_VOICE_BASE_URL}/stt?lang=auto`)
    expect(init.method).toBe("POST")
    expect(init.body).toBe(blob)
  })

  it("throws VoiceServiceError on a non-ok response", async () => {
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 400,
      json: async () => ({}),
    }) as unknown as typeof fetch

    const blob = new Blob(["x"], { type: "audio/webm;codecs=opus" })
    await expect(transcribeAudio(blob)).rejects.toBeInstanceOf(
      VoiceServiceError
    )
  })
})

describe("synthesizeSpeech", () => {
  it("posts JSON and returns the wav blob", async () => {
    const wavBlob = new Blob(["riff-wav-bytes"], { type: "audio/wav" })
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      blob: async () => wavBlob,
    })
    globalThis.fetch = fetchMock as unknown as typeof fetch

    const result = await synthesizeSpeech({ text: "Hola", lang: "es" })
    expect(result).toBe(wavBlob)
    const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit]
    expect(url).toBe(`${PHANTOM_VOICE_BASE_URL}/tts`)
    expect(JSON.parse(init.body as string)).toEqual({
      text: "Hola",
      lang: "es",
    })
  })

  it("throws VoiceServiceError on a non-ok response", async () => {
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 500,
      blob: async () => new Blob([]),
    }) as unknown as typeof fetch

    await expect(
      synthesizeSpeech({ text: "hi", lang: "en" })
    ).rejects.toBeInstanceOf(VoiceServiceError)
  })
})

describe("resolveTtsLang", () => {
  it("maps Spanish-family locales to es", () => {
    expect(resolveTtsLang("es")).toBe("es")
    expect(resolveTtsLang("es-CO")).toBe("es")
    expect(resolveTtsLang("ES")).toBe("es")
  })

  it("falls back to en for every other locale", () => {
    expect(resolveTtsLang("en")).toBe("en")
    expect(resolveTtsLang("ja")).toBe("en")
    expect(resolveTtsLang("zh-CN")).toBe("en")
    expect(resolveTtsLang("ar")).toBe("en")
  })
})

describe("voiceBaseUrlFor", () => {
  it("en el PC (loopback) usa el servicio local", () => {
    expect(
      voiceBaseUrlFor({
        hostname: "127.0.0.1",
        origin: "http://127.0.0.1:3080",
      })
    ).toBe(PHANTOM_VOICE_BASE_URL)
    expect(
      voiceBaseUrlFor({
        hostname: "localhost",
        origin: "http://localhost:3080",
      })
    ).toBe(PHANTOM_VOICE_BASE_URL)
  })

  it("desde otra máquina (celular por Tailscale) usa /voice del mismo origen", () => {
    expect(
      voiceBaseUrlFor({
        hostname: "mi-pc.tailnet-ejemplo.ts.net",
        origin: "https://mi-pc.tailnet-ejemplo.ts.net",
      })
    ).toBe("https://mi-pc.tailnet-ejemplo.ts.net/voice")
  })
})

// --- /tts/stream ----------------------------------------------------------

const b64 = (text: string) => btoa(text)

function audioLine(i: number, n: number, wav: string, engine = "chatterbox") {
  return (
    JSON.stringify({
      type: "audio",
      i,
      n,
      text: `frase ${i}`,
      engine,
      wav_b64: b64(wav),
    }) + "\n"
  )
}

function ndjsonResponse(chunks: string[]) {
  const encoder = new TextEncoder()
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const c of chunks) controller.enqueue(encoder.encode(c))
      controller.close()
    },
  })
  return { ok: true, status: 200, body } as unknown as Response
}

// jsdom's Blob has no .text()
function blobText(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onload = () => resolve(String(reader.result))
    reader.onerror = () => reject(reader.error)
    reader.readAsText(blob)
  })
}

async function readBlobs(source: AsyncIterable<Blob>): Promise<string[]> {
  const out: string[] = []
  for await (const blob of source) out.push(await blobText(blob))
  return out
}

describe("synthesizeSpeechStream", () => {
  it("yields each phrase as its line completes, even split across network chunks", async () => {
    const l0 = audioLine(0, 2, "AAA")
    const l1 = audioLine(1, 2, "BBB")
    const done = JSON.stringify({ type: "done", phrases: 2 }) + "\n"
    const fetchMock = vi
      .fn()
      .mockResolvedValue(
        ndjsonResponse([
          l0.slice(0, 20),
          l0.slice(20) + l1.slice(0, 5),
          l1.slice(5) + done,
        ])
      )
    globalThis.fetch = fetchMock as unknown as typeof fetch

    const phrases = []
    for await (const p of synthesizeSpeechStream({ text: "hola", lang: "es" }))
      phrases.push(p)

    expect(phrases.map((p) => [p.index, p.count, p.text])).toEqual([
      [0, 2, "frase 0"],
      [1, 2, "frase 1"],
    ])
    expect(await blobText(phrases[0].blob)).toBe("AAA")
    expect(phrases[0].blob.type).toBe("audio/wav")
    expect(fetchMock).toHaveBeenCalledWith(
      `${PHANTOM_VOICE_BASE_URL}/tts/stream`,
      expect.objectContaining({
        method: "POST",
        headers: expect.objectContaining({
          Authorization: "Bearer test-token",
        }),
      })
    )
  })

  it("skips phrases the server could not synthesize instead of throwing", async () => {
    const err = JSON.stringify({ type: "error", i: 0, detail: "boom" }) + "\n"
    globalThis.fetch = vi
      .fn()
      .mockResolvedValue(
        ndjsonResponse([err, audioLine(1, 2, "OK")])
      ) as unknown as typeof fetch
    const got = []
    for await (const p of synthesizeSpeechStream({ text: "x", lang: "es" }))
      got.push(p.index)
    expect(got).toEqual([1])
  })

  it("throws a VoiceServiceError with the status on a non-OK response", async () => {
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 404,
      body: null,
    }) as unknown as typeof fetch
    await expect(
      synthesizeSpeechStream({ text: "x", lang: "es" }).next()
    ).rejects.toMatchObject({ name: "VoiceServiceError", status: 404 })
  })
})

describe("streamSpeech", () => {
  it("returns the phrases in order", async () => {
    globalThis.fetch = vi
      .fn()
      .mockResolvedValue(
        ndjsonResponse([audioLine(0, 2, "uno"), audioLine(1, 2, "dos")])
      ) as unknown as typeof fetch
    expect(await readBlobs(streamSpeech({ text: "x", lang: "es" }))).toEqual([
      "uno",
      "dos",
    ])
  })

  it("starts fetching as soon as it is created, before anyone reads it", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(ndjsonResponse([audioLine(0, 1, "uno")]))
    globalThis.fetch = fetchMock as unknown as typeof fetch
    streamSpeech({ text: "x", lang: "es" })
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it("falls back to /tts when the server has no /tts/stream (404)", async () => {
    const fetchMock = vi.fn().mockImplementation(async (url: string) => {
      if (String(url).endsWith("/tts/stream"))
        return { ok: false, status: 404, body: null }
      return {
        ok: true,
        status: 200,
        blob: async () => new Blob(["entero"], { type: "audio/wav" }),
      }
    })
    globalThis.fetch = fetchMock as unknown as typeof fetch
    expect(await readBlobs(streamSpeech({ text: "x", lang: "es" }))).toEqual([
      "entero",
    ])
    expect(fetchMock.mock.calls.map((c) => String(c[0]))).toEqual([
      `${PHANTOM_VOICE_BASE_URL}/tts/stream`,
      `${PHANTOM_VOICE_BASE_URL}/tts`,
    ])
  })

  it("surfaces a real failure (not 404) when the consumer reaches it", async () => {
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 500,
      body: null,
    }) as unknown as typeof fetch
    await expect(
      readBlobs(streamSpeech({ text: "x", lang: "es" }))
    ).rejects.toMatchObject({ status: 500 })
  })

  it("keeps the phrases already received when the stream breaks later", async () => {
    const encoder = new TextEncoder()
    let pulls = 0
    const body = new ReadableStream<Uint8Array>({
      pull(c) {
        pulls += 1
        if (pulls === 1) c.enqueue(encoder.encode(audioLine(0, 2, "uno")))
        else c.error(new Error("conexión cortada"))
      },
    })
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      body,
    }) as unknown as typeof fetch
    const seen: string[] = []
    await expect(
      (async () => {
        for await (const blob of streamSpeech({ text: "x", lang: "es" }))
          seen.push(await blobText(blob))
      })()
    ).rejects.toBeInstanceOf(VoiceServiceError)
    expect(seen).toEqual(["uno"])
  })
})
