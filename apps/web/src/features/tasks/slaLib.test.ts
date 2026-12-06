import { expect, test } from 'bun:test'
import type { ProjectSla } from '@orbit/api/generated/types.gen'
import { defaultSlaCalendar } from '@orbit/api/sla'
import { hasSlaChip, slaDraftChanged, slaDraftFrom, slaInputError, slaPolicyChanged, slaPolicyDraftFrom, slaPolicyFrom, slaTargetsFrom } from './slaLib'

const policy: ProjectSla = {
  targets: [
    { priority: 'urgent', first_response_minutes: 15, resolution_minutes: 240, business_hours: false },
    { priority: 'medium', first_response_minutes: null, resolution_minutes: 1590, business_hours: false },
  ],
  calendar: null,
}

test('the draft shows each saved target as short text and an empty text for none', () => {
  const draft = slaDraftFrom(policy)
  expect(draft.urgent).toEqual({ first_response: '15m', resolution: '4h' })
  expect(draft.high).toEqual({ first_response: '', resolution: '' })
  expect(draft.medium).toEqual({ first_response: '', resolution: '1d 2h' })
  expect(slaDraftChanged(draft, policy)).toBe(false)
})

test('an untouched input keeps its saved minutes, also when the short text rounds them', () => {
  expect(slaTargetsFrom(slaDraftFrom(policy), policy)).toEqual(policy.targets)
})

test('edited inputs are parsed, empty priorities are left out, and an invalid input blocks the save', () => {
  const draft = slaDraftFrom(policy)
  draft.high = { first_response: '1h', resolution: '' }
  draft.urgent = { first_response: '', resolution: '' }
  expect(slaDraftChanged(draft, policy)).toBe(true)
  expect(slaTargetsFrom(draft, policy)).toEqual([
    { priority: 'high', first_response_minutes: 60, resolution_minutes: null, business_hours: false },
    { priority: 'medium', first_response_minutes: null, resolution_minutes: 1590, business_hours: false },
  ])
  draft.low = { first_response: 'soon', resolution: '' }
  expect(slaTargetsFrom(draft, policy)).toBeNull()
  expect(slaInputError('soon')).toContain('30m')
  expect(slaInputError('')).toBeNull()
  expect(slaInputError('1d 4h')).toBeNull()
})

test('a row shows an SLA chip only while a timer is open', () => {
  const timer = { target_minutes: 60, due_at: '2026-12-05T12:00:00Z', warn_at: '2026-12-05T11:48:00Z', business_hours: false, met_at: null, breached_at: null, state: 'running' }
  expect(hasSlaChip({ sla: null })).toBe(false)
  expect(hasSlaChip({ sla: { paused: false, first_response: timer, resolution: null } })).toBe(true)
  expect(hasSlaChip({ sla: { paused: false, first_response: { ...timer, met_at: '2026-12-05T11:00:00Z', state: 'met' }, resolution: null } })).toBe(false)
})

test('business hours need a calendar; the calendar and the switches count as changes', () => {
  const draft = slaPolicyDraftFrom(policy)
  expect(slaPolicyChanged(draft, policy)).toBe(false)
  expect(slaPolicyFrom(draft, policy)).toEqual(policy)

  draft.business.medium = true
  expect(slaPolicyChanged(draft, policy)).toBe(true)
  // no calendar: the server would refuse it, so there is nothing to save
  expect(slaPolicyFrom(draft, policy)).toBeNull()

  draft.calendar = defaultSlaCalendar('Europe/Amsterdam')
  draft.calendar.holidays = ['2026-12-26', '2026-12-25']
  const saved = slaPolicyFrom(draft, policy)!
  expect(saved.targets.find((target) => target.priority === 'medium')?.business_hours).toBe(true)
  expect(saved.calendar?.holidays).toEqual(['2026-12-25', '2026-12-26'])

  draft.calendar.schedule.push({ day: 1, start: '16:00', end: '18:00' })
  expect(slaPolicyFrom(draft, policy)).toBeNull()
})

test('a saved calendar in another order is no change', () => {
  const saved: ProjectSla = { ...policy, calendar: { timezone: 'UTC', schedule: [{ day: 1, start: '09:00', end: '17:00' }], holidays: ['2026-12-25'] } }
  const draft = slaPolicyDraftFrom(saved)
  expect(slaPolicyChanged(draft, saved)).toBe(false)
  draft.calendar!.holidays = []
  expect(slaPolicyChanged(draft, saved)).toBe(true)
})
