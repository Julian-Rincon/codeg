import { describe, expect, it } from "vitest"
import {
  DEFAULT_SPOKEN_SUMMARY,
  SPOKEN_SUMMARY_STORAGE_KEY,
  SpokenBudget,
  cleanForSpeech,
  loadSpokenSummaryConfig,
} from "./spoken-summary"

const sentence = (n: number, len = 100) =>
  `Frase ${n} `.padEnd(len - 1, "x") + "."

describe("cleanForSpeech", () => {
  it("drops list markers, links, urls, code spans and emphasis", () => {
    expect(cleanForSpeech("- **Listo**: ver [la guía](https://a.b/c)")).toBe(
      "Listo: ver la guía"
    )
    expect(cleanForSpeech("2. Corre `pnpm test` ahora")).toBe(
      "Corre pnpm test ahora"
    )
    expect(cleanForSpeech("Mira https://example.com/x/y")).toBe("Mira")
  })

  it("returns empty for markup-only lines", () => {
    expect(cleanForSpeech("| a | b |")).toBe("")
    expect(cleanForSpeech("---")).toBe("")
    expect(cleanForSpeech("https://example.com/solo")).toBe("")
    expect(cleanForSpeech("   ")).toBe("")
  })
})

describe("SpokenBudget", () => {
  const cfg = { enabled: true, maxChars: 350 }

  it("speaks a short reply in full", () => {
    const b = new SpokenBudget(cfg)
    const out = [1, 2, 3].map((n) => b.take(sentence(n, 100)))
    expect(out.every((s) => s !== null)).toBe(true)
    expect(b.truncated).toBe(false)
  })

  it("cuts after the last whole sentence that fits and stays cut", () => {
    const b = new SpokenBudget(cfg)
    const out = [1, 2, 3, 4, 5].map((n) => b.take(sentence(n, 120)))
    expect(out.filter((s) => s !== null)).toHaveLength(2) // 240 + 120 > 350
    expect(out.slice(2)).toEqual([null, null, null])
    expect(b.truncated).toBe(true)
  })

  it("always speaks the first sentence even if it exceeds the budget", () => {
    const b = new SpokenBudget(cfg)
    expect(b.take(sentence(1, 600))).not.toBeNull()
    expect(b.take(sentence(2, 50))).toBeNull()
    expect(b.truncated).toBe(true)
  })

  it("skips markup-only lines without spending budget or cutting", () => {
    const b = new SpokenBudget(cfg)
    expect(b.take("| a | b |")).toBeNull()
    expect(b.take(sentence(1, 100))).not.toBeNull()
    expect(b.truncated).toBe(false)
  })

  it("speaks everything when disabled", () => {
    const b = new SpokenBudget({ enabled: false, maxChars: 350 })
    const out = [1, 2, 3, 4, 5, 6].map((n) => b.take(sentence(n, 200)))
    expect(out.every((s) => s !== null)).toBe(true)
    expect(b.truncated).toBe(false)
  })
})

describe("loadSpokenSummaryConfig", () => {
  const store = (value: string | null) => ({ getItem: () => value })

  it("defaults when nothing is stored or it is malformed", () => {
    expect(loadSpokenSummaryConfig(store(null))).toEqual(DEFAULT_SPOKEN_SUMMARY)
    expect(loadSpokenSummaryConfig(store("{nope"))).toEqual(
      DEFAULT_SPOKEN_SUMMARY
    )
  })

  it("reads enabled and maxChars, ignoring invalid values", () => {
    expect(
      loadSpokenSummaryConfig(store('{"enabled":false,"maxChars":500}'))
    ).toEqual({ enabled: false, maxChars: 500 })
    expect(loadSpokenSummaryConfig(store('{"maxChars":5}')).maxChars).toBe(350)
  })

  it("uses a stable storage key", () => {
    expect(SPOKEN_SUMMARY_STORAGE_KEY).toBe("phantom.voice.spokenSummary")
  })
})
