import { useEffect, useMemo, useState } from 'react'
import { Link } from 'react-router'
import { Plus, X } from 'reicon-react'
import type { ProjectSla, ProjectSlaCalendar, ProjectSlaInterval } from '@orbit/api/generated/types.gen'
import { ApiProblem } from '@orbit/api/problem'
import {
  defaultSlaCalendar,
  formatSlaSchedule,
  MAX_SLA_HOLIDAYS,
  MAX_SLA_INTERVALS_PER_DAY,
  SLA_PRIORITIES,
  SLA_TIMER_LABELS,
  SLA_WEEKDAY_LABELS,
  SLA_WEEKDAYS,
  slaCalendarError,
  slaDayError,
  slaHolidayError,
  slaIntervalError,
  slaPolicyErrorMessage,
  slaTimeMinutes,
  type SlaTimerKind,
  type SlaWeekday,
} from '@orbit/api/sla'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { InfoTip } from '@/components/common/InfoTip'
import { SettingsCard } from '@/components/common/SettingsCard'
import { useWorkspace } from '@/features/workspaces/workspaceContext'
import { useProjectSla, useSetProjectSla } from '@/features/tasks/api/projects'
import type { TaskStatusDef } from '@/features/tasks/api/models'
import { PriorityIcon } from './PriorityIcon'
import { TaskStatusIcon } from './TaskStatusIcon'
import type { PendingProjectSave } from './ProjectGithubCard'
import { PRIORITY_LABEL } from '@/features/tasks/taskMeta'
import { projectSettingsPath } from '@/features/tasks/projectSettingsNav'
import { slaInputError, slaPolicyChanged, slaPolicyDraftFrom, slaPolicyFrom, type SlaDraft, type SlaPolicyDraft } from '@/features/tasks/slaLib'
import { TimeZonePicker } from '@/features/profile/components/TimeZonePicker'
import { currentTimeZone } from '@/features/profile/profileLib'

const BUSINESS_HELP = 'The timers of this priority count only the open hours of the business hours below, not nights, weekends or closed days.'

const TIMER_HELP: Record<SlaTimerKind, string> = {
  first_response: 'Met by the first comment of a workspace member other than the person who created the task.',
  resolution: 'Met when the task moves to a completed, cancelled or duplicate status.',
}

/**
 * A project's SLA: first-response and resolution targets per priority, the business hours that some priorities count
 * in, saved together with the Unsaved bar, and the statuses that pause the timers (set in the status editor).
 */
export function ProjectSlaCard({ projectId, statuses, readOnly, onPendingChange }: {
  projectId: string
  statuses: TaskStatusDef[]
  readOnly: boolean
  onPendingChange: (pending: PendingProjectSave | null) => void
}) {
  const { workspace } = useWorkspace()
  const query = useProjectSla(workspace.id, projectId)
  const pausing = statuses.filter((status) => status.pausesSla)
  return (
    <>
      {query.isPending ? (
        <p role="status" className="text-sm text-muted-foreground">Loading SLA targets…</p>
      ) : query.isError && !query.data ? (
        <p role="alert" className="text-sm text-destructive">
          The SLA targets could not be loaded. <Button variant="ghost" size="xs" onClick={() => void query.refetch()}>Retry</Button>
        </p>
      ) : (
        <SlaPolicyCards key={JSON.stringify(query.data)} projectId={projectId} policy={query.data} readOnly={readOnly} onPendingChange={onPendingChange} />
      )}
      <SettingsCard title="Paused statuses" description="While a task is in one of these statuses (for example “Waiting on customer”), its open SLA timers stand still.">
        <div className="flex flex-col gap-3">
          {pausing.length === 0 ? (
            <p className="text-sm text-muted-foreground">No status pauses the SLA.</p>
          ) : (
            <ul aria-label="Statuses that pause the SLA" className="flex flex-wrap gap-2">
              {pausing.map((status) => (
                <li key={status.id} className="inline-flex items-center gap-1.5 rounded-md bg-muted px-2 py-1 text-[0.8125rem] text-foreground">
                  <TaskStatusIcon status={status} size={12} />
                  {status.name}
                </li>
              ))}
            </ul>
          )}
          <Link to={projectSettingsPath(projectId, 'statuses')} className="self-start text-[0.8125rem] font-medium text-primary hover:underline">
            {readOnly ? 'View statuses' : 'Choose in Statuses'}
          </Link>
        </div>
      </SettingsCard>
    </>
  )
}

/** The targets table and the business hours with one draft; the parent keys it by the saved policy, so a save starts a fresh draft. */
function SlaPolicyCards({ projectId, policy, readOnly, onPendingChange }: {
  projectId: string
  policy: ProjectSla
  readOnly: boolean
  onPendingChange: (pending: PendingProjectSave | null) => void
}) {
  const { workspace } = useWorkspace()
  const setSla = useSetProjectSla(workspace.id, projectId)
  const save = setSla.mutate
  const [draft, setDraft] = useState<SlaPolicyDraft>(() => slaPolicyDraftFrom(policy))
  const dirty = slaPolicyChanged(draft, policy)
  // memoized: a new object each render would re-run the effect below, which re-renders the page
  const next = useMemo(() => slaPolicyFrom(draft, policy), [draft, policy])

  useEffect(() => {
    onPendingChange(dirty ? {
      reset: () => setDraft(slaPolicyDraftFrom(policy)),
      save: () => { if (next) save(next) },
      saving: !next || setSla.isPending,
    } : null)
    return () => onPendingChange(null)
  }, [dirty, next, policy, save, setSla.isPending, onPendingChange])

  const edit = (priority: keyof SlaDraft, kind: SlaTimerKind, text: string) =>
    setDraft((current) => ({ ...current, targets: { ...current.targets, [priority]: { ...current.targets[priority], [kind]: text } } }))
  const setBusiness = (priority: keyof SlaDraft, on: boolean) =>
    setDraft((current) => ({ ...current, business: { ...current.business, [priority]: on } }))
  const setCalendar = (calendar: ProjectSlaCalendar | null) =>
    setDraft((current) => ({
      ...current,
      calendar,
      // without business hours no priority can count them
      business: calendar ? current.business : Object.fromEntries(SLA_PRIORITIES.map((priority) => [priority, false])) as SlaPolicyDraft['business'],
    }))

  const hasCalendar = draft.calendar !== null
  const saveError = setSla.isError ? (setSla.error instanceof ApiProblem && setSla.error.status === 422 ? slaPolicyErrorMessage(setSla.error.detail) : null) : null
  const columns = 'grid grid-cols-[minmax(0,1fr)_minmax(0,10rem)_minmax(0,10rem)_minmax(0,8.5rem)] gap-3 max-[480px]:grid-cols-[minmax(0,5rem)_minmax(0,1fr)_minmax(0,1fr)_auto]'

  return (
    <>
      <SettingsCard
        title="SLA targets"
        description="How soon tasks get a first response and a resolution, per priority. Times count around the clock, or only in the business hours for a priority with Business hours on. A task without a priority has no SLA. New targets apply to new tasks, and to open tasks when their priority changes."
      >
        <div role="table" aria-label="SLA targets" className="flex flex-col gap-2">
          <div role="row" className={`${columns} items-center text-[0.8125rem] font-medium text-muted-foreground`}>
            <span role="columnheader">Priority</span>
            {(['first_response', 'resolution'] as const).map((kind) => (
              <span key={kind} role="columnheader" className="inline-flex items-center gap-1">
                {SLA_TIMER_LABELS[kind]}
                <InfoTip text={TIMER_HELP[kind]} />
              </span>
            ))}
            <span role="columnheader" className="inline-flex items-center gap-1">
              <span className="whitespace-nowrap max-[480px]:sr-only">Business hours</span>
              <InfoTip text={BUSINESS_HELP} />
            </span>
          </div>
          {SLA_PRIORITIES.map((priority) => (
            <div key={priority} role="row" className={`${columns} items-start`}>
              <span role="rowheader" className="inline-flex h-9 items-center gap-2 text-sm font-medium text-foreground">
                <PriorityIcon priority={priority} />
                {PRIORITY_LABEL[priority]}
              </span>
              {(['first_response', 'resolution'] as const).map((kind) => {
                const error = slaInputError(draft.targets[priority][kind])
                const errorId = `sla-${priority}-${kind}-error`
                return (
                  <span key={kind} role="cell" className="flex min-w-0 flex-col gap-1">
                    <Input
                      className="h-9"
                      aria-label={`${PRIORITY_LABEL[priority]}: ${SLA_TIMER_LABELS[kind].toLowerCase()} target`}
                      aria-invalid={error ? true : undefined}
                      aria-describedby={error ? errorId : undefined}
                      placeholder="No target"
                      disabled={readOnly}
                      value={draft.targets[priority][kind]}
                      onChange={(event) => edit(priority, kind, event.target.value)}
                    />
                    {error ? <span id={errorId} className="text-xs text-destructive">{error}</span> : null}
                  </span>
                )
              })}
              <span role="cell" className="flex h-9 items-center">
                <Switch
                  aria-label={`${PRIORITY_LABEL[priority]}: count business hours only`}
                  checked={draft.business[priority]}
                  disabled={readOnly || !hasCalendar}
                  onCheckedChange={(on) => setBusiness(priority, on)}
                />
              </span>
            </div>
          ))}
        </div>
        {!hasCalendar && !readOnly ? (
          <p className="mt-3 text-xs text-muted-foreground">Set business hours below to let a priority count only open hours.</p>
        ) : null}
        {setSla.isError ? (
          <p role="alert" className="mt-3 text-xs text-destructive">
            {saveError ?? 'Couldn’t save the SLA targets.'}{' '}
            {saveError ? null : <Button variant="ghost" size="xs" onClick={() => setSla.variables && setSla.mutate(setSla.variables)}>Retry</Button>}
          </p>
        ) : null}
      </SettingsCard>
      <BusinessHoursCard calendar={draft.calendar} readOnly={readOnly} onChange={setCalendar} />
    </>
  )
}

/**
 * The project's business hours: a time zone, open intervals per weekday and closed days. Without them every target
 * counts around the clock.
 */
function BusinessHoursCard({ calendar, readOnly, onChange }: {
  calendar: ProjectSlaCalendar | null
  readOnly: boolean
  onChange: (calendar: ProjectSlaCalendar | null) => void
}) {
  const [holiday, setHoliday] = useState('')
  const zone = () => currentTimeZone() ?? 'UTC'
  const description = 'When the timers of a priority with Business hours on run: the open hours of each weekday in one time zone, without closed days such as public holidays. A change applies to tasks created afterwards, and to open tasks when their priority changes.'

  if (!calendar) {
    return (
      <SettingsCard title="Business hours" description={description}>
        <div className="flex flex-col items-start gap-3">
          <p className="text-sm text-muted-foreground">No business hours. Every target counts around the clock.</p>
          {readOnly ? null : (
            <Button type="button" variant="outline" size="sm" onClick={() => onChange(defaultSlaCalendar(zone()))}>
              Set business hours
            </Button>
          )}
        </div>
      </SettingsCard>
    )
  }

  const error = slaCalendarError(calendar)
  const holidays = calendar.holidays ?? []
  const intervalsOf = (day: SlaWeekday) => calendar.schedule.filter((interval) => interval.day === day)
  const setDay = (day: SlaWeekday, intervals: Array<Pick<ProjectSlaInterval, 'start' | 'end'>>) => {
    // keep the week in day order, so a new interval lands under its day
    const schedule = SLA_WEEKDAYS.flatMap((item) => (item === day ? intervals.map((interval) => ({ day, ...interval })) : intervalsOf(item)))
    onChange({ ...calendar, schedule })
  }
  const holidayError = holiday ? slaHolidayError(holiday) ?? (holidays.includes(holiday) ? 'This day is closed already.' : null) : null
  const addHoliday = () => {
    if (!holiday || holidayError) return
    onChange({ ...calendar, holidays: [...holidays, holiday].sort() })
    setHoliday('')
  }

  return (
    <SettingsCard
      title="Business hours"
      description={description}
      actions={readOnly ? null : (
        <Button type="button" variant="ghost" size="sm" onClick={() => onChange(null)}>
          Remove business hours
        </Button>
      )}
    >
      <div className="flex flex-col gap-5">
        <div className="flex max-w-sm flex-col gap-1.5">
          <label htmlFor="sla-timezone" className="text-[0.8125rem] font-medium text-foreground">Time zone</label>
          {readOnly ? (
            <span id="sla-timezone" className="text-sm text-foreground">{calendar.timezone.replaceAll('_', ' ')}</span>
          ) : (
            <TimeZonePicker id="sla-timezone" value={calendar.timezone} clearable={false} onChange={(timezone) => onChange({ ...calendar, timezone })} />
          )}
        </div>

        <div className="flex flex-col gap-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-[0.8125rem] font-medium text-foreground">Open hours</span>
            {readOnly ? null : (
              <Button type="button" variant="link" size="xs" className="h-auto p-0" onClick={() => onChange({ ...calendar, schedule: defaultSlaCalendar(calendar.timezone).schedule })}>
                Use Mon–Fri 09:00–17:00
              </Button>
            )}
          </div>
          <ul aria-label="Open hours per weekday" className="flex flex-col gap-2">
            {SLA_WEEKDAYS.map((day) => {
              const intervals = intervalsOf(day)
              const open = intervals.length > 0
              const dayError = intervals.map(slaIntervalError).find(Boolean) ?? slaDayError(intervals)
              const errorId = `sla-day-${day}-error`
              return (
                <li key={day} className="flex flex-wrap items-start gap-x-3 gap-y-1.5">
                  <span className="flex h-8 w-28 shrink-0 items-center gap-2">
                    <Switch
                      size="sm"
                      aria-label={`Open on ${SLA_WEEKDAY_LABELS[day].long}`}
                      checked={open}
                      disabled={readOnly}
                      onCheckedChange={(on) => setDay(day, on ? [{ start: '09:00', end: '17:00' }] : [])}
                    />
                    <span className="text-sm text-foreground">{SLA_WEEKDAY_LABELS[day].long}</span>
                  </span>
                  <span className="flex min-w-0 flex-1 flex-col gap-1.5">
                    {open ? (
                      <span className="flex flex-wrap items-center gap-2">
                        {intervals.map((interval, index) => (
                          <span key={index} className="inline-flex items-center gap-1">
                            <Input
                              className="h-8 w-[4.5rem] text-center tabular-nums"
                              aria-label={`${SLA_WEEKDAY_LABELS[day].long} interval ${index + 1} start`}
                              aria-invalid={dayError ? true : undefined}
                              aria-describedby={dayError ? errorId : undefined}
                              placeholder="09:00"
                              disabled={readOnly}
                              value={interval.start}
                              onChange={(event) => setDay(day, intervals.map((item, at) => (at === index ? { start: event.target.value, end: item.end } : item)))}
                            />
                            <span aria-hidden="true" className="text-muted-foreground">–</span>
                            <Input
                              className="h-8 w-[4.5rem] text-center tabular-nums"
                              aria-label={`${SLA_WEEKDAY_LABELS[day].long} interval ${index + 1} end`}
                              aria-invalid={dayError ? true : undefined}
                              aria-describedby={dayError ? errorId : undefined}
                              placeholder="17:00"
                              disabled={readOnly}
                              value={interval.end}
                              onChange={(event) => setDay(day, intervals.map((item, at) => (at === index ? { start: item.start, end: event.target.value } : item)))}
                            />
                            {readOnly ? null : (
                              <Button
                                type="button"
                                variant="ghost"
                                size="icon-xs"
                                aria-label={`Remove ${SLA_WEEKDAY_LABELS[day].long} interval ${index + 1}`}
                                onClick={() => setDay(day, intervals.filter((_, at) => at !== index))}
                              >
                                <X aria-hidden="true" />
                              </Button>
                            )}
                          </span>
                        ))}
                        {readOnly || intervals.length >= MAX_SLA_INTERVALS_PER_DAY ? null : (
                          <Button
                            type="button"
                            variant="ghost"
                            size="icon-xs"
                            aria-label={`Add an interval on ${SLA_WEEKDAY_LABELS[day].long}`}
                            onClick={() => setDay(day, [...intervals, nextInterval(intervals)])}
                          >
                            <Plus aria-hidden="true" />
                          </Button>
                        )}
                      </span>
                    ) : (
                      <span className="flex h-8 items-center text-sm text-muted-foreground">Closed</span>
                    )}
                    {dayError ? <span id={errorId} className="text-xs text-destructive">{dayError}</span> : null}
                  </span>
                </li>
              )
            })}
          </ul>
          <p className="text-xs text-muted-foreground">{formatSlaSchedule(calendar.schedule)}</p>
        </div>

        <div className="flex flex-col gap-2">
          <span className="text-[0.8125rem] font-medium text-foreground">Closed days</span>
          {holidays.length === 0 ? (
            <p className="text-sm text-muted-foreground">No closed days.</p>
          ) : (
            <ul aria-label="Closed days" className="flex flex-wrap gap-2">
              {holidays.map((day) => (
                <li key={day} className="inline-flex items-center gap-1 rounded-md bg-muted py-0.5 pr-0.5 pl-2 text-[0.8125rem] text-foreground tabular-nums">
                  {day}
                  {readOnly ? null : (
                    <Button type="button" variant="ghost" size="icon-xs" aria-label={`Remove closed day ${day}`} onClick={() => onChange({ ...calendar, holidays: holidays.filter((item) => item !== day) })}>
                      <X aria-hidden="true" />
                    </Button>
                  )}
                </li>
              ))}
            </ul>
          )}
          {readOnly ? null : (
            <form
              className="flex flex-wrap items-start gap-2"
              onSubmit={(event) => {
                event.preventDefault()
                addHoliday()
              }}
            >
              <span className="flex flex-col gap-1">
                <Input
                  type="date"
                  className="h-8 w-44"
                  aria-label="Closed day"
                  aria-invalid={holidayError ? true : undefined}
                  aria-describedby={holidayError ? 'sla-holiday-error' : undefined}
                  value={holiday}
                  onChange={(event) => setHoliday(event.target.value)}
                />
                {holidayError ? <span id="sla-holiday-error" className="text-xs text-destructive">{holidayError}</span> : null}
              </span>
              <Button type="submit" variant="outline" size="sm" disabled={!holiday || Boolean(holidayError) || holidays.length >= MAX_SLA_HOLIDAYS}>
                Add closed day
              </Button>
            </form>
          )}
        </div>
        {error && error.field !== 'schedule' ? <p role="alert" className="text-xs text-destructive">{error.message}</p> : null}
        {error?.field === 'schedule' && calendar.schedule.length === 0 ? <p role="alert" className="text-xs text-destructive">{error.message}</p> : null}
      </div>
    </SettingsCard>
  )
}

/** A new interval an hour after the day's last one, for an hour (ending at 24:00 at the latest); 09:00–17:00 on an empty day. */
function nextInterval(intervals: ReadonlyArray<Pick<ProjectSlaInterval, 'start' | 'end'>>): Pick<ProjectSlaInterval, 'start' | 'end'> {
  const lastEnd = intervals.length > 0 ? slaTimeMinutes(intervals[intervals.length - 1]!.end, true) : null
  if (lastEnd === null) return { start: '09:00', end: '17:00' }
  const start = Math.min(lastEnd + 60, 23 * 60)
  const end = Math.min(start + 60, 24 * 60)
  const text = (minutes: number) => `${String(Math.floor(minutes / 60)).padStart(2, '0')}:${String(minutes % 60).padStart(2, '0')}`
  return { start: text(start), end: text(end) }
}
