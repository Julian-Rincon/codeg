import { act, fireEvent, render, screen } from "@testing-library/react"
import { NextIntlClientProvider } from "next-intl"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import enMessages from "@/i18n/messages/en.json"
import { PhantomCaptainGrid } from "./captain-grid"

const roster = vi.hoisted(() => ({
  entries: null as unknown[] | null,
  reload: vi.fn(),
}))

vi.mock("@/stores/personal-agent-roster-store", () => ({
  useRoster: () => roster.entries,
  reloadRoster: roster.reload,
}))
vi.mock("@/stores/personal-agent-ui-store", () => ({
  usePersonalAgentUi: (pick: (s: { viewBot: null }) => unknown) =>
    pick({ viewBot: null }),
}))
vi.mock("@/components/personal-agent/roster", () => ({
  useRosterUpkeep: () => {},
}))
vi.mock("@/components/personal-agent/roster-filter", () => ({
  useShowHiddenAssistants: () => [false],
}))
vi.mock("@/components/personal-agent/shared", () => ({
  useBotName: () => () => "",
  usePersonaText: () => () => null,
}))
vi.mock("@/components/personal-agent/sidebar-assistants", () => ({
  AssistantsSectionActions: () => null,
  useSidebarRosterDialogs: () => ({ api: {}, node: null }),
}))
vi.mock("@/contexts/personal-agent-context", () => ({
  usePrimaryAgent: () => ({ snapshot: null }),
}))
vi.mock("@/contexts/sidebar-context", () => ({
  useSidebarContext: () => ({ toggle: vi.fn() }),
}))
vi.mock("@/contexts/workbench-route-context", () => ({
  useWorkbenchRoute: () => ({ routeId: "conversations", setRoute: vi.fn() }),
}))
vi.mock("@/hooks/use-mobile", () => ({ useIsMobile: () => false }))

const t = enMessages.Phantom.visual

function show() {
  return render(
    <NextIntlClientProvider locale="en" messages={enMessages}>
      <PhantomCaptainGrid onShowList={vi.fn()} />
    </NextIntlClientProvider>
  )
}

describe("PhantomCaptainGrid", () => {
  beforeEach(() => {
    vi.useFakeTimers()
    roster.entries = null
    roster.reload.mockClear()
  })
  afterEach(() => vi.useRealTimers())

  it("offers a retry when the roster never arrives", () => {
    show()
    expect(screen.queryByText(t.retry)).toBeNull()
    act(() => vi.advanceTimersByTime(10_000))
    fireEvent.click(screen.getByText(t.retry))
    expect(roster.reload).toHaveBeenCalledOnce()
  })

  it("offers to set an assistant up when the roster is empty", () => {
    roster.entries = []
    show()
    expect(screen.getByText(t.setUpAssistant)).toBeTruthy()
  })
})
