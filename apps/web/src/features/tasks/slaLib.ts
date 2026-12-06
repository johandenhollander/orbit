import type { ProjectSla, ProjectSlaCalendar, ProjectSlaTarget } from '@orbit/api/generated/types.gen'
import { formatSlaMinutes, normalizeSlaCalendar, parseSlaMinutes, slaCalendarError, slaChip, SLA_PRIORITIES, type SlaTimerKind } from '@orbit/api/sla'
import type { Task } from './api/models'

export type SlaPriority = (typeof SLA_PRIORITIES)[number]

/** The text of each target input of the SLA settings, per priority and timer. An empty text is no target. */
export type SlaDraft = Record<SlaPriority, Record<SlaTimerKind, string>>

const COLUMN: Record<SlaTimerKind, 'first_response_minutes' | 'resolution_minutes'> = {
  first_response: 'first_response_minutes',
  resolution: 'resolution_minutes',
}

function savedMinutes(policy: ProjectSla, priority: SlaPriority, kind: SlaTimerKind): number | null {
  return policy.targets.find((target) => target.priority === priority)?.[COLUMN[kind]] ?? null
}

function savedText(policy: ProjectSla, priority: SlaPriority, kind: SlaTimerKind): string {
  const minutes = savedMinutes(policy, priority, kind)
  return minutes == null ? '' : formatSlaMinutes(minutes)
}

/** The inputs' texts for a saved policy (`4h`, `1d 2h`; empty without a target). */
export function slaDraftFrom(policy: ProjectSla): SlaDraft {
  const draft = {} as SlaDraft
  for (const priority of SLA_PRIORITIES) {
    draft[priority] = { first_response: savedText(policy, priority, 'first_response'), resolution: savedText(policy, priority, 'resolution') }
  }
  return draft
}

/** Why a typed target is not valid; null for a valid or empty one. */
export function slaInputError(text: string): string | null {
  if (text.trim() === '') return null
  return parseSlaMinutes(text) === null ? 'Use a time such as 30m, 4h, 1d or 1d 4h (at most a year).' : null
}

/**
 * The targets to save, most urgent first; a priority without a target is left out. Null while an input is not valid.
 * An input the person did not change keeps its saved minutes, also when its short text (`1d 2h`) rounds them.
 */
export function slaTargetsFrom(draft: SlaDraft, policy: ProjectSla, business: SlaBusinessDraft = slaBusinessFrom(policy)): ProjectSlaTarget[] | null {
  const targets: ProjectSlaTarget[] = []
  for (const priority of SLA_PRIORITIES) {
    const minutes = {} as Record<SlaTimerKind, number | null>
    for (const kind of ['first_response', 'resolution'] as const) {
      const text = draft[priority][kind]
      if (text.trim() === '') minutes[kind] = null
      else if (text === savedText(policy, priority, kind)) minutes[kind] = savedMinutes(policy, priority, kind)
      else {
        const parsed = parseSlaMinutes(text)
        if (parsed === null) return null
        minutes[kind] = parsed
      }
    }
    if (minutes.first_response !== null || minutes.resolution !== null) {
      targets.push({ priority, first_response_minutes: minutes.first_response, resolution_minutes: minutes.resolution, business_hours: business[priority] })
    }
  }
  return targets
}

/** Whether the draft differs from the saved policy. */
export function slaDraftChanged(draft: SlaDraft, policy: ProjectSla): boolean {
  const saved = slaDraftFrom(policy)
  return SLA_PRIORITIES.some((priority) => draft[priority].first_response !== saved[priority].first_response || draft[priority].resolution !== saved[priority].resolution)
}

/** Per priority: whether its timers count only business hours. */
export type SlaBusinessDraft = Record<SlaPriority, boolean>

export function slaBusinessFrom(policy: ProjectSla): SlaBusinessDraft {
  const draft = {} as SlaBusinessDraft
  for (const priority of SLA_PRIORITIES) draft[priority] = Boolean(policy.targets.find((target) => target.priority === priority)?.business_hours)
  return draft
}

/** The calendar of the settings: a copy of the saved one (holidays always a list), or null without business hours. */
export function slaCalendarDraftFrom(policy: ProjectSla): ProjectSlaCalendar | null {
  const calendar = policy.calendar
  return calendar ? { timezone: calendar.timezone, schedule: calendar.schedule.map((interval) => ({ ...interval })), holidays: [...(calendar.holidays ?? [])] } : null
}

const sameCalendar = (a: ProjectSlaCalendar | null, b: ProjectSlaCalendar | null | undefined) =>
  JSON.stringify(a ? normalizeSlaCalendar(a) : null) === JSON.stringify(b ? normalizeSlaCalendar(b) : null)

/** The whole policy editor: targets, business-hours switches and the calendar. */
export type SlaPolicyDraft = { targets: SlaDraft; business: SlaBusinessDraft; calendar: ProjectSlaCalendar | null }

export function slaPolicyDraftFrom(policy: ProjectSla): SlaPolicyDraft {
  return { targets: slaDraftFrom(policy), business: slaBusinessFrom(policy), calendar: slaCalendarDraftFrom(policy) }
}

/** Whether anything differs from the saved policy; a business-hours switch counts only on a priority with a target. */
export function slaPolicyChanged(draft: SlaPolicyDraft, policy: ProjectSla): boolean {
  if (slaDraftChanged(draft.targets, policy) || !sameCalendar(draft.calendar, policy.calendar)) return true
  const saved = slaBusinessFrom(policy)
  return SLA_PRIORITIES.some((priority) => draft.business[priority] !== saved[priority])
}

/**
 * The policy to save; null while an input is not valid: a target, the calendar, or a priority that counts business
 * hours without a calendar (the server would refuse it with `business_hours`).
 */
export function slaPolicyFrom(draft: SlaPolicyDraft, policy: ProjectSla): ProjectSla | null {
  const targets = slaTargetsFrom(draft.targets, policy, draft.business)
  if (!targets) return null
  if (draft.calendar && slaCalendarError(draft.calendar)) return null
  if (!draft.calendar && targets.some((target) => target.business_hours)) return null
  return { targets, calendar: draft.calendar ? normalizeSlaCalendar(draft.calendar) : null }
}

/** Text colour of an SLA timer's state: destructive when breached, amber at risk, muted when met or paused. */
export const SLA_TONE_CLASS: Record<'danger' | 'warning' | 'muted' | 'default', string> = {
  danger: 'text-destructive',
  warning: 'text-amber-600 dark:text-amber-400',
  muted: 'text-muted-foreground/70',
  default: 'text-muted-foreground',
}

/** Whether a task's row or card shows an SLA chip: it has an open timer (the time of day does not change this). */
export function hasSlaChip(task: Pick<Task, 'sla'>): boolean {
  return slaChip(task.sla, new Date()) !== null
}
