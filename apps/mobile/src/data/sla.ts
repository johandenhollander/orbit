/** How the app shows a task's SLA timers; the timer text and state come from `@orbit/api/sla`, shared with the web. */
import { SLA_BUSINESS_HOURS_NOTE, SLA_TIMER_LABELS, type SlaTimerSummary, slaTone } from '@orbit/api/sla'
import type { TaskSla } from '@orbit/api/generated/types.gen'

import { fullDate, timeOfDay } from './format'

export type SlaTone = ReturnType<typeof slaTone>

/** The text class of a timer chip: destructive when breached, amber when at risk (as the Drawer's warning row), muted
 *  when met or paused. `scheme` picks the amber shade, as `dark:` does not work on native. */
export function slaTextClass(tone: SlaTone, scheme: 'light' | 'dark'): string {
  if (tone === 'danger') return 'text-destructive'
  if (tone === 'warning') return scheme === 'dark' ? 'text-amber-400' : 'text-amber-700'
  if (tone === 'muted') return 'text-muted-foreground'
  return 'text-foreground'
}

/** What a tap on a timer shows: its due time, when it turns at risk, when it was met or breached, and whether it counts
 *  business hours only. */
export function slaTimerDetail(sla: TaskSla, timer: SlaTimerSummary, locale?: string): string {
  const record = timer.kind === 'first_response' ? sla.first_response : sla.resolution
  if (!record) return ''
  const at = (iso: string) => `${fullDate(iso, locale)}, ${timeOfDay(iso, locale)}`
  const lines = [`${SLA_TIMER_LABELS[timer.kind]} due ${at(record.due_at)}`]
  if (!record.met_at && timer.state !== 'breached' && record.warn_at) lines.push(`At risk from ${at(record.warn_at)}`)
  if (record.met_at) lines.push(`Met ${at(record.met_at)}`)
  else if (record.breached_at) lines.push(`Breached ${at(record.breached_at)}`)
  if (sla.paused && !record.met_at) lines.push('Paused while the task waits')
  if (record.business_hours) lines.push(SLA_BUSINESS_HOURS_NOTE)
  return lines.join('\n')
}
