/** SLA timers of tasks (docs/specs/2026-12-05-sla-timers.md), shared by the web and mobile apps. */
import type { TaskSla, TaskSlaTimer } from './generated/types.gen'

export type SlaTimerKind = 'first_response' | 'resolution'
export type SlaTimerState = 'met' | 'breached' | 'paused' | 'at_risk' | 'running'

/** The priorities that can have targets, most urgent first. */
export const SLA_PRIORITIES = ['urgent', 'high', 'medium', 'low'] as const

export const SLA_TIMER_LABELS: Record<SlaTimerKind, string> = {
  first_response: 'First response',
  resolution: 'Resolution',
}

/** The most a target can be: 366 days (as the server allows). */
export const MAX_SLA_MINUTES = 366 * 24 * 60

const UNITS: Array<[string, number]> = [
  ['d', 24 * 60],
  ['h', 60],
  ['m', 1],
]

/** `45m`, `4h`, `1d 2h`, `2d`. Zero and negative values give `0m`. */
export function formatSlaMinutes(minutes: number): string {
  let rest = Math.max(0, Math.round(minutes))
  if (rest === 0) return '0m'
  const parts: string[] = []
  for (const [unit, size] of UNITS) {
    const count = Math.floor(rest / size)
    if (count > 0) parts.push(`${count}${unit}`)
    rest -= count * size
    if (parts.length === 2) break
  }
  return parts.join(' ')
}

/**
 * Minutes in a target the person typed: `30m`, `4h`, `1.5h`, `1d`, `1d 4h`, or a bare `45` (minutes). Case and spaces
 * do not matter. Null for anything else, for zero and for more than a year.
 */
export function parseSlaMinutes(text: string): number | null {
  const input = text.trim().toLowerCase()
  if (input === '') return null
  let minutes: number
  if (/^\d+$/.test(input)) {
    minutes = Number(input)
  } else {
    const match = /^(?:(\d+(?:\.\d+)?)\s*d)?\s*(?:(\d+(?:\.\d+)?)\s*h)?\s*(?:(\d+)\s*m)?$/.exec(input)
    if (!match || (match[1] === undefined && match[2] === undefined && match[3] === undefined)) return null
    minutes = Math.round(Number(match[1] ?? 0) * 24 * 60 + Number(match[2] ?? 0) * 60) + Number(match[3] ?? 0)
  }
  return minutes >= 1 && minutes <= MAX_SLA_MINUTES ? minutes : null
}

export function slaTimerState(timer: TaskSlaTimer): SlaTimerState {
  const state = timer.state
  return state === 'met' || state === 'breached' || state === 'paused' || state === 'at_risk' ? state : 'running'
}

export interface SlaTimerSummary {
  kind: SlaTimerKind
  state: SlaTimerState
  /** Short text for a chip: `25m left`, `Breached 1h ago`, `Met`, `Paused`. */
  label: string
  /** Minutes until the due time; negative after it. */
  minutesLeft: number
}

/** What a timer says at `now`. */
export function slaTimerSummary(kind: SlaTimerKind, timer: TaskSlaTimer, now: Date): SlaTimerSummary {
  const state = slaTimerState(timer)
  const minutesLeft = (Date.parse(timer.due_at) - now.getTime()) / 60_000
  let label: string
  if (state === 'met') label = 'Met'
  else if (state === 'paused') label = 'Paused'
  else if (state === 'breached' && timer.met_at) label = 'Met late'
  else if (state === 'breached' || minutesLeft <= 0) label = `Breached ${formatSlaMinutes(-minutesLeft)} ago`
  else label = `${formatSlaMinutes(Math.ceil(minutesLeft))} left`
  return { kind, state, label, minutesLeft }
}

/** Both timers of a task, first response first; empty without timers. */
export function slaTimers(sla: TaskSla | null | undefined, now: Date): SlaTimerSummary[] {
  if (!sla) return []
  const timers: SlaTimerSummary[] = []
  if (sla.first_response) timers.push(slaTimerSummary('first_response', sla.first_response, now))
  if (sla.resolution) timers.push(slaTimerSummary('resolution', sla.resolution, now))
  return timers
}

/**
 * The timer a list row or board card shows: the open timer that is due first (a breached open timer before the
 * others), else null. A met timer, or a task whose timers are all met, shows no chip.
 */
export function slaChip(sla: TaskSla | null | undefined, now: Date): SlaTimerSummary | null {
  const open = slaTimers(sla, now).filter((timer) => timer.state !== 'met' && !(timer.state === 'breached' && sla && isMet(sla, timer.kind)))
  if (open.length === 0) return null
  return open.reduce((first, timer) => (timer.minutesLeft < first.minutesLeft ? timer : first))
}

function isMet(sla: TaskSla, kind: SlaTimerKind): boolean {
  return Boolean(kind === 'first_response' ? sla.first_response?.met_at : sla.resolution?.met_at)
}

/** Whether the state should draw attention (destructive color for breached, warning color for at risk). */
export function slaTone(state: SlaTimerState): 'danger' | 'warning' | 'muted' | 'default' {
  if (state === 'breached') return 'danger'
  if (state === 'at_risk') return 'warning'
  if (state === 'met' || state === 'paused') return 'muted'
  return 'default'
}

/** Inbox and push copy of an SLA notice (`sla_warning`, `sla_breached`); a missing timer reads as first response. */
export function slaNoticeCopy(kind: 'sla_warning' | 'sla_breached', timer: string | null | undefined): { title: string; body: string } {
  const which: SlaTimerKind = timer === 'resolution' ? 'resolution' : 'first_response'
  const label = SLA_TIMER_LABELS[which]
  if (kind === 'sla_warning') {
    return {
      title: `SLA at risk: ${label} due soon`,
      body: which === 'resolution' ? 'Solve the task before its SLA target passes.' : 'Answer the task before its SLA target passes.',
    }
  }
  return {
    title: `SLA breached: ${label} target missed`,
    body:
      which === 'resolution'
        ? 'The task was not solved within its SLA target.'
        : 'The task did not get a first response within its SLA target.',
  }
}
