import { fireEvent, render, screen } from "@testing-library/react"
import { beforeEach, expect, it, vi } from "vitest"

vi.mock("next-intl", () => ({
  useLocale: () => "es",
  useTranslations: () => (key: string) => key,
}))
vi.mock("@/lib/voice/voice-client", async (original) => ({
  ...(await original<typeof import("@/lib/voice/voice-client")>()),
  synthesizeSpeech: vi.fn(() => new Promise<Blob>(() => {})),
}))

import { TooltipProvider } from "@/components/ui/tooltip"
import { readAloud } from "@/lib/voice/read-aloud"

import { ListenButton } from "./listen-button"

const button = (text: string) => (
  <TooltipProvider>
    <ListenButton text={text} className="" />
  </TooltipProvider>
)

beforeEach(() => readAloud.stop())

it("sigue leyendo cuando la lista virtual desmonta el botón", () => {
  const reading = render(button("Respuesta larga."))
  const other = render(button("Otro mensaje."))
  fireEvent.click(screen.getAllByRole("button")[0])

  other.unmount()
  expect(screen.getByRole("button")).toHaveAttribute("aria-pressed", "true")
  reading.unmount()

  // Al volver a la respuesta el botón muestra que se está leyendo y la para.
  render(button("Respuesta larga."))
  const back = screen.getByRole("button")
  expect(back).toHaveAttribute("aria-pressed", "true")
  fireEvent.click(back)
  expect(back).toHaveAttribute("aria-pressed", "false")
})
