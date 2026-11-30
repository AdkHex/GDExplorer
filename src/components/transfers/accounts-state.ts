/**
 * What the accounts window says about each service account, and about the
 * whole set, from the `account_usage` report.
 *
 * Google refuses an upload with the same words - "User rate limit exceeded" -
 * when one account has used its 750 GB for the day and when the Cloud
 * project's request quota, shared by all its accounts, has run out. The
 * backend tests a refused account with a tiny upload beside another account
 * of the project; this turns what it found into plain sentences.
 */

/** Why an account is set aside, while it is. */
export type Hold =
  | 'unconfirmed'
  | 'dailyLimit'
  | 'projectQuota'
  | 'noAccess'
  | 'keyRejected'

/** What a test upload said. */
export type Verdict =
  | 'canUpload'
  | 'dailyLimit'
  | 'projectQuota'
  | 'rateLimited'
  | 'storageFull'
  | 'driveItemLimit'
  | 'noAccess'
  | 'keyRejected'
  | 'undecided'

export interface CheckResult {
  verdict: Verdict
  /** What Google said, when it refused. */
  detail: string
  /** How the verdict was reached, in a sentence. */
  evidence: string
  /** Unix seconds. */
  checkedAt: number
}

/** One account as `account_usage` reports it. */
export interface AccountUsage {
  file: string
  email: string | null
  /** The Cloud project, whose request quota its accounts share. */
  project: string
  /** From the backup folder. */
  backup: boolean
  /** Bytes this app uploaded or copied on the account over the last day. */
  usedBytes: number
  limitBytes: number
  /** Unix seconds until which the account is set aside. */
  limitedUntil: number | null
  hold: Hold | null
  /** Refusals since its last good upload. */
  strikes: number
  /** What Google said when it last refused the account. */
  reason: string | null
  /** How the app knows why it is set aside. */
  evidence: string | null
  /** The latest test upload, this run. */
  check: CheckResult | null
  /** Unix seconds at which its oldest counted upload leaves the day. */
  easesAt: number | null
}

export interface DestinationProblem {
  verdict: Verdict
  detail: string
  folderId: string
  checkedAt: number
}

export interface AccountsReport {
  accounts: AccountUsage[]
  destinationProblem: DestinationProblem | null
  /** Uploads are drawing on the backup folder: no main account can. */
  usingBackup: boolean
  hasBackupFolder: boolean
}

export type Tone = 'ok' | 'warn' | 'bad' | 'muted'

export interface AccountState {
  /** Short status, for the row. */
  label: string
  tone: Tone
  /** How the app knows, shown under the label. */
  explanation: string | null
  /** Google's own words, for the tooltip. */
  googleSaid: string | null
  /** Whether Google holds the account full, whatever this app counted. */
  full: boolean
}

/**
 * "in 3h 12m", "in 4m": how long until `unixSeconds`, compact.
 */
export function timeUntil(unixSeconds: number, nowSeconds: number): string {
  const left = Math.max(0, Math.round(unixSeconds - nowSeconds))
  const hours = Math.floor(left / 3600)
  const minutes = Math.ceil((left % 3600) / 60)
  if (hours > 0) return `${hours}h ${minutes}m`
  if (minutes > 0) return `${minutes}m`
  return 'under a minute'
}

/** "just now", "4m ago", "2h ago". */
export function timeAgo(unixSeconds: number, nowSeconds: number): string {
  const ago = Math.max(0, Math.round(nowSeconds - unixSeconds))
  if (ago < 60) return 'just now'
  if (ago < 3600) return `${Math.floor(ago / 60)}m ago`
  return `${Math.floor(ago / 3600)}h ago`
}

/**
 * Sizes in decimal units, the way Google states the limit: 750 GB read as
 * "698 GiB" in binary ones.
 */
export function formatGigabytes(bytes: number): string {
  if (bytes >= 1e12) return `${(bytes / 1e12).toFixed(2)} TB`
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(bytes >= 1e11 ? 0 : 1)} GB`
  if (bytes >= 1e6) return `${(bytes / 1e6).toFixed(0)} MB`
  if (bytes > 0) return `${(bytes / 1e3).toFixed(0)} KB`
  return '0 GB'
}

const UNCONFIRMED_EXPLANATION =
  'Google refused it with "User rate limit exceeded". That means either its own daily limit or the project\'s shared request quota, so a test upload a minute later decides which.'

/** Where one account stands, in words. */
export function accountState(
  account: AccountUsage,
  nowSeconds: number
): AccountState {
  const until = account.limitedUntil
  const googleSaid = account.reason ?? account.check?.detail ?? null
  if (until !== null && until > nowSeconds) {
    const left = timeUntil(until, nowSeconds)
    switch (account.hold) {
      case 'dailyLimit':
        return {
          label: `Daily limit · free in ${left}`,
          tone: 'bad',
          explanation: account.evidence ?? 'Confirmed by a test upload.',
          googleSaid,
          full: true,
        }
      case 'projectQuota':
        return {
          label: `Project quota · back in ${left}`,
          tone: 'warn',
          explanation:
            account.evidence ??
            "The project's shared request quota ran out. The account itself is fine.",
          googleSaid,
          full: false,
        }
      case 'noAccess':
        return {
          label: 'No access to the destination',
          tone: 'bad',
          explanation: account.evidence,
          googleSaid,
          full: false,
        }
      case 'keyRejected':
        return {
          label: 'Key rejected by Google',
          tone: 'bad',
          explanation: account.evidence,
          googleSaid,
          full: false,
        }
      default:
        return {
          label: `Refused · testing (${left} at most)`,
          tone: 'warn',
          explanation:
            account.check?.verdict === 'undecided' ||
            account.check?.verdict === 'rateLimited'
              ? account.check.evidence
              : UNCONFIRMED_EXPLANATION,
          googleSaid,
          full: false,
        }
    }
  }

  const check = account.check
  if (check) {
    const ago = timeAgo(check.checkedAt, nowSeconds)
    switch (check.verdict) {
      case 'canUpload':
        return {
          label: `Can upload · tested ${ago}`,
          tone: 'ok',
          explanation: null,
          googleSaid: null,
          full: false,
        }
      case 'storageFull':
      case 'driveItemLimit':
        return {
          label: 'Destination full',
          tone: 'bad',
          explanation: check.evidence,
          googleSaid: check.detail || null,
          full: false,
        }
      case 'rateLimited':
        return {
          label: `Rate limited · tested ${ago}`,
          tone: 'warn',
          explanation: check.evidence,
          googleSaid: check.detail || null,
          full: false,
        }
      case 'undecided':
        return {
          label: `Not tested · ${ago}`,
          tone: 'muted',
          explanation: check.detail || check.evidence,
          googleSaid: null,
          full: false,
        }
      default:
        break
    }
  }

  return {
    label:
      account.usedBytes > 0 && account.easesAt
        ? `Available · frees up from ${timeUntil(account.easesAt, nowSeconds)}`
        : 'Available',
    tone: 'muted',
    explanation: null,
    googleSaid: null,
    full: false,
  }
}

export interface Diagnosis {
  tone: Tone
  text: string
}

function plural(count: number, one: string, many = `${one}s`): string {
  return `${count} ${count === 1 ? one : many}`
}

/**
 * What is going on across all the accounts, most important first: anything
 * no account can get around, then what holds which accounts, then where the
 * uploads are drawing from.
 */
export function diagnose(
  report: AccountsReport,
  nowSeconds: number
): Diagnosis[] {
  const lines: Diagnosis[] = []
  const problem = report.destinationProblem
  if (problem) {
    const notShared = problem.detail.includes('do not have storage quota')
    lines.push({
      tone: 'bad',
      text:
        problem.verdict === 'driveItemLimit'
          ? 'The shared drive holds as many files and folders as Google allows (400,000). That is the drive, not the service accounts, so no account can add to it.'
          : notShared
            ? 'The destination is not in a shared drive. Service accounts have no storage of their own, so they can only upload into a shared drive.'
            : "The destination is out of storage. That is the storage of whoever owns the shared drive (your account or your organisation), not the service accounts', so no account can upload there until space is freed.",
    })
  }

  const held = report.accounts.filter(
    account =>
      account.limitedUntil !== null && account.limitedUntil > nowSeconds
  )
  const count = (hold: Hold) =>
    held.filter(account => (account.hold ?? 'unconfirmed') === hold).length
  const daily = count('dailyLimit')
  const testing = count('unconfirmed')
  const quota = count('projectQuota')
  const noAccess = count('noAccess')
  const keys = count('keyRejected')

  if (daily > 0) {
    lines.push({
      tone: 'bad',
      text: `${plural(daily, 'account')} at ${daily === 1 ? 'its' : 'their'} own daily limit, confirmed by a test upload.`,
    })
  }
  if (testing > 0 || quota > 0) {
    const projects = new Set(
      held
        .filter(account => account.hold !== 'dailyLimit')
        .map(account => account.project)
        .filter(Boolean)
    )
    const parts = [
      testing > 0
        ? `${plural(testing, 'account')} refused and being tested`
        : '',
      quota > 0
        ? `${plural(quota, 'account')} paused for the project quota`
        : '',
    ].filter(Boolean)
    lines.push({
      tone: 'warn',
      text: `${parts.join(' · ')}. Every account in ${projects.size === 1 ? `project ${[...projects][0]}` : 'one Cloud project'} shares one request quota, and when it runs out Google refuses all of them with the same words as the daily limit. That is why a refused account is tested before it is held for the day.`,
    })
  }
  if (noAccess > 0) {
    lines.push({
      tone: 'bad',
      text: `${plural(noAccess, 'account')} cannot write into the destination. Add ${noAccess === 1 ? 'it' : 'them'} to the shared drive as Content manager.`,
    })
  }
  if (keys > 0) {
    lines.push({
      tone: 'bad',
      text: `Google would not sign in ${plural(keys, 'account')}: the key was deleted, or the account disabled.`,
    })
  }

  if (report.hasBackupFolder) {
    const summary = (backup: boolean) => {
      const accounts = report.accounts.filter(
        account => account.backup === backup
      )
      const free = accounts.filter(
        account =>
          account.limitedUntil === null || account.limitedUntil <= nowSeconds
      ).length
      return `${free} of ${accounts.length}`
    }
    lines.push({
      tone: report.usingBackup ? 'warn' : 'muted',
      text: report.usingBackup
        ? `Uploads are using the backup folder (${summary(true)} free), because every main account is set aside. They go back to the main folder as soon as one frees up.`
        : `Main folder: ${summary(false)} accounts free. The backup folder (${summary(true)} free) is used only once every main account is set aside.`,
    })
  }
  return lines
}
