import { describe, expect, test } from 'bun:test'
import type { TaskSla, TaskSlaTimer } from './generated/types.gen'
import {
  defaultSlaCalendar,
  formatSlaMinutes,
  formatSlaSchedule,
  normalizeSlaCalendar,
  parseSlaMinutes,
  SLA_FILTER_LABELS,
  SLA_FILTER_STATES,
  slaCalendarError,
  slaChip,
  slaDayError,
  slaFilterLabel,
  slaHolidayError,
  slaIntervalError,
  slaNoticeCopy,
  slaPolicyErrorMessage,
  slaTimeMinutes,
  slaTimerSummary,
  slaTimers,
  slaTone,
} from './sla'

const now = new Date('2026-12-05T12:00:00Z')

function timer(overrides: Partial<TaskSlaTimer> = {}): TaskSlaTimer {
  return {
    target_minutes: 60,
    due_at: '2026-12-05T12:30:00Z',
    warn_at: '2026-12-05T12:18:00Z',
    business_hours: false,
    met_at: null,
    breached_at: null,
    state: 'running',
    ...overrides,
  }
}

describe('formatSlaMinutes', () => {
  test('uses the two largest units', () => {
    expect(formatSlaMinutes(45)).toBe('45m')
    expect(formatSlaMinutes(240)).toBe('4h')
    expect(formatSlaMinutes(90)).toBe('1h 30m')
    expect(formatSlaMinutes(24 * 60 + 125)).toBe('1d 2h')
    expect(formatSlaMinutes(0)).toBe('0m')
    expect(formatSlaMinutes(-5)).toBe('0m')
  })
})

describe('parseSlaMinutes', () => {
  test('reads minutes, hours and days', () => {
    expect(parseSlaMinutes('30')).toBe(30)
    expect(parseSlaMinutes('30m')).toBe(30)
    expect(parseSlaMinutes(' 4H ')).toBe(240)
    expect(parseSlaMinutes('1.5h')).toBe(90)
    expect(parseSlaMinutes('1d 4h')).toBe(1680)
    expect(parseSlaMinutes('2d')).toBe(2880)
  })

  test('refuses empty, zero, nonsense and more than a year', () => {
    expect(parseSlaMinutes('')).toBeNull()
    expect(parseSlaMinutes('0')).toBeNull()
    expect(parseSlaMinutes('soon')).toBeNull()
    expect(parseSlaMinutes('366d')).toBe(527040)
    expect(parseSlaMinutes('367d')).toBeNull()
  })
})

describe('slaTimerSummary', () => {
  test('running shows the time left, rounded up', () => {
    expect(slaTimerSummary('first_response', timer(), now).label).toBe('30m left')
  })

  test('breached open timer shows how long ago', () => {
    const summary = slaTimerSummary('resolution', timer({ due_at: '2026-12-05T11:00:00Z', state: 'breached' }), now)
    expect(summary.label).toBe('Breached 1h ago')
    expect(summary.state).toBe('breached')
  })

  test('a timer past due before the scan marked it reads as breached', () => {
    expect(slaTimerSummary('resolution', timer({ due_at: '2026-12-05T11:50:00Z' }), now).label).toBe('Breached 10m ago')
  })

  test('met, met late and paused', () => {
    expect(slaTimerSummary('resolution', timer({ state: 'met', met_at: '2026-12-05T11:00:00Z' }), now).label).toBe('Met')
    expect(
      slaTimerSummary('resolution', timer({ state: 'breached', met_at: '2026-12-05T13:00:00Z' }), now).label,
    ).toBe('Met late')
    expect(slaTimerSummary('resolution', timer({ state: 'paused' }), now).label).toBe('Paused')
  })

  test('an unknown state counts as running', () => {
    expect(slaTimerSummary('resolution', timer({ state: 'later' }), now).state).toBe('running')
  })
})

describe('slaChip', () => {
  test('no timers, no chip', () => {
    expect(slaChip(null, now)).toBeNull()
    expect(slaTimers(undefined, now)).toEqual([])
  })

  test('picks the open timer that is due first', () => {
    const sla: TaskSla = {
      paused: false,
      first_response: timer({ due_at: '2026-12-05T12:15:00Z', state: 'at_risk' }),
      resolution: timer({ due_at: '2026-12-05T16:00:00Z', target_minutes: 240 }),
    }
    expect(slaChip(sla, now)).toMatchObject({ kind: 'first_response', label: '15m left', state: 'at_risk' })
  })

  test('skips met timers, also a timer that was met late', () => {
    const sla: TaskSla = {
      paused: false,
      first_response: timer({ state: 'breached', met_at: '2026-12-05T11:40:00Z', due_at: '2026-12-05T11:30:00Z' }),
      resolution: timer({ due_at: '2026-12-05T14:00:00Z' }),
    }
    expect(slaChip(sla, now)).toMatchObject({ kind: 'resolution', label: '2h left' })
    expect(
      slaChip({ paused: false, first_response: timer({ state: 'met', met_at: '2026-12-05T11:00:00Z' }), resolution: null }, now),
    ).toBeNull()
  })
})

test('slaTone', () => {
  expect(slaTone('breached')).toBe('danger')
  expect(slaTone('at_risk')).toBe('warning')
  expect(slaTone('met')).toBe('muted')
  expect(slaTone('running')).toBe('default')
})

test('slaNoticeCopy', () => {
  expect(slaNoticeCopy('sla_warning', 'first_response').title).toBe('SLA at risk: First response due soon')
  expect(slaNoticeCopy('sla_breached', 'resolution')).toEqual({
    title: 'SLA breached: Resolution target missed',
    body: 'The task was not solved within its SLA target.',
  })
  expect(slaNoticeCopy('sla_breached', null).title).toBe('SLA breached: First response target missed')
})

describe('warn_at', () => {
  test('a running timer past its 80 % point reads as at risk before the scan marks it', () => {
    const summary = slaTimerSummary('first_response', timer({ warn_at: '2026-12-05T11:59:00Z' }), now)
    expect(summary.state).toBe('at_risk')
    expect(summary.label).toBe('30m left')
    expect(slaTimerSummary('first_response', timer(), now).state).toBe('running')
  })

  test('a paused or met timer stays as it is', () => {
    expect(slaTimerSummary('first_response', timer({ state: 'paused', warn_at: '2026-12-05T11:00:00Z' }), now).state).toBe('paused')
  })
})

describe('filter values', () => {
  test('every state has a label, worst first', () => {
    expect(SLA_FILTER_STATES.map((state) => SLA_FILTER_LABELS[state])).toEqual(['Breached', 'At risk', 'Paused', 'Running', 'Met', 'Met late', 'No SLA'])
    expect(slaFilterLabel('met_late')).toBe('Met late')
    expect(slaFilterLabel('later')).toBe('later')
  })
})

describe('business hours calendar', () => {
  test('times follow the server: 00:00 to 23:59, and 24:00 only as an end', () => {
    expect(slaTimeMinutes('09:30')).toBe(570)
    expect(slaTimeMinutes('24:00')).toBeNull()
    expect(slaTimeMinutes('24:00', true)).toBe(1440)
    expect(slaTimeMinutes('9:30')).toBeNull()
    expect(slaTimeMinutes('12:60')).toBeNull()
  })

  test('an interval needs valid times with the end after the start', () => {
    expect(slaIntervalError({ start: '09:00', end: '17:00' })).toBeNull()
    expect(slaIntervalError({ start: '22:00', end: '24:00' })).toBeNull()
    expect(slaIntervalError({ start: '17:00', end: '09:00' })).toContain('after')
    expect(slaIntervalError({ start: 'nine', end: '17:00' })).toContain('09:00')
  })

  test('a day allows touching intervals, not overlap or more than four', () => {
    expect(slaDayError([{ start: '09:00', end: '12:00' }, { start: '12:00', end: '17:00' }])).toBeNull()
    expect(slaDayError([{ start: '09:00', end: '13:00' }, { start: '12:00', end: '17:00' }])).toContain('overlap')
    const five = ['01', '03', '05', '07', '09'].map((hour) => ({ start: `${hour}:00`, end: `${hour}:30` }))
    expect(slaDayError(five)).toContain('4')
  })

  test('holidays are real dates between 1970 and 2200', () => {
    expect(slaHolidayError('2026-12-25')).toBeNull()
    expect(slaHolidayError('2026-02-30')).not.toBeNull()
    expect(slaHolidayError('1969-12-31')).toContain('1970')
    expect(slaHolidayError('25-12-2026')).not.toBeNull()
  })

  test('a calendar names the field the server would refuse', () => {
    const calendar = defaultSlaCalendar('Europe/Amsterdam')
    expect(slaCalendarError(calendar)).toBeNull()
    expect(slaCalendarError({ ...calendar, timezone: '' })?.field).toBe('timezone')
    expect(slaCalendarError({ ...calendar, schedule: [] })?.field).toBe('schedule')
    expect(slaCalendarError({ ...calendar, schedule: [...calendar.schedule, { day: 1, start: '16:00', end: '18:00' }] })?.message).toStartWith('Monday')
    expect(slaCalendarError({ ...calendar, holidays: ['2026-13-01'] })?.field).toBe('holidays')
  })

  test('the default is Monday to Friday, 09:00–17:00, and reads as one part', () => {
    const calendar = defaultSlaCalendar('Europe/Amsterdam')
    expect(calendar.schedule).toHaveLength(5)
    expect(formatSlaSchedule(calendar.schedule)).toBe('Mon–Fri 09:00–17:00')
    expect(formatSlaSchedule([])).toBe('Closed every day')
    expect(
      formatSlaSchedule([
        { day: 5, start: '09:00', end: '12:00' },
        { day: 1, start: '13:00', end: '17:00' },
        { day: 1, start: '09:00', end: '12:00' },
        { day: 2, start: '09:00', end: '12:00' },
        { day: 2, start: '13:00', end: '17:00' },
        { day: 7, start: '10:00', end: '14:00' },
      ]),
    ).toBe('Mon–Tue 09:00–12:00, 13:00–17:00 · Fri 09:00–12:00 · Sun 10:00–14:00')
  })

  test('normalizing orders intervals and drops duplicate holidays', () => {
    const calendar = normalizeSlaCalendar({
      timezone: 'UTC',
      schedule: [{ day: 2, start: '09:00', end: '17:00' }, { day: 1, start: '13:00', end: '17:00' }, { day: 1, start: '09:00', end: '12:00' }],
      holidays: ['2026-12-26', '2026-12-25', '2026-12-26'],
    })
    expect(calendar.schedule.map((interval) => `${interval.day} ${interval.start}`)).toEqual(['1 09:00', '1 13:00', '2 09:00'])
    expect(calendar.holidays).toEqual(['2026-12-25', '2026-12-26'])
  })

  test('a refused save names its field in words', () => {
    expect(slaPolicyErrorMessage('business_hours')).toContain('business hours')
    expect(slaPolicyErrorMessage('calendar.timezone')).toContain('time zone')
    expect(slaPolicyErrorMessage('something')).toBeNull()
  })
})
