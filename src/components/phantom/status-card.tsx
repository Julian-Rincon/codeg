"use client"

/**
 * The session panel's status sections, one continuous card split by hairlines:
 * where the work is and what opens it, the automations with their switches, the
 * accounts' quota and the context window in use. Every figure comes from a
 * store the app already keeps; a section with nothing to say says so or is left
 * out. CPU, memory and disk are not here: nothing in the app reads them.
 */

import {
  useCallback,
  useEffect,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react"
import { useLocale, useTranslations } from "next-intl"
import { FolderClosed, GitBranch, SquareTerminal } from "lucide-react"
import { toast } from "sonner"

import { Skeleton } from "@/components/ui/skeleton"
import { Switch } from "@/components/ui/switch"
import {
  TONE_BAR,
  TONE_TEXT,
  UsageReportIcon,
  useReportTitle,
  useResetText,
  useWindowLabel,
} from "@/components/usage-limits/usage-limit-card"
import { VSCodeIcon } from "@/components/vscode-icon"
import { useConnectionStore } from "@/contexts/acp-connections-context"
import { useAutomationsView } from "@/contexts/automations-view-context"
import { useTerminalContext } from "@/contexts/terminal-context"
import { useWorkbenchRoute } from "@/contexts/workbench-route-context"
import { shownPercent, usageTone } from "@/lib/usage-limits/format"
import { useNow } from "@/lib/usage-limits/use-now"
import { useUsageViewPrefs } from "@/lib/usage-limits/view-prefs"
import { automationSetEnabled, openInCode } from "@/lib/api"
import { toErrorMessage } from "@/lib/app-error"
import {
  isDesktop,
  isRemoteDesktopWindow,
  revealItemInDir,
} from "@/lib/platform"
import type { Automation, UsageWindow } from "@/lib/types"
import { cn } from "@/lib/utils"
import { useAppWorkspaceStore } from "@/stores/app-workspace-store"
import { useConversationRuntimeStore } from "@/stores/conversation-runtime-store"
import { useTabStore } from "@/stores/tab-store"
import { useUsageLimitsStore } from "@/stores/usage-limits-store"

/** How long the quota may stay unread before it says it could not be. */
const LOAD_WAIT_MS = 10_000
const MAX_AUTOMATIONS = 4

const LINK = cn(
  "rounded-sm text-[0.6875rem] text-muted-foreground underline-offset-2 outline-none",
  "hover:text-foreground hover:underline focus-visible:ring-2 focus-visible:ring-ring"
)

function Section({
  title,
  action,
  children,
}: {
  title: string
  action?: ReactNode
  children: ReactNode
}) {
  return (
    <section aria-label={title} className="flex flex-col gap-2 p-3">
      <div className="flex items-baseline justify-between gap-2">
        <h3 className="text-[0.75rem] font-medium text-muted-foreground">
          {title}
        </h3>
        {action}
      </div>
      {children}
    </section>
  )
}

function OpenButton({
  label,
  onClick,
  disabled,
  children,
}: {
  label: string
  onClick: () => void
  disabled?: boolean
  children: ReactNode
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      title={label}
      aria-label={label}
      className="inline-flex size-7 shrink-0 items-center justify-center rounded-md text-muted-foreground outline-none transition-colors duration-150 hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-40 [&_svg]:size-3.5"
    >
      {children}
    </button>
  )
}

/** The active tab's folder, its branch and the ways to open it. */
function Environment() {
  const t = useTranslations("Phantom.visual")
  const tTree = useTranslations("Folder.fileTreeTab")
  const tabFolderId = useTabStore((s) => {
    const tab = s.tabs.find((x) => x.id === s.activeTabId)
    return tab && !tab.isChat ? tab.folderId : null
  })
  const folder = useAppWorkspaceStore((s) => {
    const found = s.allFolders.find((f) => f.id === tabFolderId)
    return found?.kind === "regular" ? found : null
  })
  const branch = useAppWorkspaceStore((s) =>
    folder ? (s.branches.get(folder.id) ?? folder.git_branch ?? null) : null
  )
  const { createTerminalInDirectory } = useTerminalContext()
  if (!folder) return null

  const terminal = async () => {
    const id = await createTerminalInDirectory(
      folder.path,
      tTree("terminalTitle", { name: folder.name })
    )
    if (!id) toast.error(tTree("toasts.openBuiltinTerminalFailed"))
  }

  return (
    <Section title={t("environment")}>
      <div className="flex min-w-0 items-center gap-2">
        <div className="min-w-0 flex-1" title={folder.path}>
          <p className="truncate text-[0.8125rem] text-foreground">
            {folder.alias || folder.name}
          </p>
          {branch ? (
            <p className="flex min-w-0 items-center gap-1 text-[0.6875rem] text-muted-foreground">
              <GitBranch className="size-3 shrink-0" aria-hidden />
              <span className="truncate">{branch}</span>
            </p>
          ) : null}
        </div>
        {/* Revealing works on the desktop only (a browser has no file
            manager to ask). */}
        <OpenButton
          label={tTree("openInFileManager")}
          disabled={!isDesktop() || isRemoteDesktopWindow()}
          onClick={() =>
            void revealItemInDir(folder.path).catch(() =>
              toast.error(tTree("toasts.openDirectoryFailed"))
            )
          }
        >
          <FolderClosed />
        </OpenButton>
        <OpenButton
          label={tTree("openInTerminal")}
          onClick={() => void terminal()}
        >
          <SquareTerminal />
        </OpenButton>
        <OpenButton
          label={tTree("openInCode")}
          disabled={isRemoteDesktopWindow()}
          onClick={() =>
            void openInCode(folder.path).catch((e) =>
              toast.error(tTree("toasts.openInCodeFailed"), {
                description: toErrorMessage(e),
              })
            )
          }
        >
          <VSCodeIcon />
        </OpenButton>
      </div>
    </Section>
  )
}

function AutomationRow({ automation }: { automation: Automation }) {
  const t = useTranslations("Phantom.visual")
  const locale = useLocale()
  const { refetch } = useAutomationsView()
  const [saving, setSaving] = useState<boolean | null>(null)
  const enabled = saving ?? automation.enabled
  const next =
    automation.enabled && automation.next_run_at
      ? new Intl.DateTimeFormat(locale, {
          weekday: "short",
          hour: "2-digit",
          minute: "2-digit",
        }).format(new Date(automation.next_run_at))
      : null

  const toggle = async (value: boolean) => {
    setSaving(value)
    try {
      await automationSetEnabled(automation.id, value)
      await refetch()
    } catch (e) {
      toast.error(toErrorMessage(e))
    } finally {
      setSaving(null)
    }
  }

  return (
    <li className="flex min-w-0 items-center gap-2">
      <div className="min-w-0 flex-1">
        <p className="truncate text-[0.8125rem] text-foreground">
          {automation.name}
        </p>
        <p className="truncate text-[0.6875rem] text-muted-foreground">
          {next
            ? t("nextRun", { when: next })
            : enabled
              ? "\u00A0"
              : t("paused")}
        </p>
      </div>
      <Switch
        checked={enabled}
        disabled={saving != null}
        onCheckedChange={(value) => void toggle(value)}
        aria-label={t("toggleAutomation", { name: automation.name })}
      />
    </li>
  )
}

function Automations() {
  const t = useTranslations("Phantom.visual")
  const { automations, loaded, refetch } = useAutomationsView()
  const [late, setLate] = useState(false)
  useEffect(() => {
    if (loaded) return
    const id = window.setTimeout(() => setLate(true), LOAD_WAIT_MS)
    return () => window.clearTimeout(id)
  }, [loaded])
  const { setRoute } = useWorkbenchRoute()
  return (
    <Section
      title={t("automations")}
      action={
        <button
          type="button"
          className={LINK}
          onClick={() => setRoute("automations")}
        >
          {t("manageAutomations")}
        </button>
      }
    >
      {!loaded ? (
        late ? (
          <p className="text-[0.75rem] text-muted-foreground" role="status">
            {t("loadError")}{" "}
            <button
              type="button"
              className={cn(LINK, "underline")}
              onClick={() => void refetch()}
            >
              {t("retry")}
            </button>
          </p>
        ) : (
          <Skeleton className="h-9 w-full rounded-md" />
        )
      ) : automations.length === 0 ? (
        <p className="text-[0.75rem] text-muted-foreground">
          {t("automationsEmpty")}
        </p>
      ) : (
        <ul className="flex flex-col gap-2">
          {automations.slice(0, MAX_AUTOMATIONS).map((a) => (
            <AutomationRow key={a.id} automation={a} />
          ))}
        </ul>
      )}
    </Section>
  )
}

/** One limit window in the card's narrow column: its name and figure, the
 *  bar, and when it resets on a line of its own. */
function QuotaWindow({ window, now }: { window: UsageWindow; now: number }) {
  const t = useTranslations("UsageLimits")
  const readout = useUsageViewPrefs((s) => s.readout)
  const label = useWindowLabel()
  const resetText = useResetText()
  const tone = usageTone(window.used_percent)
  const pct = shownPercent(window.used_percent, readout)
  const resets = resetText(window.resets_at, now)
  return (
    <div className="flex flex-col gap-1">
      <div className="flex items-baseline justify-between gap-2 text-[0.6875rem]">
        <span className="min-w-0 truncate text-muted-foreground">
          {label(window)}
        </span>
        <span className={cn("shrink-0 tabular-nums", TONE_TEXT[tone])}>
          {t(readout === "used" ? "percentUsed" : "percentLeft", { pct })}
        </span>
      </div>
      <div
        role="progressbar"
        aria-label={label(window)}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={pct}
        className="h-1 overflow-hidden rounded-full bg-muted"
      >
        <div
          className={cn("h-full rounded-full", TONE_BAR[tone])}
          style={{ width: `${pct}%` }}
        />
      </div>
      {resets ? (
        <p className="truncate text-[0.625rem] text-muted-foreground">
          {resets}
        </p>
      ) : null}
    </div>
  )
}

function Quota() {
  const t = useTranslations("Phantom.visual")
  const snapshot = useUsageLimitsStore((s) => s.snapshot)
  const ensure = useUsageLimitsStore((s) => s.ensure)
  const watch = useUsageLimitsStore((s) => s.watch)
  const reportTitle = useReportTitle()
  const { setRoute } = useWorkbenchRoute()
  const now = useNow(30_000)
  const [late, setLate] = useState(false)
  const loaded = snapshot !== null
  const enabled = snapshot?.settings.enabled ?? true

  useEffect(() => {
    ensure()
    if (loaded) return
    const id = window.setTimeout(() => setLate(true), LOAD_WAIT_MS)
    return () => window.clearTimeout(id)
  }, [ensure, loaded])
  // On screen is someone looking: the figures refresh as on the limits page.
  useEffect(
    () => (loaded && enabled ? watch() : undefined),
    [loaded, enabled, watch]
  )

  const reports = (snapshot?.reports ?? []).flatMap((report) => {
    const figures =
      report.state.kind === "available"
        ? report.state
        : report.state.kind === "unavailable"
          ? report.state.last
          : null
    return figures && figures.windows.length > 0
      ? [{ report, windows: figures.windows }]
      : []
  })

  return (
    <Section
      title={t("quota")}
      action={
        <button
          type="button"
          className={LINK}
          onClick={() => setRoute("usageLimits")}
        >
          {t("openUsage")}
        </button>
      }
    >
      {!loaded ? (
        late ? (
          <p className="text-[0.75rem] text-muted-foreground" role="status">
            {t("loadError")}{" "}
            <button
              type="button"
              className={cn(LINK, "underline")}
              onClick={ensure}
            >
              {t("retry")}
            </button>
          </p>
        ) : (
          <Skeleton className="h-9 w-full rounded-md" />
        )
      ) : reports.length === 0 ? (
        <p className="text-[0.75rem] text-muted-foreground">
          {t("quotaEmpty")}
        </p>
      ) : (
        reports.map(({ report, windows }) => (
          <div key={report.id} className="flex flex-col gap-1.5">
            <p className="flex min-w-0 items-center gap-1.5 text-[0.75rem] text-foreground">
              <UsageReportIcon report={report} className="size-3.5" />
              <span className="truncate">{reportTitle(report)}</span>
            </p>
            {windows.map((w) => (
              <QuotaWindow key={w.id} window={w} now={now} />
            ))}
          </div>
        ))
      )}
    </Section>
  )
}

/** The active conversation's context window: the live figure its connection
 *  states, or its transcript's. */
function Context() {
  const t = useTranslations("Phantom.visual")
  const locale = useLocale()
  const tabId = useTabStore((s) => s.activeTabId)
  const runtimeId = useTabStore((s) => {
    const tab = s.tabs.find((x) => x.id === s.activeTabId)
    return tab?.runtimeConversationId ?? tab?.conversationId ?? null
  })
  const stats = useConversationRuntimeStore((s) =>
    runtimeId != null
      ? (s.byConversationId.get(runtimeId)?.sessionStats ?? null)
      : null
  )
  const store = useConnectionStore()
  const subscribe = useCallback(
    (cb: () => void) => (tabId ? store.subscribeKey(tabId, cb) : () => {}),
    [store, tabId]
  )
  const read = useCallback(
    () => (tabId ? store.getConnection(tabId)?.usage : undefined),
    [store, tabId]
  )
  const live = useSyncExternalStore(subscribe, read, read)

  // A live `used: 0` is "no figure", as the composer's ring takes it.
  const hasLive = (live?.used ?? 0) > 0 && (live?.size ?? 0) > 0
  const used = hasLive ? live!.used : stats?.context_window_used_tokens
  const max = hasLive ? live!.size : stats?.context_window_max_tokens
  if (used == null || !max) return null
  const percent = Math.max(0, Math.min(100, (used / max) * 100))
  const short = new Intl.NumberFormat(locale, {
    notation: "compact",
    maximumFractionDigits: 1,
  })
  const detail = t("contextOf", {
    used: short.format(used),
    max: short.format(max),
  })

  return (
    <Section
      title={t("context")}
      action={
        <span className="text-[0.6875rem] tabular-nums text-muted-foreground">
          {detail}
        </span>
      }
    >
      <div
        role="meter"
        aria-label={t("context")}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={Math.round(percent)}
        aria-valuetext={detail}
        className="h-1 overflow-hidden rounded-full bg-muted"
      >
        <div
          className={cn(
            "h-full rounded-full",
            percent >= 90 ? "bg-destructive" : "bg-primary"
          )}
          style={{ width: `${percent}%` }}
        />
      </div>
    </Section>
  )
}

export function PhantomStatusCard() {
  const t = useTranslations("Phantom.visual")
  return (
    <div
      aria-label={t("statusCard")}
      role="group"
      className="phantom-status-card flex flex-col"
    >
      <Environment />
      <Automations />
      <Quota />
      <Context />
    </div>
  )
}
