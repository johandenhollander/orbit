/** SLA timers of tasks (docs/specs/2026-12-05-sla-timers.md), shared by the web and mobile apps. */
import type { ProjectSlaCalendar, ProjectSlaInterval, TaskSla, TaskSlaTimer } from './generated/types.gen'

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
  const minutesLeft = (Date.parse(timer.due_at) - now.getTime()) / 60_000
  let state = slaTimerState(timer)
  // the scan marks a warning at most a minute late: past `warn_at` (the 80 % point, in the timer's clock) a running
  // timer is at risk already, as the SLA filter counts it
  if (state === 'running' && minutesLeft > 0 && timer.warn_at && Date.parse(timer.warn_at) <= now.getTime()) state = 'at_risk'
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

/** Why a timer counts only part of the day: shown with each business-hours timer. */
export const SLA_BUSINESS_HOURS_NOTE = 'Counts business hours only'

// ---- filter and sort (spec "Filter and sort")

/** A task's SLA state for the `sla` filter, worst first: the server picks the worst that applies. */
export type SlaFilterState = 'breached' | 'at_risk' | 'paused' | 'running' | 'met' | 'met_late' | 'none'

export const SLA_FILTER_STATES: readonly SlaFilterState[] = ['breached', 'at_risk', 'paused', 'running', 'met', 'met_late', 'none']

export const SLA_FILTER_LABELS: Record<SlaFilterState, string> = {
  breached: 'Breached',
  at_risk: 'At risk',
  paused: 'Paused',
  running: 'Running',
  met: 'Met',
  met_late: 'Met late',
  none: 'No SLA',
}

/** The name of the `sla` filter field and of the `sla_due` ordering. */
export const SLA_FILTER_FIELD_LABEL = 'SLA'
export const SLA_DUE_ORDER_LABEL = 'SLA due'

/** The label of a filter value; an unknown value reads as itself. */
export function slaFilterLabel(value: string): string {
  return (SLA_FILTER_LABELS as Record<string, string | undefined>)[value] ?? value
}

// ---- business hours (spec "Business hours")

/** ISO weekdays, Monday first, as the calendar's `day`. */
export const SLA_WEEKDAYS = [1, 2, 3, 4, 5, 6, 7] as const
export type SlaWeekday = (typeof SLA_WEEKDAYS)[number]

export const SLA_WEEKDAY_LABELS: Record<SlaWeekday, { short: string; long: string }> = {
  1: { short: 'Mon', long: 'Monday' },
  2: { short: 'Tue', long: 'Tuesday' },
  3: { short: 'Wed', long: 'Wednesday' },
  4: { short: 'Thu', long: 'Thursday' },
  5: { short: 'Fri', long: 'Friday' },
  6: { short: 'Sat', long: 'Saturday' },
  7: { short: 'Sun', long: 'Sunday' },
}

/** As the server allows. */
export const MAX_SLA_INTERVALS_PER_DAY = 4
export const MAX_SLA_HOLIDAYS = 400

/** The usual office week: Monday to Friday, 09:00–17:00, no holidays. */
export function defaultSlaCalendar(timezone: string): ProjectSlaCalendar {
  return { timezone, schedule: [1, 2, 3, 4, 5].map((day) => ({ day, start: '09:00', end: '17:00' })), holidays: [] }
}

/** The minute of the day of an `HH:MM` text (`24:00` only as an `end`), or null. Same rule as the server. */
export function slaTimeMinutes(text: string, end = false): number | null {
  const match = /^(\d{2}):(\d{2})$/.exec(text)
  if (!match) return null
  const hours = Number(match[1])
  const minutes = Number(match[2])
  if (minutes > 59) return null
  if (hours <= 23) return hours * 60 + minutes
  return end && hours === 24 && minutes === 0 ? 24 * 60 : null
}

/** Why one interval is not valid; null when it is. */
export function slaIntervalError(interval: Pick<ProjectSlaInterval, 'start' | 'end'>): string | null {
  const start = slaTimeMinutes(interval.start)
  const end = slaTimeMinutes(interval.end, true)
  if (start === null || end === null) return 'Use times such as 09:00 and 17:30 (24:00 for midnight).'
  return start < end ? null : 'The end must come after the start.'
}

/** Why one day's intervals are not valid (each one valid, at most 4, no overlap; touching is fine); null when they are. */
export function slaDayError(intervals: ReadonlyArray<Pick<ProjectSlaInterval, 'start' | 'end'>>): string | null {
  if (intervals.length > MAX_SLA_INTERVALS_PER_DAY) return `At most ${MAX_SLA_INTERVALS_PER_DAY} intervals a day.`
  if (intervals.some((interval) => slaIntervalError(interval) !== null)) return null
  const sorted = intervals.map((interval) => [slaTimeMinutes(interval.start)!, slaTimeMinutes(interval.end, true)!] as const).sort((a, b) => a[0] - b[0])
  return sorted.some((interval, index) => index > 0 && interval[0] < sorted[index - 1]![1]) ? 'The intervals overlap.' : null
}

/** Why a closed day is not valid (`YYYY-MM-DD`, a real date in 1970–2200); null when it is. */
export function slaHolidayError(text: string): string | null {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(text)
  if (!match) return 'Use a date such as 2026-12-25.'
  const [year, month, day] = [Number(match[1]), Number(match[2]), Number(match[3])]
  const date = new Date(Date.UTC(year, month - 1, day))
  if (date.getUTCFullYear() !== year || date.getUTCMonth() !== month - 1 || date.getUTCDate() !== day) return 'Use a date such as 2026-12-25.'
  return year < 1970 || year > 2200 ? 'Use a year between 1970 and 2200.' : null
}

export type SlaCalendarField = 'timezone' | 'schedule' | 'holidays'

/** The first problem of a calendar, by the field the server would name (`calendar.<field>`); null when it is valid. */
export function slaCalendarError(calendar: ProjectSlaCalendar): { field: SlaCalendarField; message: string } | null {
  if (!calendar.timezone.trim()) return { field: 'timezone', message: 'Choose a time zone.' }
  if (calendar.schedule.length === 0) return { field: 'schedule', message: 'Open at least one day.' }
  for (const day of SLA_WEEKDAYS) {
    const intervals = calendar.schedule.filter((interval) => interval.day === day)
    const error = intervals.map(slaIntervalError).find(Boolean) ?? slaDayError(intervals)
    if (error) return { field: 'schedule', message: `${SLA_WEEKDAY_LABELS[day].long}: ${error}` }
  }
  if (calendar.schedule.some((interval) => !SLA_WEEKDAYS.includes(interval.day as SlaWeekday))) return { field: 'schedule', message: 'Unknown weekday.' }
  const holidays = calendar.holidays ?? []
  if (holidays.length > MAX_SLA_HOLIDAYS) return { field: 'holidays', message: `At most ${MAX_SLA_HOLIDAYS} closed days.` }
  const bad = holidays.find((holiday) => slaHolidayError(holiday) !== null)
  return bad === undefined ? null : { field: 'holidays', message: `${bad}: ${slaHolidayError(bad)}` }
}

/** A calendar as the server returns it: intervals by day and start, holidays sorted without duplicates. */
export function normalizeSlaCalendar(calendar: ProjectSlaCalendar): ProjectSlaCalendar {
  const schedule = [...calendar.schedule].sort((a, b) => a.day - b.day || a.start.localeCompare(b.start))
  return { timezone: calendar.timezone, schedule, holidays: [...new Set(calendar.holidays ?? [])].sort() }
}

/** `Mon–Fri 09:00–17:00`, `Mon–Thu 09:00–12:00, 13:00–17:00 · Fri 09:00–12:00`: consecutive days with the same hours share one part. */
export function formatSlaSchedule(schedule: readonly ProjectSlaInterval[]): string {
  const hours = (day: number) =>
    schedule
      .filter((interval) => interval.day === day)
      .sort((a, b) => a.start.localeCompare(b.start))
      .map((interval) => `${interval.start}–${interval.end}`)
      .join(', ')
  const parts: string[] = []
  let first = 0
  for (let index = 0; index < SLA_WEEKDAYS.length; index++) {
    const day = SLA_WEEKDAYS[index]!
    const next = SLA_WEEKDAYS[index + 1]
    if (next !== undefined && hours(next) === hours(day)) continue
    const text = hours(day)
    if (text) {
      const from = SLA_WEEKDAY_LABELS[SLA_WEEKDAYS[first]!].short
      const to = SLA_WEEKDAY_LABELS[day].short
      parts.push(`${first === index ? from : `${from}–${to}`} ${text}`)
    }
    first = index + 1
  }
  return parts.length > 0 ? parts.join(' · ') : 'Closed every day'
}

/** The message of a refused policy save: the server names the field (`business_hours`, `calendar.timezone`, …) in the detail. */
export function slaPolicyErrorMessage(field: string | null | undefined): string | null {
  switch (field) {
    case 'business_hours':
      return 'A priority that counts business hours needs business hours: set them or turn the switch off.'
    case 'calendar.timezone':
      return 'The server does not know this time zone. Choose another one.'
    case 'calendar.schedule':
      return 'The business hours are not valid: each day needs times such as 09:00–17:00, at most 4 intervals and no overlap.'
    case 'calendar.holidays':
      return 'A closed day is not valid. Use dates between 1970 and 2200, at most 400.'
    case 'targets':
      return 'A target is out of range: use at most a year.'
    case 'priority':
      return 'A priority is unknown or listed twice.'
    default:
      return null
  }
}
