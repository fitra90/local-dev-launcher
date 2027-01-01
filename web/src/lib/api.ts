import { invoke } from '@tauri-apps/api/core'
import type {
  ActivityScope,
  ActivitySummary,
  BranchList,
  ChangedFile,
  CommitInfo,
  DayCommit,
  FileDiff,
  GraphData,
  HostingCatalog,
  HostingGuide,
  HubMeta,
  LogLine,
  OpenTarget,
  ProjectDetail,
  ProjectSummary,
  RunInfo,
} from '../../../shared/types.ts'

/**
 * The UI talks to the Rust backend through Tauri commands instead of the old HTTP API.
 * Command names mirror the upstream endpoints; argument objects use camelCase keys.
 */
async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args)
  } catch (error) {
    throw new Error(
      typeof error === 'string' ? error : error instanceof Error ? error.message : String(error),
    )
  }
}

export type CheckoutTarget = { branch: string } | { commit: string }

/** Run status arrives over Tauri events; this poll only picks up git changes made outside the app. */
export const PROJECT_POLL_MS = 15_000

export const api = {
  // Hosting guides aren't bundled in the Tauri build yet (the port needs a resource-bundling
  // decision). Stubbed so the UI shows an empty state instead of erroring.
  hosting: (): Promise<HostingCatalog> =>
    Promise.resolve({
      guides: [],
      warnings: ['Hosting guides are not bundled in this build yet.'],
    }),
  hostingGuide: (id: string): Promise<HostingGuide> =>
    Promise.reject(new Error(`Hosting guide "${id}" is not available in this build yet.`)),
  meta: () => call<HubMeta>('get_meta'),
  activity: (projectId?: string) => call<ActivitySummary>('get_activity', { project: projectId }),
  activityDay: (date: string, scope: ActivityScope, projectId?: string) =>
    call<DayCommit[]>('get_activity_day', { date, scope, project: projectId }),
  projects: () => call<ProjectSummary[]>('list_projects'),
  project: (id: string) => call<ProjectDetail>('get_project', { id }),
  doc: (id: string, worktree: string, path: string) =>
    call<{ path: string; content: string }>('read_doc', { id, worktree, path }),
  /** Repo images come back as data URLs (the upstream HTTP file endpoint's equivalent). */
  image: (id: string, worktree: string, path: string) =>
    call<string>('read_image', { id, worktree, path }),
  run: (id: string, worktree: string, service?: string) =>
    call<{ runs: RunInfo[] }>('run_services', { id, worktree, service }),
  stop: (id: string, worktree: string, service?: string) =>
    call<{ stopped: string[] }>('stop_services', { id, worktree, service }),
  restart: (id: string, worktree: string, service?: string) =>
    call<{ runs: RunInfo[] }>('restart_services', { id, worktree, service }),
  install: (id: string, worktree: string, all = false) =>
    call<{ steps: string[] }>('install', { id, worktree, all }),
  uninstall: (id: string, worktree: string) =>
    call<{ removed: string[] }>('uninstall', { id, worktree }),
  branches: (id: string, worktree: string) => call<BranchList>('list_branches', { id, worktree }),
  commits: (id: string, worktree: string, ref: string, skip = 0) =>
    call<CommitInfo[]>('list_commits', { id, worktree, reference: ref, skip }),
  graph: (id: string, worktree: string) => call<GraphData>('get_graph', { id, worktree }),
  checkout: (id: string, worktree: string, target: CheckoutTarget) =>
    call<{ ok: true }>(
      'checkout',
      'branch' in target
        ? { id, worktree, branch: target.branch }
        : { id, worktree, commit: target.commit },
    ),
  commit: (id: string, worktree: string, message: string, paths?: string[]) =>
    call<{ head: string }>('commit', { id, worktree, message, paths }),
  changes: (id: string, worktree: string) => call<ChangedFile[]>('list_changes', { id, worktree }),
  diff: (id: string, worktree: string, path: string, full = false) =>
    call<FileDiff>('file_diff', { id, worktree, path, full }),
  fetchAll: () => call<{ fetchedAt: number | null; failed: string[] }>('fetch_all'),
  fetch: (id: string) => call<{ ok: true }>('fetch_repo', { id }),
  pull: (id: string, worktree: string) => call<{ ok: true }>('pull', { id, worktree }),
  push: (id: string, worktree: string) => call<{ ok: true }>('push', { id, worktree }),
  open: (id: string, worktree: string, target: OpenTarget) =>
    call<{ ok: true }>('open_target', { id, worktree, target }),
  stopRun: (runId: string) => call<{ ok: true }>('stop_run', { runId }),
  /** The log backlog for a run; live lines arrive as "run-log" events. */
  getRunLogs: (runId: string) => call<LogLine[]>('get_run_logs', { runId }),
}