import { create } from 'zustand'
import { createJSONStorage, devtools, persist } from 'zustand/middleware'

export type LocalUploadItemKind = 'file' | 'folder'

export type LocalUploadStatus =
  | 'queued'
  | 'preparing'
  | 'uploading'
  | 'paused'
  | 'done'
  | 'failed'

/**
 * Why a failed item stopped, when it needs different handling: `limit` means
 * every service account hit Google's daily upload limit, and a retry first
 * clears the accounts' limit marks.
 */
export type FailureReason = 'limit'

export interface LocalUploadItem {
  id: string
  path: string
  kind: LocalUploadItemKind
  addedAt: number
  status?: LocalUploadStatus
  message?: string | null
  failureReason?: FailureReason | null
  bytesSent?: number
  totalBytes?: number
  saEmail?: string | null
  /**
   * Per-item Drive destination. Null means "use whatever the sidebar is set
   * to", so existing rows keep working and only overridden ones pin a folder.
   */
  destinationFolderId?: string | null
  destinationLabel?: string | null
  /**
   * The folder this item was actually uploaded into, recorded when the upload
   * starts. The sidebar destination can change afterwards, and looking a
   * finished item's Drive links up against the new one finds nothing.
   */
  uploadedToFolderId?: string | null
}

interface LocalUploadQueueState {
  items: LocalUploadItem[]

  addItems: (items: Pick<LocalUploadItem, 'path' | 'kind'>[]) => void
  addFiles: (paths: string[]) => void
  addFolders: (paths: string[]) => void
  setItemStatus: (
    itemId: string,
    status: LocalUploadItem['status'],
    message?: string | null,
    saEmail?: string | null,
    failureReason?: FailureReason | null
  ) => void
  setItemProgress: (
    itemId: string,
    bytesSent: number,
    totalBytes: number
  ) => void
  setItemsDestination: (
    itemIds: string[],
    destinationFolderId: string | null,
    destinationLabel: string | null
  ) => void
  recordUploadDestination: (itemId: string, folderId: string) => void
  resetUploadState: () => void
  resetItemsUploadState: (itemIds: string[]) => void
  resetStaleUploadState: () => void
  /** Applies what the backend last said about each item (after a reload). */
  applySnapshot: (snapshot: UploadItemSnapshot[]) => void
  remove: (path: string) => void
  clear: () => void
}

/** One entry of the backend's `upload_snapshot`. */
export interface UploadItemSnapshot {
  itemId: string
  path: string
  kind: string
  status: string
  message: string | null
  saEmail: string | null
  reason: string | null
  bytesSent: number
  totalBytes: number
}

const IN_FLIGHT = new Set(['preparing', 'uploading', 'paused'])
const KNOWN_STATUSES = new Set([
  'queued',
  'preparing',
  'uploading',
  'paused',
  'done',
  'failed',
])

export function toFailureReason(
  reason: string | null | undefined
): FailureReason | null {
  return reason === 'limit' ? 'limit' : null
}

function addUniqueItems(
  existing: LocalUploadItem[],
  incoming: Pick<LocalUploadItem, 'path' | 'kind'>[]
): LocalUploadItem[] {
  if (incoming.length === 0) return existing

  const existingPaths = new Set(existing.map(item => item.path))
  const newItems: LocalUploadItem[] = []

  for (const { path, kind } of incoming) {
    if (existingPaths.has(path)) continue
    existingPaths.add(path)
    newItems.push({
      id: path,
      path,
      kind,
      addedAt: Date.now(),
      status: 'queued',
    })
  }

  return existing.concat(newItems)
}

// The queue used to be persisted here. Drop what earlier versions wrote so the
// dead entry does not sit in localStorage forever.
try {
  localStorage.removeItem('gdexplorer-upload-queue')
} catch {
  // Storage can be unavailable (private mode, embedded webview); nothing to do.
}

/**
 * The queue lives in session storage: it survives a reload of the window
 * (right-click > Reload used to empty the list while rclone kept uploading,
 * out of sight and impossible to pause), but not a restart of the app. Kept
 * across launches, a finished batch came back on every start looking like
 * work still to do. After a reload, `applySnapshot` brings each row up to
 * date with what the backend did meanwhile.
 */
export const useLocalUploadQueue = create<LocalUploadQueueState>()(
  devtools(
    persist(
      set => ({
        items: [],

        addItems: incoming =>
          set(
            state => ({
              items: addUniqueItems(state.items, incoming),
            }),
            undefined,
            'addItems'
          ),

        addFiles: paths =>
          set(
            state => ({
              items: addUniqueItems(
                state.items,
                paths.map(path => ({ path, kind: 'file' as const }))
              ),
            }),
            undefined,
            'addFiles'
          ),

        addFolders: paths =>
          set(
            state => ({
              items: addUniqueItems(
                state.items,
                paths.map(path => ({ path, kind: 'folder' as const }))
              ),
            }),
            undefined,
            'addFolders'
          ),

        // Not every status event carries the service account (pause/resume events
        // omit it), so keep the last known value instead of blanking it out.
        setItemStatus: (
          itemId,
          status,
          message = null,
          saEmail = null,
          failureReason = null
        ) =>
          set(
            state => ({
              items: state.items.map(item =>
                item.id === itemId
                  ? {
                      ...item,
                      status,
                      message,
                      saEmail: saEmail ?? item.saEmail ?? null,
                      failureReason: status === 'failed' ? failureReason : null,
                    }
                  : item
              ),
            }),
            undefined,
            'setItemStatus'
          ),

        setItemProgress: (itemId, bytesSent, totalBytes) =>
          set(
            state => ({
              items: state.items.map(item =>
                item.id === itemId ? { ...item, bytesSent, totalBytes } : item
              ),
            }),
            undefined,
            'setItemProgress'
          ),

        setItemsDestination: (itemIds, destinationFolderId, destinationLabel) =>
          set(
            state => {
              if (itemIds.length === 0) return state
              const ids = new Set(itemIds)
              return {
                items: state.items.map(item =>
                  ids.has(item.id)
                    ? { ...item, destinationFolderId, destinationLabel }
                    : item
                ),
              }
            },
            undefined,
            'setItemsDestination'
          ),

        recordUploadDestination: (itemId, folderId) =>
          set(
            state => ({
              items: state.items.map(item =>
                item.id === itemId
                  ? { ...item, uploadedToFolderId: folderId }
                  : item
              ),
            }),
            undefined,
            'recordUploadDestination'
          ),

        resetUploadState: () =>
          set(
            state => ({
              items: state.items.map(item => ({
                ...item,
                status: 'queued',
                message: null,
                failureReason: null,
                bytesSent: undefined,
                totalBytes: undefined,
                saEmail: null,
              })),
            }),
            undefined,
            'resetUploadState'
          ),

        resetItemsUploadState: itemIds =>
          set(
            state => {
              if (itemIds.length === 0) return state
              const ids = new Set(itemIds)
              return {
                items: state.items.map(item =>
                  ids.has(item.id)
                    ? {
                        ...item,
                        status: 'queued',
                        message: null,
                        failureReason: null,
                        bytesSent: undefined,
                        totalBytes: undefined,
                        saEmail: null,
                      }
                    : item
                ),
              }
            },
            undefined,
            'resetItemsUploadState'
          ),

        // When a job ends, anything still shown as in-flight never got a terminal
        // status from the backend (typically it was never dequeued before a
        // cancel). Put those rows back to "queued" instead of leaving them stuck
        // on "Preparing" forever.
        resetStaleUploadState: () =>
          set(
            state => {
              const inFlight = new Set(['preparing', 'uploading', 'paused'])
              if (!state.items.some(item => inFlight.has(item.status ?? ''))) {
                return state
              }
              return {
                items: state.items.map(item =>
                  inFlight.has(item.status ?? '')
                    ? {
                        ...item,
                        status: 'queued' as const,
                        message: null,
                        bytesSent: undefined,
                        totalBytes: undefined,
                      }
                    : item
                ),
              }
            },
            undefined,
            'resetStaleUploadState'
          ),

        applySnapshot: snapshot =>
          set(
            state => {
              if (!Array.isArray(snapshot)) return state
              const byId = new Map(snapshot.map(entry => [entry.itemId, entry]))
              const known = new Set(state.items.map(item => item.id))
              const items = state.items.map(item => {
                const entry = byId.get(item.id)
                if (entry && KNOWN_STATUSES.has(entry.status)) {
                  return {
                    ...item,
                    status: entry.status as LocalUploadStatus,
                    message: entry.message,
                    failureReason:
                      entry.status === 'failed'
                        ? toFailureReason(entry.reason)
                        : null,
                    saEmail: entry.saEmail ?? item.saEmail ?? null,
                    bytesSent:
                      entry.totalBytes > 0 ? entry.bytesSent : item.bytesSent,
                    totalBytes:
                      entry.totalBytes > 0 ? entry.totalBytes : item.totalBytes,
                  }
                }
                // The backend has no record of it, so nothing is running for
                // it: a row stuck "uploading" would never move again.
                return IN_FLIGHT.has(item.status ?? '')
                  ? {
                      ...item,
                      status: 'queued' as const,
                      message: null,
                      bytesSent: undefined,
                      totalBytes: undefined,
                    }
                  : item
              })
              // Work still running that the list lost (storage unavailable):
              // show it, so it can be paused or cancelled.
              for (const entry of snapshot) {
                if (known.has(entry.itemId) || !IN_FLIGHT.has(entry.status)) {
                  continue
                }
                items.push({
                  id: entry.itemId,
                  path: entry.path,
                  kind: entry.kind === 'folder' ? 'folder' : 'file',
                  addedAt: Date.now(),
                  status: entry.status as LocalUploadStatus,
                  message: entry.message,
                  saEmail: entry.saEmail,
                  bytesSent: entry.bytesSent,
                  totalBytes: entry.totalBytes,
                })
              }
              return { items }
            },
            undefined,
            'applySnapshot'
          ),

        remove: path =>
          set(
            state => ({
              items: state.items.filter(item => item.path !== path),
            }),
            undefined,
            'remove'
          ),

        clear: () => set({ items: [] }, undefined, 'clear'),
      }),
      {
        name: 'gdexplorer-upload-queue-session',
        storage: createJSONStorage(() => sessionStorage),
        partialize: state => ({ items: state.items }),
      }
    ),
    { name: 'local-upload-queue' }
  )
)
