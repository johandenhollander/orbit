import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, render, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { MemoryRouter, Route, Routes } from 'react-router'
import { WorkspaceContext } from '@/features/workspaces/workspaceContext'
import { ProjectSettingsPage } from './ProjectSettingsPage'
import { testWorkspace } from '@/test/workspace'

const originalFetch = globalThis.fetch
afterEach(() => { globalThis.fetch = originalFetch })

const workspace = testWorkspace()
const project = { id: 'project-1', workspace_id: 'workspace-1', name: 'Launch', key: 'ORB', color: '#e0457b', created_at: '', updated_at: '', version: 1 }
const status = (id: string, name: string, category: string, position: number) => ({
  id, workspace_id: 'workspace-1', project_id: 'project-1', name, description: '', color: '#8b8f98', category, position, version: 1,
})

function renderSettings(section: string, projectOverrides: Record<string, unknown> = {}, calls: Array<{ method: string; body: unknown }> = [], viewer = workspace) {
  globalThis.fetch = (async (input: RequestInfo | URL) => {
    const request = input as Request
    const path = new URL(request.url).pathname
    const method = request.method
    if (method === 'PATCH' && path.endsWith('/projects/project-1')) {
      const body = await request.json()
      calls.push({ method, body })
      return Response.json({ ...project, ...projectOverrides, ...body, version: 2 })
    }
    if (method !== 'GET') calls.push({ method, body: await request.json() })
    if (path.endsWith('/statuses')) return Response.json({ items: [status('todo', 'Todo', 'unstarted', 0), status('dup', 'Duplicate', 'duplicate', 1)], next_cursor: null })
    if (path.endsWith('/projects')) return Response.json({ items: [{ ...project, ...projectOverrides }], next_cursor: null })
    if (path.endsWith('/tasks')) return Response.json({ items: [], next_cursor: null })
    return Response.json({ type: 'about:blank', title: 'Not found', status: 404, detail: 'missing', code: 'not_found', instance: path, request_id: 'request-1' }, { status: 404, headers: { 'content-type': 'application/problem+json' } })
  }) as unknown as typeof fetch
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <WorkspaceContext.Provider value={{ workspace: viewer, workspaces: [viewer], selectWorkspace: () => {} }}>
        <MemoryRouter initialEntries={[`/tasks/projects/project-1/settings/${section}`]}>
          <Routes><Route path="/tasks/projects/:projectId/settings/:section?" element={<ProjectSettingsPage />} /></Routes>
        </MemoryRouter>
      </WorkspaceContext.Provider>
    </QueryClientProvider>,
  )
}

test('the Duplicate status is a locked system status: renamable, not deletable, no siblings', async () => {
  const view = renderSettings('statuses')
  expect(await view.findByRole('img', { name: 'System status' })).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Add duplicate status' })).toBeNull()
  expect(view.getByRole('button', { name: 'Add unstarted status' })).toBeTruthy()
  fireEvent.click(view.getByRole('button', { name: 'Duplicate actions' }))
  const remove = await view.findByRole('menuitem', { name: /Delete/ }, { timeout: 5000 })
  expect(remove.hasAttribute('data-disabled')).toBe(true)
  expect(view.getByRole('menuitem', { name: /Edit/ }).hasAttribute('data-disabled')).toBe(false)
}, 20000)

test('the last regular status still cannot be deleted even though Duplicate exists', async () => {
  const view = renderSettings('statuses')
  fireEvent.click(await view.findByRole('button', { name: 'Todo actions' }))
  const remove = await view.findByRole('menuitem', { name: /Delete/ }, { timeout: 5000 })
  expect(remove.hasAttribute('data-disabled')).toBe(true)
}, 20000)

test('sub-issue automations show the saved settings and save a switch at once', async () => {
  const calls: Array<{ method: string; body: unknown }> = []
  const view = renderSettings('sub-issues', { auto_close_parent: true, auto_close_sub_issues: false }, calls)
  const closeParent = await view.findByRole('switch', { name: 'Close parent when all sub-issues are done' })
  const closeChildren = view.getByRole('switch', { name: 'Close open sub-issues when parent is closed' })
  expect(closeParent.getAttribute('aria-checked')).toBe('true')
  expect(closeChildren.getAttribute('aria-checked')).toBe('false')
  await userEvent.click(closeChildren)
  await waitFor(() => expect(calls.filter((call) => call.method === 'PATCH')).toHaveLength(1))
  expect(calls.find((call) => call.method === 'PATCH')!.body).toEqual({
    name: 'Launch', key: 'ORB', color: '#e0457b', expected_version: 1, auto_close_parent: true, auto_close_sub_issues: true,
  })
}, 20000)

test('a second toggle right after the first carries the version the PATCH just returned, not a stale refetch', async () => {
  const calls: Array<{ method: string; body: unknown }> = []
  let projectsRequests = 0
  globalThis.fetch = (async (input: RequestInfo | URL) => {
    const request = input as Request
    const path = new URL(request.url).pathname
    const method = request.method
    if (method === 'PATCH' && path.endsWith('/projects/project-1')) {
      const body = (await request.json()) as { expected_version: number }
      calls.push({ method, body })
      return Response.json({ ...project, auto_close_parent: true, auto_close_sub_issues: true, ...body, version: body.expected_version + 1 })
    }
    if (path.endsWith('/statuses')) return Response.json({ items: [status('todo', 'Todo', 'unstarted', 0), status('dup', 'Duplicate', 'duplicate', 1)], next_cursor: null })
    if (path.endsWith('/projects')) {
      projectsRequests += 1
      // First load resolves; the background refetch the mutation's onSuccess triggers afterwards
      // never resolves in this test, so the second toggle's version must come from the PATCH
      // response written into the cache directly, not from that refetch landing.
      if (projectsRequests > 1) return new Promise<Response>(() => {})
      return Response.json({ items: [{ ...project, auto_close_parent: true, auto_close_sub_issues: false }], next_cursor: null })
    }
    if (path.endsWith('/tasks')) return Response.json({ items: [], next_cursor: null })
    return Response.json({ type: 'about:blank', title: 'Not found', status: 404, detail: 'missing', code: 'not_found', instance: path, request_id: 'request-1' }, { status: 404, headers: { 'content-type': 'application/problem+json' } })
  }) as unknown as typeof fetch
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const view = render(
    <QueryClientProvider client={client}>
      <WorkspaceContext.Provider value={{ workspace, workspaces: [workspace], selectWorkspace: () => {} }}>
        <MemoryRouter initialEntries={['/tasks/projects/project-1/settings/sub-issues']}>
          <Routes><Route path="/tasks/projects/:projectId/settings/:section?" element={<ProjectSettingsPage />} /></Routes>
        </MemoryRouter>
      </WorkspaceContext.Provider>
    </QueryClientProvider>,
  )

  const closeParent = await view.findByRole('switch', { name: 'Close parent when all sub-issues are done' })
  const closeChildren = view.getByRole('switch', { name: 'Close open sub-issues when parent is closed' })

  await userEvent.click(closeChildren)
  await waitFor(() => expect(calls.filter((call) => call.method === 'PATCH')).toHaveLength(1))
  await waitFor(() => expect(closeParent.hasAttribute('data-disabled')).toBe(false))

  await userEvent.click(closeParent)
  await waitFor(() => expect(calls.filter((call) => call.method === 'PATCH')).toHaveLength(2))

  const [first, second] = calls.filter((call) => call.method === 'PATCH')
  expect((first!.body as { expected_version: number }).expected_version).toBe(1)
  expect((second!.body as { expected_version: number }).expected_version).toBe(2)
}, 20000)

test('two quick toggles while the first save is in flight both persist, one PATCH after the other', async () => {
  const calls: Array<{ method: string; body: unknown }> = []
  let releaseFirst: () => void = () => {}
  const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve })
  globalThis.fetch = (async (input: RequestInfo | URL) => {
    const request = input as Request
    const path = new URL(request.url).pathname
    const method = request.method
    if (method === 'PATCH' && path.endsWith('/projects/project-1')) {
      const body = (await request.json()) as { expected_version: number }
      calls.push({ method, body })
      if (calls.length === 1) await firstGate
      return Response.json({ ...project, ...body, version: body.expected_version + 1 })
    }
    if (path.endsWith('/statuses')) return Response.json({ items: [status('todo', 'Todo', 'unstarted', 0)], next_cursor: null })
    if (path.endsWith('/projects')) return new Promise<Response>((resolve) => {
      // Only the first load resolves; later refetches hang so the queue must use the PATCH responses.
      if (calls.length === 0) resolve(Response.json({ items: [{ ...project, auto_close_parent: true, auto_close_sub_issues: false }], next_cursor: null }))
    })
    if (path.endsWith('/tasks')) return Response.json({ items: [], next_cursor: null })
    return Response.json({ type: 'about:blank', title: 'Not found', status: 404, detail: 'missing', code: 'not_found', instance: path, request_id: 'request-1' }, { status: 404, headers: { 'content-type': 'application/problem+json' } })
  }) as unknown as typeof fetch
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const view = render(
    <QueryClientProvider client={client}>
      <WorkspaceContext.Provider value={{ workspace, workspaces: [workspace], selectWorkspace: () => {} }}>
        <MemoryRouter initialEntries={['/tasks/projects/project-1/settings/sub-issues']}>
          <Routes><Route path="/tasks/projects/:projectId/settings/:section?" element={<ProjectSettingsPage />} /></Routes>
        </MemoryRouter>
      </WorkspaceContext.Provider>
    </QueryClientProvider>,
  )

  const closeParent = await view.findByRole('switch', { name: 'Close parent when all sub-issues are done' })
  const closeChildren = view.getByRole('switch', { name: 'Close open sub-issues when parent is closed' })

  fireEvent.click(closeChildren)
  await waitFor(() => expect(calls).toHaveLength(1))
  // The first PATCH is still pending: the other switch stays usable and shows the new value at once.
  expect(closeParent.hasAttribute('data-disabled')).toBe(false)
  fireEvent.click(closeParent)
  expect(closeParent.getAttribute('aria-checked')).toBe('false')
  expect(closeChildren.getAttribute('aria-checked')).toBe('true')
  expect(calls).toHaveLength(1)

  releaseFirst()
  await waitFor(() => expect(calls).toHaveLength(2))
  expect(calls.map((call) => call.body)).toEqual([
    { name: 'Launch', key: 'ORB', color: '#e0457b', expected_version: 1, auto_close_parent: true, auto_close_sub_issues: true },
    { name: 'Launch', key: 'ORB', color: '#e0457b', expected_version: 2, auto_close_parent: false, auto_close_sub_issues: true },
  ])
  await waitFor(() => expect(closeParent.getAttribute('aria-checked')).toBe('false'))
  expect(closeChildren.getAttribute('aria-checked')).toBe('true')
}, 20000)

const READ_ONLY_NOTE = 'You can view these settings. Changing them needs permission to manage this project.'

test('without projects.manage the statuses are listed read-only', async () => {
  const view = renderSettings('statuses', {}, [], testWorkspace('member'))
  expect(await view.findByText('Todo')).toBeTruthy()
  expect(view.getByText(READ_ONLY_NOTE)).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Add unstarted status' })).toBeNull()
  expect(view.queryByRole('button', { name: 'Todo actions' })).toBeNull()
}, 20000)

test('without projects.manage the general fields and sub-issue switches are disabled', async () => {
  const general = renderSettings('general', {}, [], testWorkspace('member'))
  expect((await general.findByLabelText('Name')).hasAttribute('disabled')).toBe(true)
  expect(general.getByText(READ_ONLY_NOTE)).toBeTruthy()
  general.unmount()
  const subIssues = renderSettings('sub-issues', {}, [], testWorkspace('member'))
  const toggle = await subIssues.findByRole('switch', { name: 'Close parent when all sub-issues are done' })
  expect(toggle.getAttribute('aria-disabled') === 'true' || toggle.hasAttribute('data-disabled') || toggle.hasAttribute('disabled')).toBe(true)
}, 20000)

test('a project grant of projects.manage makes the settings editable for a member', async () => {
  const view = renderSettings('statuses', {}, [], testWorkspace('member', { project_permissions: [{ project_id: 'project-1', permissions: ['projects.manage'] }] }))
  expect(await view.findByRole('button', { name: 'Add unstarted status' })).toBeTruthy()
  expect(view.queryByText(READ_ONLY_NOTE)).toBeNull()
}, 20000)

function renderSla(viewer = workspace, calls: Array<{ method: string; path: string; body: unknown }> = [], section = 'sla', refuse?: string) {
  let policy: unknown = { targets: [{ priority: 'urgent', first_response_minutes: 15, resolution_minutes: 240, business_hours: false }], calendar: null }
  globalThis.fetch = (async (input: RequestInfo | URL) => {
    const request = input as Request
    const path = new URL(request.url).pathname
    const method = request.method
    if (method !== 'GET') {
      const body = await request.json()
      calls.push({ method, path, body })
      if (path.endsWith('/sla') && refuse) {
        return Response.json({ type: 'about:blank', title: 'Validation failed', status: 422, detail: refuse, code: 'validation_failed', instance: path, request_id: 'request-1' }, { status: 422, headers: { 'content-type': 'application/problem+json' } })
      }
      if (path.endsWith('/sla')) {
        policy = body
        return Response.json(policy)
      }
      return Response.json({ ...status('todo', 'Todo', 'unstarted', 0), ...(body as object), version: 2 })
    }
    if (path.endsWith('/sla')) return Response.json(policy)
    if (path.endsWith('/statuses')) return Response.json({ items: [status('todo', 'Todo', 'unstarted', 0), { ...status('waiting', 'Waiting on customer', 'started', 1), pauses_sla: true }, status('dup', 'Duplicate', 'duplicate', 2)], next_cursor: null })
    if (path.endsWith('/projects')) return Response.json({ items: [project], next_cursor: null })
    if (path.endsWith('/tasks')) return Response.json({ items: [], next_cursor: null })
    return Response.json({ type: 'about:blank', title: 'Not found', status: 404, detail: 'missing', code: 'not_found', instance: path, request_id: 'request-1' }, { status: 404, headers: { 'content-type': 'application/problem+json' } })
  }) as unknown as typeof fetch
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={client}>
      <WorkspaceContext.Provider value={{ workspace: viewer, workspaces: [viewer], selectWorkspace: () => {} }}>
        <MemoryRouter initialEntries={[`/tasks/projects/project-1/settings/${section}`]}>
          <Routes><Route path="/tasks/projects/:projectId/settings/:section?" element={<ProjectSettingsPage />} /></Routes>
        </MemoryRouter>
      </WorkspaceContext.Provider>
    </QueryClientProvider>,
  )
}

test('the SLA page shows the saved targets and the pausing statuses, and saves edited targets with the Unsaved bar', async () => {
  const calls: Array<{ method: string; path: string; body: unknown }> = []
  const view = renderSla(workspace, calls)
  const urgentFirst = await view.findByRole('textbox', { name: 'Urgent: first response target' }) as HTMLInputElement
  expect(urgentFirst.value).toBe('15m')
  expect((view.getByRole('textbox', { name: 'Urgent: resolution target' }) as HTMLInputElement).value).toBe('4h')
  expect(view.getByRole('list', { name: 'Statuses that pause the SLA' }).textContent).toContain('Waiting on customer')

  // an invalid time shows why and cannot be saved
  await userEvent.type(view.getByRole('textbox', { name: 'High: first response target' }), 'soon')
  expect(await view.findByText(/Use a time such as/)).toBeTruthy()
  await userEvent.clear(view.getByRole('textbox', { name: 'High: first response target' }))
  await userEvent.type(view.getByRole('textbox', { name: 'High: first response target' }), '1h')
  await userEvent.click(await view.findByRole('button', { name: /Save/ }))
  await waitFor(() => expect(calls.filter((call) => call.path.endsWith('/sla'))).toHaveLength(1))
  expect(calls[0]).toEqual({
    method: 'PUT',
    path: '/api/v1/workspaces/workspace-1/projects/project-1/sla',
    body: {
      targets: [{ priority: 'urgent', first_response_minutes: 15, resolution_minutes: 240, business_hours: false }, { priority: 'high', first_response_minutes: 60, resolution_minutes: null, business_hours: false }],
      calendar: null,
    },
  })
}, 20000)

test('business hours: a switch needs a calendar, the quick default sets Mon–Fri, and closed days save with the policy', async () => {
  const calls: Array<{ method: string; path: string; body: unknown }> = []
  const view = renderSla(workspace, calls)
  const urgentBusiness = await view.findByRole('switch', { name: 'Urgent: count business hours only' })
  // no calendar yet: the switch is off limits, and the page says why
  expect(urgentBusiness.hasAttribute('data-disabled')).toBe(true)
  expect(view.getByText(/Set business hours below/)).toBeTruthy()

  await userEvent.click(view.getByRole('button', { name: 'Set business hours' }))
  expect(view.getByText('Mon–Fri 09:00–17:00')).toBeTruthy()
  expect(view.getByRole('switch', { name: 'Open on Saturday' }).getAttribute('aria-checked')).toBe('false')
  await userEvent.click(view.getByRole('switch', { name: 'Urgent: count business hours only' }))

  // an overlapping interval shows why, and blocks the save
  await userEvent.click(view.getByRole('button', { name: 'Add an interval on Monday' }))
  const start = view.getByRole('textbox', { name: 'Monday interval 2 start' })
  await userEvent.clear(start)
  await userEvent.type(start, '16:00')
  expect(await view.findByText('The intervals overlap.')).toBeTruthy()
  await userEvent.click(view.getByRole('button', { name: 'Remove Monday interval 2' }))

  fireEvent.change(view.getByLabelText('Closed day'), { target: { value: '2026-12-25' } })
  await userEvent.click(view.getByRole('button', { name: 'Add closed day' }))
  expect(view.getByRole('list', { name: 'Closed days' }).textContent).toContain('2026-12-25')

  await userEvent.click(await view.findByRole('button', { name: /Save/ }))
  await waitFor(() => expect(calls.filter((call) => call.path.endsWith('/sla'))).toHaveLength(1))
  const body = calls[0]!.body as { targets: unknown[]; calendar: { timezone: string; schedule: unknown[]; holidays: string[] } }
  expect(body.targets).toEqual([{ priority: 'urgent', first_response_minutes: 15, resolution_minutes: 240, business_hours: true }])
  expect(body.calendar.timezone).toBe(Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC')
  expect(body.calendar.schedule).toEqual([1, 2, 3, 4, 5].map((day) => ({ day, start: '09:00', end: '17:00' })))
  expect(body.calendar.holidays).toEqual(['2026-12-25'])
}, 20000)

test('a refused save names the field in words', async () => {
  const view = renderSla(workspace, [], 'sla', 'calendar.timezone')
  await view.findByRole('switch', { name: 'Urgent: count business hours only' })
  await userEvent.click(view.getByRole('button', { name: 'Set business hours' }))
  await userEvent.click(await view.findByRole('button', { name: /Save/ }))
  expect(await view.findByText(/does not know this time zone/)).toBeTruthy()
}, 20000)

test('without projects.manage the SLA targets are read-only', async () => {
  const view = renderSla(testWorkspace('member'))
  expect((await view.findByRole('textbox', { name: 'Urgent: first response target' })).hasAttribute('disabled')).toBe(true)
  expect(view.getByText(READ_ONLY_NOTE)).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Set business hours' })).toBeNull()
}, 20000)

test('the status editor saves the Pauses SLA switch, and pausing statuses carry a badge', async () => {
  const calls: Array<{ method: string; path: string; body: unknown }> = []
  const statuses = renderSla(workspace, calls, 'statuses')
  expect(await statuses.findByText('Pauses SLA')).toBeTruthy()
  fireEvent.click(statuses.getByRole('button', { name: 'Todo actions' }))
  fireEvent.click(await statuses.findByRole('menuitem', { name: /Edit/ }, { timeout: 5000 }))
  const toggle = await statuses.findByRole('switch', { name: 'Pauses SLA' })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  await userEvent.click(toggle)
  await userEvent.click(statuses.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(calls.filter((call) => call.method === 'PATCH')).toHaveLength(1))
  expect(calls.find((call) => call.method === 'PATCH')!.body).toMatchObject({ name: 'Todo', pauses_sla: true, expected_version: 1 })
}, 20000)
