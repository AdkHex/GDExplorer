// Types that match the Rust AppPreferences struct
// Only contains settings that should be persisted to disk
export interface AppPreferences {
  theme: string
  autoCheckUpdates: boolean
  /** Post a system notification when a batch of uploads finishes. */
  notifyOnCompletion: boolean
  /** Play a sound with the completion notification. */
  notificationSound: boolean
  /** Show transfer rates in bytes (MiB/s) or bits (Mbps). */
  speedUnit: 'bytes' | 'bits'
  /** Show the menu bar / tray icon with upload progress. */
  showTrayIcon: boolean
  /** Closing the window hides it instead of quitting. Needs the tray icon. */
  closeToTray: boolean
  serviceAccountFolderPath: string | null
  /**
   * A second folder of service accounts, used for uploads only while every
   * account of the main folder is set aside.
   */
  backupServiceAccountFolderPath: string | null
  maxConcurrentUploads: number
  uploadChunkSizeMib: number
  rclonePath: string
  rcloneRemoteName: string
  rcloneTransfers: number
  rcloneCheckers: number
  rcloneRetries: number
  /** rclone `--bwlimit` value, e.g. "10M". Empty means unlimited. */
  rcloneBandwidthLimit: string
  /** Glob patterns passed to rclone as `--exclude`. */
  rcloneExcludePatterns: string[]
  /**
   * Extra flags appended to every upload command, one per line, e.g.
   * `--bind 0.0.0.0` to stay on IPv4.
   */
  rcloneExtraArgs: string[]
  /**
   * An upload slower than this (Mbps) may be restarted on a fresh connection
   * or another service account; one at or above it never is. 0 turns those
   * restarts off.
   */
  restartSlowUploadsBelowMbps: number
  /**
   * When every service account is at its daily limit, wait for the first to
   * free up and carry on, instead of stopping with "Limit reached".
   */
  autoResumeAfterLimit: boolean
  /** Compare every finished upload with Drive by checksum. */
  verifyUploads: boolean
  /** Start uploads a quit or restart interrupted as soon as the app opens. */
  resumeInterruptedOnLaunch: boolean
  destinationPresets: DestinationPreset[]
}

export interface DestinationPreset {
  id: string
  name: string
  url: string
  /** Pinned entries show in the sidebar; the rest live in its dropdown. */
  pinned?: boolean
}

export const defaultPreferences: AppPreferences = {
  theme: 'system',
  autoCheckUpdates: true,
  notifyOnCompletion: true,
  notificationSound: true,
  speedUnit: 'bytes',
  showTrayIcon: true,
  closeToTray: false,
  serviceAccountFolderPath: null,
  backupServiceAccountFolderPath: null,
  maxConcurrentUploads: 3,
  // Must match `AppPreferences::default()` in src-tauri/src/lib.rs. They had
  // drifted to 256/16/16 here, so a failed preferences load seeded the cache
  // with values the backend's `migrate_throughput_defaults` immediately undoes.
  uploadChunkSizeMib: 128,
  rclonePath: 'rclone',
  rcloneRemoteName: 'gdrive',
  rcloneTransfers: 4,
  rcloneCheckers: 8,
  rcloneRetries: 3,
  rcloneBandwidthLimit: '',
  rcloneExcludePatterns: [],
  rcloneExtraArgs: [],
  restartSlowUploadsBelowMbps: 25,
  autoResumeAfterLimit: true,
  verifyUploads: true,
  resumeInterruptedOnLaunch: false,
  destinationPresets: [],
}
