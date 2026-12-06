import { Briefcase, Timer } from 'reicon-react'
import { cn } from 'cn'
import type { TaskSla } from '@orbit/api/generated/types.gen'
import { formatSlaMinutes, SLA_BUSINESS_HOURS_NOTE, SLA_TIMER_LABELS, slaTimers, slaTone } from '@orbit/api/sla'
import { Tip } from '@/components/common/Tip'
import { fullDate, timeOfDay } from '@/lib/format'
import { useMinute } from '@/lib/useMinute'
import { SLA_TONE_CLASS } from '@/features/tasks/slaLib'
import { PropertyGroup } from './TaskPropertyParts'

const when = (iso: string) => `${fullDate(iso)}, ${timeOfDay(iso)}`

/**
 * The task's SLA timers in the properties sidebar: one line per timer with its countdown or outcome; the tooltip gives
 * the target, the due time, when it turns at risk and when it was met. A timer that counts business hours has a
 * briefcase mark. Nothing for a task without timers. Refreshes each minute.
 */
export function TaskSlaTimers({ sla }: { sla: TaskSla | null | undefined }) {
  return sla && (sla.first_response || sla.resolution) ? <SlaTimerLines sla={sla} /> : null
}

function SlaTimerLines({ sla }: { sla: TaskSla }) {
  const now = useMinute()
  const timers = slaTimers(sla, now)
  return (
    <PropertyGroup title="SLA">
      <ul aria-label="SLA timers" className="flex flex-col gap-1">
        {timers.map((summary) => {
          const timer = summary.kind === 'first_response' ? sla.first_response : sla.resolution
          if (!timer) return null
          const detail = [
            `Target ${formatSlaMinutes(timer.target_minutes)}${timer.business_hours ? ' of business hours' : ''}`,
            !timer.met_at && summary.state !== 'breached' && timer.warn_at ? `At risk from ${when(timer.warn_at)}` : null,
            `Due ${when(timer.due_at)}`,
            timer.met_at ? `Met ${when(timer.met_at)}` : null,
            summary.state === 'paused' ? 'Paused while the task is in a status that pauses the SLA' : null,
          ].filter(Boolean).join(' · ')
          return (
            <li key={summary.kind} data-state={summary.state} className="flex items-center gap-2 text-[0.8125rem] max-[899px]:text-xs">
              <Timer className="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
              <span className="text-muted-foreground">{SLA_TIMER_LABELS[summary.kind]}</span>
              <Tip label={detail}>
                <span tabIndex={0} className={cn('rounded-sm font-medium whitespace-nowrap tabular-nums outline-none focus-visible:ring-3 focus-visible:ring-ring/50', SLA_TONE_CLASS[slaTone(summary.state)])}>
                  {summary.label}
                </span>
              </Tip>
              {timer.business_hours ? (
                <Tip label={SLA_BUSINESS_HOURS_NOTE}>
                  <span tabIndex={0} data-business-hours="" aria-label={SLA_BUSINESS_HOURS_NOTE} className="inline-flex rounded-sm text-muted-foreground outline-none focus-visible:ring-3 focus-visible:ring-ring/50">
                    <Briefcase className="size-3.5" aria-hidden="true" />
                  </span>
                </Tip>
              ) : null}
            </li>
          )
        })}
      </ul>
    </PropertyGroup>
  )
}
