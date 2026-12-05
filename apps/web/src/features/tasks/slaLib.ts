import type { ProjectSla, ProjectSlaTarget } from '@orbit/api/generated/types.gen'
import { formatSlaMinutes, parseSlaMinutes, slaChip, SLA_PRIORITIES, type SlaTimerKind } from '@orbit/api/sla'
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
export function slaTargetsFrom(draft: SlaDraft, policy: ProjectSla): ProjectSlaTarget[] | null {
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
      targets.push({ priority, first_response_minutes: minutes.first_response, resolution_minutes: minutes.resolution })
    }
  }
  return targets
}

/** Whether the draft differs from the saved policy. */
export function slaDraftChanged(draft: SlaDraft, policy: ProjectSla): boolean {
  const saved = slaDraftFrom(policy)
  return SLA_PRIORITIES.some((priority) => draft[priority].first_response !== saved[priority].first_response || draft[priority].resolution !== saved[priority].resolution)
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
