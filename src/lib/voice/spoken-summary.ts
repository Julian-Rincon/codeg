// Extractive "short spoken answer" for the live voice mode. A long reply is
// not read out in full: the first sentences are spoken (up to a character
// budget), then a short note points at the written answer. No LLM involved —
// the sentences come straight from the reply, minus markup that sounds bad
// aloud (list markers, links, URLs, code spans, table rows).
//
// It works on a stream: `SpokenBudget.take` is called with each sentence as
// the chunker completes it, so the first sentence is still spoken the moment
// it exists. A reply that fits in the budget is spoken whole.

export interface SpokenSummaryConfig {
  /** Off = every sentence is spoken, as before. */
  enabled: boolean
  /** Replies longer than this many spoken characters are cut after the last
   *  whole sentence that still fits (the first sentence is always spoken). */
  maxChars: number
}

export const DEFAULT_SPOKEN_SUMMARY: SpokenSummaryConfig = {
  enabled: true,
  maxChars: 350,
}

export const SPOKEN_SUMMARY_STORAGE_KEY = "phantom.voice.spokenSummary"

/** Said once after a cut reply, so the user knows there is more on screen. */
export const SUMMARY_NOTE: Record<"es" | "en", string> = {
  es: "El resto de la respuesta está escrito en pantalla.",
  en: "The rest of the answer is written on screen.",
}

/** Settings from localStorage (`{"enabled":false}` or `{"maxChars":500}`);
 *  anything missing or malformed falls back to the defaults. */
export function loadSpokenSummaryConfig(
  storage?: Pick<Storage, "getItem"> | null
): SpokenSummaryConfig {
  const store =
    storage ?? (typeof localStorage === "undefined" ? null : localStorage)
  try {
    const raw = store?.getItem(SPOKEN_SUMMARY_STORAGE_KEY)
    if (!raw) return DEFAULT_SPOKEN_SUMMARY
    const parsed = JSON.parse(raw) as Partial<SpokenSummaryConfig>
    return {
      enabled:
        typeof parsed.enabled === "boolean"
          ? parsed.enabled
          : DEFAULT_SPOKEN_SUMMARY.enabled,
      maxChars:
        typeof parsed.maxChars === "number" && parsed.maxChars >= 80
          ? Math.floor(parsed.maxChars)
          : DEFAULT_SPOKEN_SUMMARY.maxChars,
    }
  } catch {
    return DEFAULT_SPOKEN_SUMMARY
  }
}

/** Markup that reads badly aloud, removed; returns "" for sentences that are
 *  only markup (a table row, a separator, a bare link, a path). */
export function cleanForSpeech(sentence: string): string {
  let text = sentence.trim()
  if (/^\|.*\|$/.test(text) || /^[-=_*\s|:]{3,}$/.test(text)) return ""
  text = text
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/https?:\/\/\S+/g, "")
    .replace(/`([^`]+)`/g, "$1")
    .replace(/^\s{0,3}#{1,6}\s*/, "")
    .replace(/^\s*>\s?/, "")
    .replace(/^\s*(?:[-*+]|\d+[.)])\s+/, "")
    .replace(/(\*\*|__|\*|_)(.+?)\1/g, "$2")
    .replace(/\s+/g, " ")
    .trim()
  return /[\p{L}\p{N}]/u.test(text) ? text : ""
}

export class SpokenBudget {
  private spoken = 0
  private cut = false

  constructor(private readonly config: SpokenSummaryConfig) {}

  /** The text to speak for this sentence, or `null` to stay silent (markup
   *  only, or past the budget). Once something is cut, every later sentence
   *  of the reply is cut too, so the summary stays a contiguous opening. */
  take(sentence: string): string | null {
    const text = cleanForSpeech(sentence)
    if (!text) return null
    if (!this.config.enabled) return text
    if (this.cut) return null
    if (this.spoken > 0 && this.spoken + text.length > this.config.maxChars) {
      this.cut = true
      return null
    }
    this.spoken += text.length
    return text
  }

  /** Start over for the next reply. */
  reset(): void {
    this.spoken = 0
    this.cut = false
  }

  /** True once part of the reply was left out (say `SUMMARY_NOTE`). */
  get truncated(): boolean {
    return this.cut
  }
}
