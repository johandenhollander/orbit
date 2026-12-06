import { SLA_BUSINESS_HOURS_NOTE, SLA_TIMER_LABELS, slaChip, type SlaTimerSummary, slaTimers, slaTone } from '@orbit/api/sla'
import type { TaskSla } from '@orbit/api/generated/types.gen'
import { useSyncExternalStore } from 'react'
import { View } from 'react-native'

import { slaTextClass, slaTimerDetail, type SlaTone } from '../../data/sla'
import { presenceColors, useTheme } from '../../theme'
import { HelpTip, Icon, Text } from '../../ui'

// One minute ticker for every timer on screen, so a long list keeps one interval, not one per row.
let minute = Date.now()
const listeners = new Set<() => void>()
let interval: ReturnType<typeof setInterval> | undefined

function subscribe(listener: () => void) {
  listeners.add(listener)
  if (!interval) {
    minute = Date.now()
    interval = setInterval(() => {
      minute = Date.now()
      listeners.forEach((notify) => notify())
    }, 60_000)
  }
  return () => {
    listeners.delete(listener)
    if (listeners.size === 0 && interval) {
      clearInterval(interval)
      interval = undefined
    }
  }
}

/** The time now, updated each minute: the SLA timers count down with it. */
export function useMinuteNow(): Date {
  const value = useSyncExternalStore(subscribe, () => minute)
  return new Date(value)
}

function useToneColor(tone: SlaTone) {
  const { colors } = useTheme()
  if (tone === 'danger') return colors.destructive
  // the amber the Drawer's warning row uses: the theme has no warning token
  if (tone === 'warning') return presenceColors.idle
  return tone === 'muted' ? colors.mutedForeground : colors.foreground
}

/** The task detail's SLA property: one row per timer, its label and a chip; a tap on the chip shows the due time. */
export function SlaTimers({ sla }: { sla: TaskSla }) {
  const now = useMinuteNow()
  const timers = slaTimers(sla, now)
  return (
    <View className="gap-1 max-w-full">
      {timers.map((timer) => (
        <SlaTimerRow key={timer.kind} sla={sla} timer={timer} />
      ))}
    </View>
  )
}

function SlaTimerRow({ sla, timer }: { sla: TaskSla; timer: SlaTimerSummary }) {
  const { scheme } = useTheme()
  const tone = slaTone(timer.state)
  const color = useToneColor(tone)
  const label = SLA_TIMER_LABELS[timer.kind]
  const business = Boolean((timer.kind === 'first_response' ? sla.first_response : sla.resolution)?.business_hours)
  const muted = useToneColor('muted')
  return (
    <HelpTip text={slaTimerDetail(sla, timer)} label={`${label}: ${timer.label}${business ? `, ${SLA_BUSINESS_HOURS_NOTE.toLowerCase()}` : ''}`} className="-ml-2 h-7 max-w-full flex-row items-center gap-1.5 px-1.5 rounded-lg active:bg-muted">
      <Icon name="clock" size={14} color={color} />
      <Text numberOfLines={1} className="font-noto-medium text-[12px] leading-[16px] text-muted-foreground">
        {label}
      </Text>
      <Text numberOfLines={1} className={`shrink font-noto-medium text-[12px] leading-[16px] ${slaTextClass(tone, scheme)}`}>
        {timer.label}
      </Text>
      {business ? <Icon name="briefcase" size={13} color={muted} /> : null}
    </HelpTip>
  )
}

/** The list row's SLA chip: the open timer that is due first, or nothing. */
export function SlaRowChip({ sla }: { sla: TaskSla | null | undefined }) {
  const now = useMinuteNow()
  const chip = slaChip(sla, now)
  if (!chip) return null
  return <SlaRowChipView chip={chip} />
}

function SlaRowChipView({ chip }: { chip: SlaTimerSummary }) {
  const { scheme } = useTheme()
  const tone = slaTone(chip.state)
  const color = useToneColor(tone === 'default' ? 'muted' : tone)
  const label = `${SLA_TIMER_LABELS[chip.kind]}: ${chip.label}`
  return (
    <View accessible accessibilityLabel={`SLA ${label}`} className="flex-row items-center gap-1 max-w-[180px]">
      <Icon name="clock" size={13} color={color} />
      <Text numberOfLines={1} className={`shrink text-[12px] leading-[16px] ${slaTextClass(tone === 'default' ? 'muted' : tone, scheme)}`}>
        {chip.label}
      </Text>
    </View>
  )
}
