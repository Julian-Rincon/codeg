"use client"

/**
 * The assistants as a four-column grid: face, name, role, unread count and
 * state dot, the chosen one washed in its own colour. It reads the same roster
 * as the assistants section of the list, and that full list (groups, pinning,
 * dragging, row menus) is one click away.
 */

import { LayoutList, Plus } from "lucide-react"
import { useTranslations } from "next-intl"
import { useEffect, useState } from "react"

import { BotAvatar } from "@/components/personal-agent/bot-avatar"
import { viewOf } from "@/components/personal-agent/roster-order"
import { useShowHiddenAssistants } from "@/components/personal-agent/roster-filter"
import { useRosterUpkeep } from "@/components/personal-agent/roster"
import { useBotName, usePersonaText } from "@/components/personal-agent/shared"
import {
  AssistantsSectionActions,
  useSidebarRosterDialogs,
} from "@/components/personal-agent/sidebar-assistants"
import { Skeleton } from "@/components/ui/skeleton"
import { usePrimaryAgent } from "@/contexts/personal-agent-context"
import { useSidebarContext } from "@/contexts/sidebar-context"
import { useWorkbenchRoute } from "@/contexts/workbench-route-context"
import { useIsMobile } from "@/hooks/use-mobile"
import type { RosterEntry } from "@/lib/types"
import { useNow } from "@/lib/usage-limits/use-now"
import { cn } from "@/lib/utils"
import { reloadRoster, useRoster } from "@/stores/personal-agent-roster-store"
import { usePersonalAgentUi } from "@/stores/personal-agent-ui-store"

/** Cuánto se espera la lista antes de decir que no llegó. */
const ROSTER_WAIT_MS = 10_000

const HEAD_BUTTON = cn(
  "inline-flex size-6 items-center justify-center rounded-md text-muted-foreground outline-none",
  "transition-colors duration-150 hover:bg-sidebar-accent hover:text-sidebar-foreground",
  "focus-visible:ring-2 focus-visible:ring-ring"
)

const CELL = cn(
  "relative flex min-w-0 flex-col items-center gap-0.5 rounded-lg border border-transparent px-0.5 pt-2 pb-1.5 outline-none",
  "transition-colors duration-150 hover:bg-sidebar-accent",
  "focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset"
)

export function PhantomCaptainGrid({ onShowList }: { onShowList: () => void }) {
  const t = useTranslations("Phantom.visual")
  const tSidebar = useTranslations("Folder.sidebar")
  const entries = useRoster()
  const { snapshot } = usePrimaryAgent()
  const { routeId, setRoute } = useWorkbenchRoute()
  const { toggle } = useSidebarContext()
  const isMobile = useIsMobile()
  const [showHidden] = useShowHiddenAssistants()
  const viewBot = usePersonalAgentUi((s) => s.viewBot)
  const botName = useBotName()
  const personaText = usePersonaText()
  const dialogs = useSidebarRosterDialogs()
  const now = useNow(30_000)
  useRosterUpkeep(snapshot != null && snapshot.status.engine !== "here")

  // La lectura que falla no avisa (el store la traga): pasado un rato sin
  // lista, se dice y se ofrece reintentar en vez de un esqueleto eterno.
  const [late, setLate] = useState(false)
  const loaded = entries != null
  useEffect(() => {
    if (loaded) return
    const id = window.setTimeout(() => setLate(true), ROSTER_WAIT_MS)
    return () => window.clearTimeout(id)
  }, [loaded])

  const shown = (entries ?? []).filter((e) => showHidden || !e.roster.hidden)
  const currentId =
    viewBot ?? entries?.find((e) => e.kind === "primary")?.id ?? null

  const open = (b: RosterEntry) => {
    const ui = usePersonalAgentUi.getState()
    ui.setViewBot(b.kind === "primary" ? null : b.id)
    ui.showConversation()
    setRoute("personalAgent")
    if (isMobile) toggle()
  }

  return (
    <section
      aria-label={tSidebar("sectionAssistants")}
      className="flex shrink-0 flex-col px-1.5 pt-3"
      data-phantom-captains=""
    >
      <div className="flex items-center gap-0.5 ps-1.5">
        <h2 className="min-w-0 flex-1 truncate text-[0.75rem] text-muted-foreground">
          {tSidebar("sectionAssistants")}
        </h2>
        <button
          type="button"
          onClick={onShowList}
          title={t("showList")}
          aria-label={t("showList")}
          className={HEAD_BUTTON}
        >
          <LayoutList className="size-3.5" />
        </button>
        <AssistantsSectionActions
          dialogs={dialogs.api}
          className={HEAD_BUTTON}
          iconClassName="size-3.5"
        />
      </div>
      {entries == null && late ? (
        <p
          className="px-1.5 py-3 text-[0.75rem] text-muted-foreground"
          role="status"
        >
          {t("loadError")}{" "}
          <button
            type="button"
            onClick={reloadRoster}
            className="rounded-sm underline outline-none hover:text-sidebar-foreground focus-visible:ring-2 focus-visible:ring-ring"
          >
            {t("retry")}
          </button>
        </p>
      ) : entries == null ? (
        <div className="grid grid-cols-4 gap-1 pt-1" aria-busy="true">
          {Array.from({ length: 4 }, (_, i) => (
            <Skeleton key={i} className="h-[4.75rem] rounded-lg" />
          ))}
        </div>
      ) : shown.length === 0 ? (
        <button
          type="button"
          onClick={() => {
            if (isMobile) toggle()
            setRoute("personalAgent")
          }}
          data-pa-roster-setup=""
          className="mt-1 flex items-center justify-center gap-2 rounded-lg border border-dashed border-border py-4 text-[0.75rem] text-muted-foreground outline-none hover:bg-sidebar-accent hover:text-sidebar-foreground focus-visible:ring-2 focus-visible:ring-ring"
        >
          <Plus className="size-3.5" aria-hidden />
          {t("setUpAssistant")}
        </button>
      ) : (
        // Three rows in view; more scroll inside the grid.
        <ul className="grid max-h-[15.5rem] grid-cols-4 gap-1 overflow-y-auto pt-1">
          {shown.map((b) => {
            const view = viewOf(b.live, now, b.roster.unread_mark)
            const name = botName(b)
            const role = personaText(b)
            const chosen = routeId === "personalAgent" && b.id === currentId
            const color = b.avatar.kind === "face" ? b.avatar.color : null
            const needs = b.live?.needs?.text
            const state =
              view.dot === "waiting"
                ? needs || t("waitingYou")
                : view.busy
                  ? t("working")
                  : null
            return (
              <li key={b.id} className="min-w-0">
                <button
                  type="button"
                  onClick={() => open(b)}
                  data-pa-face={color ?? undefined}
                  data-pa-roster-bot={b.id}
                  aria-current={chosen ? "page" : undefined}
                  title={[name, role, state].filter(Boolean).join("\n")}
                  className={cn(CELL, "w-full", chosen && "phantom-captain-on")}
                >
                  <BotAvatar
                    avatar={b.avatar}
                    name={name}
                    size={32}
                    star={b.kind === "primary"}
                    look={view.look}
                    dot={view.dot ?? undefined}
                  />
                  <span className="mt-1 w-full truncate text-center text-[0.75rem] leading-tight font-medium text-sidebar-foreground">
                    {name}
                  </span>
                  <span className="w-full truncate text-center text-[0.625rem] leading-tight text-muted-foreground">
                    {role ?? " "}
                  </span>
                  {(b.live?.unread ?? 0) > 0 ? (
                    <span className="absolute end-1 top-1 inline-flex h-3.5 min-w-3.5 items-center justify-center rounded-full bg-sidebar-accent px-1 text-[0.625rem] font-medium tabular-nums text-sidebar-foreground">
                      {b.live.unread > 99 ? "99+" : b.live.unread}
                    </span>
                  ) : null}
                  {state ? <span className="sr-only">{state}</span> : null}
                </button>
              </li>
            )
          })}
        </ul>
      )}
      {dialogs.node}
    </section>
  )
}
