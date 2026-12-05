import { describe, expect, test } from 'bun:test'
import type { TaskSla, TaskSlaTimer } from './generated/types.gen'
import { formatSlaMinutes, parseSlaMinutes, slaChip, slaNoticeCopy, slaTimerSummary, slaTimers, slaTone } from './sla'

const now = new Date('2026-12-05T12:00:00Z')

function timer(overrides: Partial<TaskSlaTimer> = {}): TaskSlaTimer {
  return {
    target_minutes: 60,
    due_at: '2026-12-05T12:30:00Z',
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
