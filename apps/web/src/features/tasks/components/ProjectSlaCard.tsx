import { useEffect, useMemo, useState } from 'react'
import { Link } from 'react-router'
import type { ProjectSla } from '@orbit/api/generated/types.gen'
import { SLA_PRIORITIES, SLA_TIMER_LABELS, type SlaTimerKind } from '@orbit/api/sla'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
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
import { slaDraftChanged, slaDraftFrom, slaInputError, slaTargetsFrom, type SlaDraft } from '@/features/tasks/slaLib'

const TIMER_HELP: Record<SlaTimerKind, string> = {
  first_response: 'Met by the first comment of a workspace member other than the person who created the task.',
  resolution: 'Met when the task moves to a completed, cancelled or duplicate status.',
}

/**
 * A project's SLA: first-response and resolution targets per priority, saved with the Unsaved bar, and the statuses
 * that pause the timers (set in the status editor).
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
        <SlaTargetsCard key={JSON.stringify(query.data.targets)} projectId={projectId} policy={query.data} readOnly={readOnly} onPendingChange={onPendingChange} />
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

/** The targets table with a draft; the parent keys it by the saved targets, so a save starts a fresh draft. */
function SlaTargetsCard({ projectId, policy, readOnly, onPendingChange }: {
  projectId: string
  policy: ProjectSla
  readOnly: boolean
  onPendingChange: (pending: PendingProjectSave | null) => void
}) {
  const { workspace } = useWorkspace()
  const setSla = useSetProjectSla(workspace.id, projectId)
  const save = setSla.mutate
  const [draft, setDraft] = useState<SlaDraft>(() => slaDraftFrom(policy))
  const dirty = slaDraftChanged(draft, policy)
  // memoized: a new array each render would re-run the effect below, which re-renders the page
  const targets = useMemo(() => slaTargetsFrom(draft, policy), [draft, policy])

  useEffect(() => {
    onPendingChange(dirty ? {
      reset: () => setDraft(slaDraftFrom(policy)),
      save: () => { if (targets) save({ targets }) },
      saving: !targets || setSla.isPending,
    } : null)
    return () => onPendingChange(null)
  }, [dirty, targets, policy, save, setSla.isPending, onPendingChange])

  const edit = (priority: keyof SlaDraft, kind: SlaTimerKind, text: string) =>
    setDraft((current) => ({ ...current, [priority]: { ...current[priority], [kind]: text } }))

  return (
    <SettingsCard
      title="SLA targets"
      description="How soon tasks get a first response and a resolution, per priority. Times count around the clock. A task without a priority has no SLA. New targets apply to new tasks, and to open tasks when their priority changes."
    >
      <div role="table" aria-label="SLA targets" className="flex flex-col gap-2">
        <div role="row" className="grid grid-cols-[minmax(0,1fr)_minmax(0,10rem)_minmax(0,10rem)] items-center gap-3 text-[0.8125rem] font-medium text-muted-foreground max-[480px]:grid-cols-[minmax(0,5.5rem)_minmax(0,1fr)_minmax(0,1fr)]">
          <span role="columnheader">Priority</span>
          {(['first_response', 'resolution'] as const).map((kind) => (
            <span key={kind} role="columnheader" className="inline-flex items-center gap-1">
              {SLA_TIMER_LABELS[kind]}
              <InfoTip text={TIMER_HELP[kind]} />
            </span>
          ))}
        </div>
        {SLA_PRIORITIES.map((priority) => (
          <div key={priority} role="row" className="grid grid-cols-[minmax(0,1fr)_minmax(0,10rem)_minmax(0,10rem)] items-start gap-3 max-[480px]:grid-cols-[minmax(0,5.5rem)_minmax(0,1fr)_minmax(0,1fr)]">
            <span role="rowheader" className="inline-flex h-9 items-center gap-2 text-sm font-medium text-foreground">
              <PriorityIcon priority={priority} />
              {PRIORITY_LABEL[priority]}
            </span>
            {(['first_response', 'resolution'] as const).map((kind) => {
              const error = slaInputError(draft[priority][kind])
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
                    value={draft[priority][kind]}
                    onChange={(event) => edit(priority, kind, event.target.value)}
                  />
                  {error ? <span id={errorId} className="text-xs text-destructive">{error}</span> : null}
                </span>
              )
            })}
          </div>
        ))}
      </div>
      {setSla.isError ? (
        <p role="alert" className="mt-3 text-xs text-destructive">
          Couldn’t save the SLA targets. <Button variant="ghost" size="xs" onClick={() => setSla.variables && setSla.mutate(setSla.variables)}>Retry</Button>
        </p>
      ) : null}
    </SettingsCard>
  )
}
