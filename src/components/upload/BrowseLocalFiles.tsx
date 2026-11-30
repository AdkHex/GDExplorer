import { useEffect, useRef, useState } from 'react'
import { open } from '@tauri-apps/plugin-dialog'
import { invoke } from '@tauri-apps/api/core'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { listen } from '@tauri-apps/api/event'
import {
  claimFreshLaunch,
  itemDisplayName,
  toStatusReason,
  useLocalUploadQueue,
  type DriveSource,
  type UploadItemSnapshot,
} from '@/store/local-upload-queue-store'
import { useUploadDestinationStore } from '@/store/upload-destination-store'
import { useTransferUiStore } from '@/store/transfer-ui-store'
import { useUploadHistory } from '@/store/upload-history-store'
import { useUIStore } from '@/store/ui-store'
import { TransferTable } from '@/components/transfers/TransferTable'
import { DriveLinkDialog } from '@/components/upload/DriveLinkDialog'
import { toast } from 'sonner'
import { logger } from '@/lib/logger'
import { notifyIfUnfocused, playCompletionSound } from '@/lib/notifications'
import { usePreferences } from '@/services/preferences'

function normalizeSelection(
  selection: string | string[] | null
): string[] | null {
  if (selection === null) return null
  return Array.isArray(selection) ? selection : [selection]
}

/**
 * The destination field lives in the left sidebar, which the user may have
 * collapsed - reveal it first, then focus, or the "fix it" hint goes nowhere.
 */
function focusDestinationInput() {
  useUIStore.getState().setLeftSidebarVisible(true)
  requestAnimationFrame(() => {
    const element = document.getElementById('destination-url')
    if (element instanceof HTMLInputElement) {
      element.focus()
      element.select()
    }
  })
}

export function BrowseLocalFiles() {
  const {
    items,
    addFiles,
    addFolders,
    setItemProgress,
    setItemStatus,
    resetItemsUploadState,
    resetStaleUploadState,
    recordUploadDestination,
    applySnapshot,
    addDriveItems,
    markInterrupted,
    remove: removeItem,
  } = useLocalUploadQueue()
  const recordFileProgress = useTransferUiStore(s => s.recordFileProgress)
  const recordItemSpeed = useTransferUiStore(s => s.recordItemSpeed)
  const recordFileList = useTransferUiStore(s => s.recordFileList)
  const clearFileProgress = useTransferUiStore(s => s.clearFileProgress)
  const { destinationError, destinationFolderId } = useUploadDestinationStore()
  const { data: preferences } = usePreferences()
  // Read through a ref inside the event listener: putting `preferences` in the
  // effect deps would tear down and re-register every upload listener whenever
  // a setting changes.
  const notifyOnCompletionRef = useRef(true)
  const notificationSoundRef = useRef(true)
  const [isBrowsing, setIsBrowsing] = useState(false)
  const [isDropActive, setIsDropActive] = useState(false)
  // Set only while Start is checking destinations and handing items over.
  const [isStarting, setIsStarting] = useState(false)
  const [driveLinksOpen, setDriveLinksOpen] = useState(false)
  // Rows a quit or restart cut off, when the app has just started; resumed
  // by themselves if the user asked for that in Preferences.
  const [interruptedAtLaunch, setInterruptedAtLaunch] = useState<string[]>([])
  const autoResumedRef = useRef(false)
  // Derived from the rows rather than kept as a flag: the flag was cleared
  // when a second Start failed its checks, which disabled Pause for the
  // uploads still running from the first, and a reload reset it outright.
  const isUploading =
    isStarting ||
    items.some(
      item =>
        item.status === 'preparing' ||
        item.status === 'uploading' ||
        item.status === 'paused'
    )

  // Files and folders are picked separately. Previously one "Browse" click
  // opened a file dialog and then unconditionally a folder dialog, so choosing
  // files always left you staring at a second picker.
  const handleBrowse = async (mode: 'files' | 'folder') => {
    if (isBrowsing) return
    setIsBrowsing(true)
    try {
      const selection = await open({
        multiple: true,
        directory: mode === 'folder',
        title: mode === 'folder' ? 'Select folders' : 'Select files',
      })
      const paths = normalizeSelection(selection) ?? []
      if (paths.length === 0) return
      if (mode === 'folder') addFolders(paths)
      else addFiles(paths)
    } finally {
      setIsBrowsing(false)
    }
  }

  useEffect(() => {
    notifyOnCompletionRef.current = preferences?.notifyOnCompletion ?? true
    notificationSoundRef.current = preferences?.notificationSound ?? true
  }, [preferences])

  useEffect(() => {
    let unlistenStatus: (() => void) | null = null
    let unlistenProgress: (() => void) | null = null
    let unlistenFileProgress: (() => void) | null = null
    let unlistenFileList: (() => void) | null = null
    let unlistenCompleted: (() => void) | null = null

    const setup = async () => {
      unlistenStatus = await listen<{
        itemId: string
        path: string
        kind: string
        status:
          | 'queued'
          | 'preparing'
          | 'uploading'
          | 'paused'
          | 'done'
          | 'failed'
        message?: string | null
        saEmail?: string | null
        reason?: string | null
      }>('upload:item_status', event => {
        const { itemId, status, message, saEmail, reason } = event.payload
        // Read the row before the status write so a finished item still has its
        // pre-completion fields (destination, size) to copy into history.
        const finished = useLocalUploadQueue
          .getState()
          .items.find(item => item.id === itemId)
        setItemStatus(
          itemId,
          status,
          message ?? null,
          saEmail ?? null,
          toStatusReason(reason)
        )

        if (status === 'done' && finished) {
          const isDrive = finished.kind === 'drive'
          useUploadHistory.getState().record({
            name: itemDisplayName(finished),
            path: finished.path,
            kind: (
              isDrive
                ? finished.sourceIsFolder !== false
                : finished.kind === 'folder'
            )
              ? 'folder'
              : 'file',
            driveSource: isDrive
              ? {
                  id: finished.path.replace(/^drive:/, ''),
                  isFolder: finished.sourceIsFolder !== false,
                  resourceKey: finished.resourceKey ?? null,
                }
              : null,
            totalBytes: finished.totalBytes ?? null,
            // Where it actually went; the sidebar may point elsewhere later.
            destinationFolderId:
              finished.uploadedToFolderId ??
              finished.destinationFolderId ??
              useUploadDestinationStore.getState().destinationFolderId ??
              null,
            destinationLabel: finished.destinationLabel ?? null,
          })
        }
      })

      unlistenProgress = await listen<{
        itemId: string
        path: string
        bytesSent: number
        totalBytes: number
        speedBytesPerSec?: number | null
      }>('upload:progress', event => {
        const { itemId, bytesSent, totalBytes, speedBytesPerSec } =
          event.payload
        setItemProgress(itemId, bytesSent, totalBytes)
        recordItemSpeed(itemId, speedBytesPerSec)
      })

      unlistenFileProgress = await listen<{
        itemId: string
        filePath: string
        bytesSent: number
        totalBytes: number
        speedBytesPerSec?: number | null
      }>('upload:file_progress', event => {
        const { itemId, filePath, bytesSent, totalBytes, speedBytesPerSec } =
          event.payload
        recordFileProgress(
          itemId,
          filePath,
          bytesSent,
          totalBytes,
          speedBytesPerSec
        )
      })

      unlistenFileList = await listen<{
        itemId: string
        files: { filePath: string; totalBytes: number }[]
      }>('upload:file_list', event => {
        const { itemId, files } = event.payload
        recordFileList(
          itemId,
          files.map(file => ({
            filePath: file.filePath,
            bytesSent: 0,
            totalBytes: file.totalBytes,
          }))
        )
      })

      unlistenCompleted = await listen<{
        summary: {
          total: number
          succeeded: number
          failed: number
          canceled: number
          limited?: number
        }
      }>('upload:completed', event => {
        resetStaleUploadState()

        const { total, succeeded, failed, canceled } = event.payload.summary
        const limited = event.payload.summary.limited ?? 0
        const parts = [`${succeeded}/${total} succeeded`]
        if (failed > 0) parts.push(`${failed} failed`)
        if (limited > 0) parts.push(`${limited} stopped at the daily limit`)
        if (canceled > 0) parts.push(`${canceled} canceled`)
        const description = parts.join(', ')

        const title =
          failed > 0
            ? 'Upload Finished With Errors'
            : limited > 0
              ? 'Daily Upload Limit Reached'
              : canceled > 0
                ? 'Upload Canceled'
                : 'Upload Complete'

        if (failed > 0) {
          toast.error('Upload finished with errors', { description })
        } else if (limited > 0) {
          toast.warning('Every service account hit the daily upload limit', {
            description: `${description}. Use Retry once a limit resets or after adding accounts.`,
          })
        } else if (canceled > 0) {
          toast.message('Upload canceled', { description })
        } else {
          toast.success('Upload completed', { description })
        }

        // A batch can run for hours, so the result is worth a system
        // notification when the user has moved on to something else.
        const withSound = notificationSoundRef.current
        if (notifyOnCompletionRef.current) {
          void notifyIfUnfocused(title, description, { sound: withSound })
        }

        // The notification above is suppressed while the window is focused, so
        // play the sound here to cover that case. `notifyIfUnfocused` resolves
        // without notifying then, hence the explicit focus check.
        if (withSound) {
          void (async () => {
            try {
              if (await getCurrentWindow().isFocused()) {
                await playCompletionSound()
              }
            } catch {
              // No Tauri window (tests, plain browser): nothing to play.
            }
          })()
        }
      })
    }

    setup()
      .then(async () => {
        // On a fresh launch nothing runs yet, so rows that were uploading
        // when the app closed are put back to queued and offered for resume.
        if (claimFreshLaunch()) {
          setInterruptedAtLaunch(markInterrupted())
        }
        // Listening first, then asking, so nothing that happens in between
        // is missed. After a reload this brings every row up to date with
        // the uploads that kept running while the window reloaded.
        const snapshot = await invoke<UploadItemSnapshot[]>('upload_snapshot')
        applySnapshot(snapshot)
      })
      .catch(error => {
        logger.debug('Upload event listeners not available', {
          error: String(error),
        })
      })

    return () => {
      if (unlistenStatus) unlistenStatus()
      if (unlistenProgress) unlistenProgress()
      if (unlistenFileProgress) unlistenFileProgress()
      if (unlistenFileList) unlistenFileList()
      if (unlistenCompleted) unlistenCompleted()
    }
  }, [
    applySnapshot,
    markInterrupted,
    recordFileList,
    recordFileProgress,
    recordItemSpeed,
    resetStaleUploadState,
    setItemProgress,
    setItemStatus,
  ])

  useEffect(() => {
    let unlisten: (() => void) | null = null

    const setup = async () => {
      try {
        const win = getCurrentWindow()
        unlisten = await win.onDragDropEvent(async ({ payload }) => {
          switch (payload.type) {
            case 'enter':
            case 'over':
              setIsDropActive(true)
              break
            case 'leave':
              setIsDropActive(false)
              break
            case 'drop': {
              setIsDropActive(false)
              const paths = payload.paths ?? []
              if (paths.length === 0) return

              const existing = new Set(
                useLocalUploadQueue.getState().items.map(i => i.path)
              )

              interface ClassifiedPath {
                path: string
                kind: 'file' | 'folder'
              }

              try {
                const classified = await invoke<ClassifiedPath[]>(
                  'classify_paths',
                  { paths }
                )

                const toAdd = classified.map(item => ({
                  path: item.path,
                  kind: item.kind,
                }))
                useLocalUploadQueue.getState().addItems(toAdd)

                const addedCount = classified.filter(
                  p => !existing.has(p.path)
                ).length
                if (addedCount > 0) {
                  toast.success(`Added ${addedCount} items to queue`)
                }
              } catch (error) {
                logger.warn(
                  'Failed to classify dropped paths, defaulting to file',
                  {
                    error: String(error),
                  }
                )
                const toAdd = paths.map(path => ({
                  path,
                  kind: 'file' as const,
                }))
                useLocalUploadQueue.getState().addItems(toAdd)

                const addedCount = paths.filter(p => !existing.has(p)).length
                if (addedCount > 0) {
                  toast.success(`Added ${addedCount} items to queue`)
                }
              }
              break
            }
          }
        })
      } catch (error) {
        logger.debug('Tauri drag-and-drop events not available', {
          error: String(error),
        })
      }
    }

    setup()
    return () => {
      if (unlisten) unlisten()
    }
  }, [])

  const handleStartSelected = async (selectedIds: string[]) => {
    if (selectedIds.length === 0) return

    const selected = items.filter(i => selectedIds.includes(i.id))
    const toResume = selected.filter(i => i.status === 'paused')
    // 'failed' is startable so Start doubles as retry for a failed item.
    const startable = selected.filter(
      i => i.status === 'queued' || i.status === 'failed' || !i.status
    )

    // Resuming is a different mechanism from queueing, so handle it first and
    // let a mixed selection do both.
    if (toResume.length > 0) {
      try {
        // The command takes one `args` object; flat keys were rejected with
        // "missing required key args", so Resume never reached the backend.
        await invoke('pause_items', {
          args: { itemIds: toResume.map(i => i.id), paused: false },
        })
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        logger.warn('pause_items resume failed', { error: message })
        toast.error('Could not resume', { description: message })
        return
      }
    }

    if (startable.length === 0) {
      if (toResume.length === 0) {
        toast.message('Nothing to start', {
          description: 'Select queued, paused or failed items.',
        })
      }
      return
    }

    // Each row uses its own destination when one is pinned, otherwise the
    // sidebar's. Resolving here means a single run can target several folders.
    const globalDestination = destinationError ? null : destinationFolderId
    const resolved = startable.map(item => ({
      item,
      destination: item.destinationFolderId ?? globalDestination,
    }))

    const missing = resolved.filter(entry => !entry.destination)
    if (missing.length > 0) {
      toast.error(
        destinationError
          ? 'That destination is not a Drive folder'
          : 'Choose a destination folder first',
        {
          description:
            missing.length === startable.length
              ? 'Paste a Drive folder link or ID in the sidebar.'
              : `${missing.length} item(s) have no destination of their own and the sidebar is empty.`,
          action: { label: 'Fix it', onClick: () => focusDestinationInput() },
        }
      )
      focusDestinationInput()
      return
    }

    setIsStarting(true)
    try {
      await startItems(resolved, globalDestination)
    } finally {
      setIsStarting(false)
    }
  }

  // Start what a quit or restart interrupted, once, if Preferences asks for
  // it; otherwise the list offers a Resume button for those rows.
  const handleStartSelectedRef = useRef(handleStartSelected)
  useEffect(() => {
    handleStartSelectedRef.current = handleStartSelected
  })
  useEffect(() => {
    if (autoResumedRef.current || interruptedAtLaunch.length === 0) return
    if (!preferences) return
    autoResumedRef.current = true
    if (preferences.resumeInterruptedOnLaunch) {
      void handleStartSelectedRef.current(interruptedAtLaunch)
    }
  }, [interruptedAtLaunch, preferences])

  const startItems = async (
    resolved: { item: (typeof items)[number]; destination: string | null }[],
    globalDestination: string | null
  ) => {
    // A retry after the daily limit has to be allowed to use the accounts
    // that hit it: only the user knows the limit has lifted, or that accounts
    // were added.
    if (resolved.some(({ item }) => item.statusReason === 'limit')) {
      try {
        await invoke<number>('reset_account_limits')
      } catch (error) {
        logger.warn('reset_account_limits failed', { error: String(error) })
      }
    }

    // Check every distinct destination before touching any row state, so a bad
    // folder ID or a service account without access fails in seconds instead of
    // part-way through a large transfer.
    const distinctDestinations = [
      ...new Set(resolved.map(entry => entry.destination as string)),
    ]
    for (const destination of distinctDestinations) {
      try {
        await invoke('verify_destination', {
          args: { destinationFolderId: destination },
        })
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error)
        toast.error('Cannot reach the destination folder', {
          description:
            distinctDestinations.length > 1
              ? `${destination}: ${message}`
              : message,
        })
        return
      }
    }

    const ids = resolved.map(({ item }) => item.id)
    clearFileProgress(ids)
    resetItemsUploadState(ids)
    for (const { item, destination } of resolved) {
      setItemStatus(item.id, 'preparing', null, null)
      // Remember where this run is sending the item, so its Drive links can
      // still be found after the sidebar destination changes.
      recordUploadDestination(item.id, destination as string)
    }

    try {
      // The backend appends these to a running job rather than replacing it,
      // so adding more work mid-upload no longer cancels what is in flight.
      await invoke('start_upload', {
        args: {
          queueItems: resolved.map(({ item, destination }) => ({
            id: item.id,
            path: item.path,
            kind: item.kind,
            destinationFolderId: destination,
            name: item.kind === 'drive' ? (item.name ?? null) : null,
            sourceIsFolder:
              item.kind === 'drive' ? (item.sourceIsFolder ?? null) : null,
            resourceKey:
              item.kind === 'drive' ? (item.resourceKey ?? null) : null,
          })),
          destinationFolderId: globalDestination ?? '',
        },
      })
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      toast.error('Failed to start upload', { description: message })
      // Nothing was handed over, so nothing is preparing.
      resetItemsUploadState(ids)
    }
  }

  /**
   * Stops these uploads and starts them again at once on another service
   * account. Files already in Drive are skipped, so only the files in flight
   * are sent again.
   */
  const handleRestartSelected = async (selectedIds: string[]) => {
    const running = items
      .filter(i => selectedIds.includes(i.id) && i.status === 'uploading')
      .map(i => i.id)
    if (running.length === 0) return
    try {
      await invoke('restart_items', { args: { itemIds: running } })
      toast.message(
        running.length === 1
          ? 'Restarting on another account'
          : `Restarting ${running.length} uploads on other accounts`
      )
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      toast.error('Could not restart', { description: message })
    }
  }

  const handleResetLimits = async () => {
    try {
      const cleared = await invoke<number>('reset_account_limits')
      toast.success(
        cleared > 0
          ? `${cleared} account${cleared === 1 ? '' : 's'} can upload again`
          : 'No account is marked as limited'
      )
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      toast.error('Could not reset the limits', { description: message })
    }
  }

  const handleRemoveSelected = (selectedIds: string[]) => {
    if (selectedIds.length === 0) return

    const selected = items.filter(i => selectedIds.includes(i.id))
    const active = selected.filter(
      i => i.status === 'uploading' || i.status === 'preparing'
    )
    if (active.length > 0) {
      toast.message('Some items are still uploading', {
        description: 'Pause them first, or use Clear all to stop everything.',
      })
      return
    }

    clearFileProgress(selected.map(i => i.id))
    for (const item of selected) {
      removeItem(item.path)
    }
    // Otherwise a reload would bring back a row the user removed.
    invoke('forget_upload_items', {
      args: { itemIds: selected.map(i => i.id) },
    }).catch(() => undefined)
  }

  const handlePauseSelected = async (selectedIds: string[]) => {
    if (selectedIds.length === 0) return
    if (!isUploading) return

    const selected = items.filter(i => selectedIds.includes(i.id))
    const toPause = selected
      .filter(i => i.status === 'uploading' || i.status === 'preparing')
      .map(i => i.id)

    if (toPause.length === 0) return

    // Wait for the backend to accept the request, and do NOT mark the rows
    // paused here. rclone stops asynchronously and the backend emits the
    // authoritative `paused` status once the process is actually down.
    // Painting rows yellow optimistically is what made a pause that never
    // happened look like one that did.
    try {
      await invoke('pause_items', { args: { itemIds: toPause, paused: true } })
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      logger.warn('pause_items failed', { error: message })
      toast.error('Could not pause', { description: message })
    }
  }

  return (
    <div className="flex h-full w-full flex-col overflow-hidden">
      <div className="flex min-h-0 flex-1 flex-col gap-3 p-4">
        <TransferTable
          isDropActive={isDropActive}
          onBrowse={handleBrowse}
          onStartSelected={handleStartSelected}
          onPauseSelected={handlePauseSelected}
          onRemoveSelected={handleRemoveSelected}
          onRestartSelected={handleRestartSelected}
          onResetLimits={handleResetLimits}
          onAddDriveLinks={() => setDriveLinksOpen(true)}
          isUploading={isUploading}
        />
        <DriveLinkDialog
          open={driveLinksOpen}
          onOpenChange={setDriveLinksOpen}
          onAdd={(sources: DriveSource[]) => {
            const before = useLocalUploadQueue.getState().items.length
            addDriveItems(sources)
            const added = useLocalUploadQueue.getState().items.length - before
            if (added > 0) {
              toast.success(
                `Added ${added} Drive ${added === 1 ? 'copy' : 'copies'} to the queue`
              )
            } else {
              toast.message('Already in the queue')
            }
          }}
        />
      </div>
    </div>
  )
}
