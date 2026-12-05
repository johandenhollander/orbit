import { expect, test } from 'bun:test'
import { slaTimers } from '@orbit/api/sla'
import type { TaskSla } from '@orbit/api/generated/types.gen'

import { slaTextClass, slaTimerDetail } from './sla'

const now = new Date('2026-12-05T12:00:00Z')
const timer = (fields: Partial<NonNullable<TaskSla['first_response']>>) => ({
  target_minutes: 30,
  due_at: '2026-12-05T12:20:00Z',
  met_at: null,
  breached_at: null,
  state: 'running',
  ...fields,
})

test('the tone picks the theme text class, amber by scheme', () => {
  expect(slaTextClass('danger', 'light')).toBe('text-destructive')
  expect(slaTextClass('warning', 'light')).toBe('text-amber-700')
  expect(slaTextClass('warning', 'dark')).toBe('text-amber-400')
  expect(slaTextClass('muted', 'dark')).toBe('text-muted-foreground')
  expect(slaTextClass('default', 'light')).toBe('text-foreground')
})

test('a tap names the due time and when the timer was met or breached', () => {
  const sla = {
    paused: false,
    first_response: timer({ met_at: '2026-12-05T12:05:00Z', state: 'met' }),
    resolution: timer({ due_at: '2026-12-05T11:00:00Z', breached_at: '2026-12-05T11:00:30Z', state: 'breached' }),
  } as TaskSla
  const [first, resolution] = slaTimers(sla, now)
  expect(slaTimerDetail(sla, first!, 'en-US').split('\n')[0]).toStartWith('First response due ')
  expect(slaTimerDetail(sla, first!, 'en-US').split('\n')[1]).toStartWith('Met ')
  expect(slaTimerDetail(sla, resolution!, 'en-US').split('\n')[1]).toStartWith('Breached ')
  const paused = { ...sla, paused: true, resolution: timer({ state: 'paused' }) } as TaskSla
  expect(slaTimerDetail(paused, slaTimers(paused, now)[1]!, 'en-US')).toEndWith('Paused while the task waits')
})
