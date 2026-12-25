// Phantom: la voz en vivo (manos libres) y el dictado de Codeg usan el mismo
// micrófono; nunca los dos a la vez. La voz en vivo manda: al abrirse termina
// el dictado en curso y, hasta que se cierre, no empieza otro.

import { useSyncExternalStore } from "react"

let holds = 0
const listeners = new Set<() => void>()

function changed(): void {
  for (const listener of listeners) listener()
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener)
  return () => void listeners.delete(listener)
}

export function isLiveVoiceOn(): boolean {
  return holds > 0
}

/** La voz en vivo toma el micrófono. Devuelve cómo soltarlo. */
export function holdLiveVoice(): () => void {
  holds += 1
  changed()
  let held = true
  return () => {
    if (!held) return
    held = false
    holds -= 1
    changed()
  }
}

export function useLiveVoiceOn(): boolean {
  return useSyncExternalStore(subscribe, isLiveVoiceOn, () => false)
}
