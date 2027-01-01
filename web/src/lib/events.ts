import { useQueryClient } from '@tanstack/react-query'
import { useEffect } from 'react'
import { listen } from '@tauri-apps/api/event'
import type { FetchState, LogLine, RunInfo } from '../../../shared/types.ts'

/** Payload of the "run-log" event the Rust backend emits for each log batch. */
export interface RunLogEvent {
  runId: string
  lines: LogLine[]
}

/** Keeps project queries fresh by listening to the app's run-status and fetch events. */
export function useHubEvents(): void {
  const queryClient = useQueryClient()

  useEffect(() => {
    const dirty = new Set<string>()
    let timer: number | undefined
    let disposed = false
    const unsubs: (() => void)[] = []
    const track = (promise: Promise<() => void>) => {
      void promise.then((unsub) => {
        if (disposed) unsub()
        else unsubs.push(unsub)
      })
    }

    // Status changes arrive in bursts (start, ready, URL found), so refetches are coalesced.
    const flush = () => {
      timer = undefined
      void queryClient.invalidateQueries({ queryKey: ['projects'] })
      for (const id of dirty) void queryClient.invalidateQueries({ queryKey: ['project', id] })
      dirty.clear()
    }

    // The window just loaded, so everything needs a refetch (replaces SSE's "hello").
    void queryClient.invalidateQueries()
    track(
      listen<RunInfo>('run', (event) => {
        dirty.add(event.payload.projectId)
        timer ??= window.setTimeout(flush, 120)
      }),
    )
    // A finished fetch can change ahead/behind and pushed commits anywhere; the start of one
    // only needs the meta (for the spinner).
    track(
      listen<FetchState>('fetch', (event) => {
        void queryClient.invalidateQueries(
          event.payload.running ? { queryKey: ['meta'] } : undefined,
        )
      }),
    )

    return () => {
      disposed = true
      window.clearTimeout(timer)
      for (const unsub of unsubs) unsub()
    }
  }, [queryClient])
}