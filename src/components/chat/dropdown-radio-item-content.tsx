"use client"

import { Badge } from "@/components/ui/badge"
import { cn } from "@/lib/utils"

interface DropdownRadioItemContentProps {
  label: string
  description?: string | null
  /** Localized "recommended" chip text, or null/absent for the usual row. Set it
   *  only on the value the AGENT recommends (ACP `recommendedValue`) — a claim
   *  independent of what is currently selected, which is the checkmark's job, so
   *  both can land on the same row or on different ones.
   *
   *  Passed in rather than translated here on purpose: every other label this
   *  leaf renders arrives the same way, and the callers all hold a translator
   *  already. */
  recommendedLabel?: string | null
  /** Localized short category chips ("Edit", "Fast", …) for the categories this
   *  model measurably wins at (`ModelScorecardEntry.strengths`), or absent when
   *  there's no scorecard data for this row. Rendered the same way as
   *  `recommendedLabel` — a claim about the model, not about selection state. */
  scorecardBadges?: string[] | null
  /** Localized "not available" chip text, shown when the backend reports
   *  `available === false` for this model — the model stays listed (never
   *  hidden), just visibly flagged. */
  unavailableLabel?: string | null
  /** Localized "out of tokens" chip text, shown when the scorecard reports
   *  `limited === true` for this model (a temporary quota/rate-limit hit,
   *  distinct from `unavailableLabel`'s permanent "not installed/reachable").
   *  The row stays selectable — the user decides whether to wait it out. */
  limitedLabel?: string | null
  /** Muted line under the description: either the measured metric summary
   *  ("14s/turn · 56 tok/s · 3% errors · 262k ctx") or a localized "not enough
   *  data yet" note. Absent when there's nothing to show at all. */
  scorecardLine?: string | null
  /** What goes after the label when it names a command that takes an argument
   *  (`[reconnect]`), shown in the label's line. It gives way first when the
   *  line is short, so a long hint never squeezes the label away. */
  hint?: string | null
  /** A short fact about the option (a model's reasoning-effort range), ahead
   *  of the description: on the label's line it would take the label's room.
   *  `asideTitle` is its tooltip, saying what it is. */
  aside?: string | null
  asideTitle?: string | null
}

export function DropdownRadioItemContent({
  label,
  description,
  recommendedLabel,
  scorecardBadges,
  unavailableLabel,
  limitedLabel,
  scorecardLine,
  hint,
  aside,
  asideTitle,
}: DropdownRadioItemContentProps) {
  const normalizedDescription = description?.trim()
  const badge = recommendedLabel?.trim()
  const unavailable = unavailableLabel?.trim()
  const limited = limitedLabel?.trim()
  const strengthBadges = (scorecardBadges ?? []).filter((b) => b.trim())
  const line = scorecardLine?.trim()
  const normalizedHint = hint?.trim()
  const normalizedAside = aside?.trim()

  return (
    <div
      className="w-full min-w-0"
      title={normalizedHint ? `${label} ${normalizedHint}` : label}
    >
      {/* The label comes first: badges that do not fit beside it go under it,
          so a name is only cut when it is longer than the whole line. A
          scorecard row can carry a recommended chip plus several strength
          chips at once. */}
      <div
        className={cn(
          "flex min-w-0 items-center gap-x-1.5",
          (badge || strengthBadges.length > 0 || unavailable || limited) &&
            "flex-wrap"
        )}
      >
        <p className="min-w-0 truncate">{label}</p>
        {normalizedHint ? (
          <span className="min-w-0 shrink-[3] truncate font-mono text-xs text-muted-foreground">
            {normalizedHint}
          </span>
        ) : null}
        {badge ? (
          <Badge variant="outline" className="px-1 text-3xs font-normal">
            {badge}
          </Badge>
        ) : null}
        {strengthBadges.map((chip) => (
          <Badge
            key={chip}
            variant="outline"
            className="px-1 text-3xs font-normal text-[var(--phantom-accent)]"
          >
            {chip}
          </Badge>
        ))}
        {unavailable ? (
          <Badge
            variant="outline"
            className="px-1 text-3xs font-normal text-muted-foreground"
          >
            {unavailable}
          </Badge>
        ) : null}
        {limited ? (
          <Badge
            variant="outline"
            className="px-1 text-3xs font-normal text-amber-600 dark:text-amber-400"
          >
            {limited}
          </Badge>
        ) : null}
      </div>
      {normalizedAside || normalizedDescription ? (
        <p className="text-muted-foreground mt-0.5 text-xs leading-snug whitespace-pre-wrap wrap-break-word">
          {normalizedAside ? (
            <span title={asideTitle?.trim() || undefined}>
              {normalizedAside}
            </span>
          ) : null}
          {normalizedAside && normalizedDescription ? " · " : null}
          {normalizedDescription}
        </p>
      ) : null}
      {line ? (
        <p className="text-muted-foreground mt-0.5 truncate text-3xs leading-snug">
          {line}
        </p>
      ) : null}
    </div>
  )
}
