import { create } from 'zustand'
import { createJSONStorage, devtools, persist } from 'zustand/middleware'

/** `drive` is a copy from a Drive link, made server-side by Drive. */
export type LocalUploadItemKind = 'file' | 'folder' | 'drive'

export type LocalUploadStatus =
  | 'queued'
  | 'preparing'
  | 'uploading'
  | 'paused'
  | 'done'
  | 'failed'

/**
 * What the backend said about an item beyond its status:
 * - `limit`: failed because every account hit Google's daily upload limit;
 *   a retry first clears the accounts' limit marks.
 * - `limit_wait`: waiting for an account to come off the limit; it carries
 *   on by itself.
 * - `verifying`: being compared with Drive by checksum.
 * - `verified` / `unverified`: done, and whether the check vouched for it.
 */
export type StatusReason =
  | 'limit'
  | 'limit_wait'
  | 'verifying'
  | 'verified'
  | 'unverified'

export interface LocalUploadItem {
  id: string
  /** A local path, or `drive:<ID>` for a copy from a Drive link. */
  path: string
  kind: LocalUploadItemKind
  addedAt: number
  status?: LocalUploadStatus
  message?: string | null
  statusReason?: StatusReason | null
  /**
   * Was running when the app last closed. Nothing runs for it until it is
   * started again, so the list offers to resume it.
   */
  interrupted?: boolean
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
  /** For a Drive copy: what the source is called. */
  name?: string | null
  /** For a Drive copy: whether the source is a folder. */
  sourceIsFolder?: boolean | null
  /** For a Drive copy of an older link-shared item: its resource key. */
  resourceKey?: string | null
}

/** What `resolve_drive_source` says a pasted link points at. */
export interface DriveSource {
  id: string
  name: string
  isFolder: boolean
  size: number | null
  resourceKey: string | null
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

interface LocalUploadQueueState {
  items: LocalUploadItem[]

  addItems: (items: Pick<LocalUploadItem, 'path' | 'kind'>[]) => void
  addFiles: (paths: string[]) => void
  addFolders: (paths: string[]) => void
  /** Adds copies from Drive links; a source already queued is skipped. */
  addDriveItems: (sources: DriveSource[]) => void
  setItemStatus: (
    itemId: string,
    status: LocalUploadItem['status'],
    message?: string | null,
    saEmail?: string | null,
    statusReason?: StatusReason | null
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
  /**
   * After a fresh launch: rows that were running when the app closed go back
   * to queued, flagged as interrupted. Returns their ids.
   */
  markInterrupted: () => string[]
  clearInterrupted: (itemIds: string[]) => void
  remove: (path: string) => void
  clear: () => void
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
const KNOWN_REASONS = new Set([
  'limit',
  'limit_wait',
  'verifying',
  'verified',
  'unverified',
])

export function toStatusReason(
  reason: string | null | undefined
): StatusReason | null {
  return reason && KNOWN_REASONS.has(reason) ? (reason as StatusReason) : null
}

/** The queue id and path of a copy from a Drive link. */
export function driveItemPath(id: string): string {
  return `drive:${id}`
}

/** What a row is called: a Drive copy's source name, or its path's last part. */
export function itemDisplayName(
  item: Pick<LocalUploadItem, 'kind' | 'name' | 'path'>
): string {
  if (item.kind === 'drive' && item.name) return item.name
  const normalized = item.path.replace(/[/\\]+$/g, '')
  const parts = normalized.split(/[/\\]/)
  return parts[parts.length - 1] || normalized
}

function addUniqueItems(
  existing: LocalUploadItem[],
  incoming: (Pick<LocalUploadItem, 'path' | 'kind'> &
    Partial<LocalUploadItem>)[]
): LocalUploadItem[] {
  if (incoming.length === 0) return existing

  const existingPaths = new Set(existing.map(item => item.path))
  const newItems: LocalUploadItem[] = []

  for (const entry of incoming) {
    if (existingPaths.has(entry.path)) continue
    existingPaths.add(entry.path)
    newItems.push({
      ...entry,
      id: entry.path,
      addedAt: Date.now(),
      status: 'queued',
    })
  }

  return existing.concat(newItems)
}

/** Back to queued, with nothing left over from the last run. */
function freshRow(item: LocalUploadItem): LocalUploadItem {
  return {
    ...item,
    status: 'queued',
    message: null,
    statusReason: null,
    interrupted: false,
    bytesSent: undefined,
    totalBytes: item.kind === 'drive' ? item.totalBytes : undefined,
    saEmail: null,
  }
}

// Earlier versions kept the queue under these keys; drop what they wrote so
// the dead entries do not sit in storage forever.
try {
  localStorage.removeItem('gdexplorer-upload-queue')
  sessionStorage.removeItem('gdexplorer-upload-queue-session')
} catch {
  // Storage can be unavailable (private mode, embedded webview); nothing to do.
}

const LAUNCH_MARK = 'gdexplorer-launched'

/**
 * True the first time it is asked after the app started, false after a
 * reload of the window. Session storage outlives a reload but not the app.
 */
export function claimFreshLaunch(): boolean {
  try {
    if (sessionStorage.getItem(LAUNCH_MARK)) return false
    sessionStorage.setItem(LAUNCH_MARK, '1')
    return true
  } catch {
    return false
  }
}

/**
 * The queue survives a reload of the window and a restart of the app or the
 * machine: multi-terabyte jobs run for days, and a restart used to lose the
 * list. Every row keeps its status, so a finished batch comes back finished
 * rather than as work to do (why the queue was once not kept at all). After a
 * reload `applySnapshot` brings rows up to date with the uploads that kept
 * running; after a restart `markInterrupted` offers to start the ones that
 * were cut off.
 */
export const useLocalUploadQueue = create<LocalUploadQueueState>()(
  devtools(
    persist(
      (set, get) => ({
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

        addDriveItems: sources =>
          set(
            state => ({
              items: addUniqueItems(
                state.items,
                sources.map(source => ({
                  path: driveItemPath(source.id),
                  kind: 'drive' as const,
                  name: source.name,
                  sourceIsFolder: source.isFolder,
                  resourceKey: source.resourceKey,
                  totalBytes: source.size ?? undefined,
                }))
              ),
            }),
            undefined,
            'addDriveItems'
          ),

        // Not every status event carries the service account (pause/resume events
        // omit it), so keep the last known value instead of blanking it out.
        setItemStatus: (
          itemId,
          status,
          message = null,
          saEmail = null,
          statusReason = null
        ) =>
          set(
            state => ({
              items: state.items.map(item =>
                item.id === itemId
                  ? {
                      ...item,
                      status,
                      message,
                      statusReason,
                      interrupted: false,
                      saEmail: saEmail ?? item.saEmail ?? null,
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
            state => ({ items: state.items.map(freshRow) }),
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
                  ids.has(item.id) ? freshRow(item) : item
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
              if (!state.items.some(item => IN_FLIGHT.has(item.status ?? ''))) {
                return state
              }
              return {
                items: state.items.map(item =>
                  IN_FLIGHT.has(item.status ?? '')
                    ? {
                        ...item,
                        status: 'queued' as const,
                        message: null,
                        statusReason: null,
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
                    statusReason: toStatusReason(entry.reason),
                    interrupted: false,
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
                      statusReason: null,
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
                  kind:
                    entry.kind === 'folder' || entry.kind === 'drive'
                      ? entry.kind
                      : 'file',
                  addedAt: Date.now(),
                  status: entry.status as LocalUploadStatus,
                  message: entry.message,
                  statusReason: toStatusReason(entry.reason),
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

        markInterrupted: () => {
          const ids = get()
            .items.filter(item => IN_FLIGHT.has(item.status ?? ''))
            .map(item => item.id)
          if (ids.length === 0) return ids
          const interrupted = new Set(ids)
          set(
            state => ({
              items: state.items.map(item =>
                interrupted.has(item.id)
                  ? { ...freshRow(item), interrupted: true }
                  : item
              ),
            }),
            undefined,
            'markInterrupted'
          )
          return ids
        },

        clearInterrupted: itemIds =>
          set(
            state => {
              const ids = new Set(itemIds)
              return {
                items: state.items.map(item =>
                  ids.has(item.id) && item.interrupted
                    ? { ...item, interrupted: false }
                    : item
                ),
              }
            },
            undefined,
            'clearInterrupted'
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
        name: 'gdexplorer-upload-queue-v2',
        storage: createJSONStorage(() => localStorage),
        partialize: state => ({ items: state.items }),
      }
    ),
    { name: 'local-upload-queue' }
  )
)
