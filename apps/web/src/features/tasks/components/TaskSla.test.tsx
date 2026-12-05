import { expect, test } from 'bun:test'
import { render } from '@testing-library/react'
import type { TaskSla } from '@orbit/api/generated/types.gen'
import { SlaChip } from './TaskPropertyChips'
import { TaskSlaTimers } from './TaskSlaTimers'

const inMinutes = (minutes: number) => new Date(Date.now() + minutes * 60_000).toISOString()

const sla = (overrides: Partial<TaskSla> = {}): TaskSla => ({
  paused: false,
  first_response: { target_minutes: 30, due_at: inMinutes(-90), met_at: null, breached_at: inMinutes(-90), state: 'breached' },
  resolution: { target_minutes: 240, due_at: inMinutes(120), met_at: null, breached_at: null, state: 'running' },
  ...overrides,
})

test('the chip shows the open timer that is due first, red once it is breached', () => {
  const view = render(<SlaChip task={{ sla: sla() }} />)
  const chip = view.container.querySelector('[data-property="sla"]')!
  expect(chip.textContent?.trim()).toBe('Breached 1h 30m ago')
  expect(chip.getAttribute('aria-label')).toBe('First response SLA: Breached 1h 30m ago')
  expect(chip.className).toContain('text-destructive')
})

test('an at-risk timer is amber, and a task whose timers are met or absent shows no chip', () => {
  const atRisk = sla({ first_response: null, resolution: { target_minutes: 240, due_at: inMinutes(25), met_at: null, breached_at: null, state: 'at_risk' } })
  const view = render(<SlaChip task={{ sla: atRisk }} />)
  const chip = view.container.querySelector('[data-property="sla"]')!
  expect(chip.textContent?.trim()).toBe('25m left')
  expect(chip.className).toContain('text-amber-600')
  view.unmount()
  const met = sla({ first_response: { target_minutes: 30, due_at: inMinutes(-10), met_at: inMinutes(-20), breached_at: null, state: 'met' }, resolution: null })
  expect(render(<SlaChip task={{ sla: met }} />).container.querySelector('[data-property="sla"]')).toBeNull()
  expect(render(<SlaChip task={{ sla: null }} />).container.textContent).toBe('')
})

test('the task detail lists each timer with its state', () => {
  const view = render(<TaskSlaTimers sla={sla({ paused: true, resolution: { target_minutes: 240, due_at: inMinutes(120), met_at: null, breached_at: null, state: 'paused' } })} />)
  const items = view.getAllByRole('listitem')
  expect(items.map((item) => item.textContent?.trim())).toEqual(['First responseBreached 1h 30m ago', 'ResolutionPaused'])
  expect(items[0]!.getAttribute('data-state')).toBe('breached')
  expect(render(<TaskSlaTimers sla={null} />).container.textContent).toBe('')
})
