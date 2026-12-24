"use client"

/**
 * The four shortcuts that head the sidebar, in one line: what needs the owner
 * (Inbox), what is running (Active), what is scheduled next (Agenda) and
 * Search. Each count is read from data the app already keeps; a count of zero
 * is not drawn.
 */

import { useState, type ReactNode } from "react"
import { useLocale, useTranslations } from "next-intl"
import {
  CalendarClock,
  Inbox,
  Search,
  SquareActivity,
  type LucideIcon,
} from "lucide-react"

import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/components/ui/popover"
import { useBotName } from "@/components/personal-agent/shared"
import { useAutomationsView } from "@/contexts/automations-view-context"
import { useSearchDialog } from "@/contexts/search-dialog-context"
import { useSidebarContext } from "@/contexts/sidebar-context"
import { useWorkbenchRoute } from "@/contexts/workbench-route-context"
import { useIsMobile } from "@/hooks/use-mobile"
import { usePhantomAttention } from "@/hooks/use-phantom-attention"
import { cn } from "@/lib/utils"
import { useAppWorkspaceStore } from "@/stores/app-workspace-store"
import { usePersonalAgentUi } from "@/stores/personal-agent-ui-store"
import { useRoster } from "@/stores/personal-agent-roster-store"
import { useTabStore } from "@/stores/tab-store"

interface Row {
  key: string
  title: string
  note: string
  open: () => void
}

const TILE_CLASS = cn(
  "relative flex h-12 min-w-0 flex-col items-center justify-center gap-1 rounded-lg",
  "text-[0.6875rem] leading-none text-muted-foreground outline-none",
  "transition-colors duration-150 hover:bg-sidebar-accent hover:text-sidebar-foreground",
  "focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset",
  "data-[state=open]:bg-sidebar-accent data-[state=open]:text-sidebar-foreground"
)

function Tile({
  icon: Icon,
  label,
  count = 0,
  urgent = false,
}: {
  icon: LucideIcon
  label: string
  count?: number
  /** Waiting on the owner: the accent, not the grey chip. */
  urgent?: boolean
}) {
  return (
    <>
      <Icon className="size-4" aria-hidden />
      <span className="max-w-full truncate px-1">{label}</span>
      {count > 0 ? (
        <span
          className={cn(
            "absolute end-1 top-1 inline-flex h-3.5 min-w-3.5 items-center justify-center rounded-full px-1 text-[0.625rem] font-medium tabular-nums",
            urgent
              ? "bg-primary text-primary-foreground"
              : "bg-sidebar-accent text-sidebar-foreground"
          )}
        >
          {count > 99 ? "99+" : count}
        </span>
      ) : null}
    </>
  )
}

function ListShortcut({
  icon,
  label,
  rows,
  empty,
  urgent,
  footer,
}: {
  icon: LucideIcon
  label: string
  rows: Row[]
  empty: string
  urgent?: boolean
  footer?: (close: () => void) => ReactNode
}) {
  const [open, setOpen] = useState(false)
  const { toggle } = useSidebarContext()
  const isMobile = useIsMobile()
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <button
          type="button"
          className={TILE_CLASS}
          aria-label={rows.length > 0 ? `${label} (${rows.length})` : label}
        >
          <Tile icon={icon} label={label} count={rows.length} urgent={urgent} />
        </button>
      </PopoverTrigger>
      <PopoverContent align="start" className="w-72 gap-0.5 p-1.5">
        {rows.length === 0 ? (
          <p className="px-2 py-3 text-center text-xs text-muted-foreground">
            {empty}
          </p>
        ) : (
          <ul className="flex max-h-72 flex-col overflow-y-auto">
            {rows.map((row) => (
              <li key={row.key}>
                <button
                  type="button"
                  onClick={() => {
                    setOpen(false)
                    if (isMobile) toggle()
                    row.open()
                  }}
                  className="flex w-full min-w-0 flex-col items-start gap-0.5 rounded-md px-2 py-1.5 text-start outline-none hover:bg-accent focus-visible:bg-accent focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset"
                >
                  <span className="w-full truncate text-[0.8125rem] text-foreground">
                    {row.title}
                  </span>
                  <span className="w-full truncate text-[0.6875rem] text-muted-foreground">
                    {row.note}
                  </span>
                </button>
              </li>
            ))}
          </ul>
        )}
        {footer?.(() => setOpen(false))}
      </PopoverContent>
    </Popover>
  )
}

export function PhantomSidebarShortcuts() {
  const t = useTranslations("Phantom.visual")
  const locale = useLocale()
  const botName = useBotName()
  const { setRoute, openConversations } = useWorkbenchRoute()
  const { setOpen: setSearchOpen } = useSearchDialog()
  const openTab = useTabStore((s) => s.openTab)
  const switchTab = useTabStore((s) => s.switchTab)
  const { blocked, running } = usePhantomAttention()
  const conversations = useAppWorkspaceStore((s) => s.conversations)
  const roster = useRoster()
  const { automations } = useAutomationsView()

  const openBot = (id: number, primary: boolean) => {
    const ui = usePersonalAgentUi.getState()
    ui.setViewBot(primary ? null : id)
    ui.showConversation()
    setRoute("personalAgent")
  }
  const showTab = (id: string) => {
    switchTab(id)
    openConversations()
  }

  const inbox: Row[] = [
    ...blocked.map((tab) => ({
      key: `tab:${tab.id}`,
      title: tab.title,
      note: t("waitingYou"),
      open: () => showTab(tab.id),
    })),
    ...(roster ?? [])
      .filter((b) => !b.roster.hidden && b.live && b.live.attention !== "none")
      .map((b) => ({
        key: `bot:${b.id}`,
        title: botName(b),
        note:
          b.live.attention === "needs_you"
            ? b.live.needs?.text || t("waitingYou")
            : t("unread", { count: b.live.unread }),
        open: () => openBot(b.id, b.kind === "primary"),
      })),
  ]

  const runningIds = new Set(
    running.map((tab) => tab.conversationId).filter((id) => id != null)
  )
  const active: Row[] = [
    ...running.map((tab) => ({
      key: `tab:${tab.id}`,
      title: tab.title,
      note: t("running"),
      open: () => showTab(tab.id),
    })),
    ...conversations
      .filter((c) => c.status === "in_progress" && !runningIds.has(c.id))
      .map((c) => ({
        key: `conv:${c.id}`,
        title: c.title ?? `#${c.id}`,
        note: t("inProgress"),
        open: () => {
          openConversations()
          openTab(c.folder_id, c.id, c.agent_type, true)
        },
      })),
    ...(roster ?? [])
      .filter((b) => !b.roster.hidden && b.live?.work === "busy")
      .map((b) => ({
        key: `bot:${b.id}`,
        title: botName(b),
        note: t("working"),
        open: () => openBot(b.id, b.kind === "primary"),
      })),
  ]

  const when = new Intl.DateTimeFormat(locale, {
    weekday: "short",
    hour: "2-digit",
    minute: "2-digit",
  })
  const agenda: Row[] = automations
    .filter((a) => a.enabled && a.next_run_at)
    .sort((a, b) => Date.parse(a.next_run_at!) - Date.parse(b.next_run_at!))
    .map((a) => ({
      key: `auto:${a.id}`,
      title: a.name,
      note: when.format(new Date(a.next_run_at!)),
      open: () => setRoute("automations"),
    }))

  return (
    <div
      className="grid shrink-0 grid-cols-4 gap-1 px-1.5 pt-1.5"
      data-phantom-shortcuts=""
    >
      <ListShortcut
        icon={Inbox}
        label={t("inbox")}
        rows={inbox}
        empty={t("inboxEmpty")}
        urgent
      />
      <ListShortcut
        icon={SquareActivity}
        label={t("active")}
        rows={active}
        empty={t("activeEmpty")}
      />
      <ListShortcut
        icon={CalendarClock}
        label={t("agenda")}
        rows={agenda}
        empty={t("agendaEmpty")}
      />
      <button
        type="button"
        className={TILE_CLASS}
        onClick={() => setSearchOpen(true)}
      >
        <Tile icon={Search} label={t("search")} />
      </button>
    </div>
  )
}
