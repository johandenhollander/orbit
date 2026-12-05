import { useSyncExternalStore } from 'react'

const listeners = new Set<() => void>()
let now = Date.now()
let timer: ReturnType<typeof setInterval> | null = null

function subscribe(listener: () => void) {
  listeners.add(listener)
  if (!timer) {
    now = Date.now()
    timer = setInterval(() => {
      now = Date.now()
      for (const notify of listeners) notify()
    }, 60_000)
  }
  return () => {
    listeners.delete(listener)
    if (listeners.size === 0 && timer) {
      clearInterval(timer)
      timer = null
    }
  }
}

const snapshot = () => now

/**
 * The current time, refreshed once a minute: for countdowns such as SLA timers. Every component shares one interval,
 * so a long task list does not start one per row.
 */
export function useMinute(): Date {
  const time = useSyncExternalStore(subscribe, snapshot, snapshot)
  return new Date(time)
}
