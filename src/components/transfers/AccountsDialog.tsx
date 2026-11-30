import { useEffect, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { Loader2Icon, RotateCcwIcon } from 'lucide-react'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { cn } from '@/lib/utils'
import { formatEta } from './format'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'

/** One account as `account_usage` reports it. */
interface AccountUsage {
  file: string
  email: string | null
  /** Bytes this app uploaded or copied on the account over the last day. */
  usedBytes: number
  limitBytes: number
  /** Unix seconds until which the account is set aside at the limit. */
  limitedUntil: number | null
  /** Refusals since its last good upload: 1 is a short pause, 2+ the day. */
  strikes: number
  /** What Google said when it last refused the account. */
  reason: string | null
  /** Unix seconds at which its oldest counted upload leaves the day. */
  easesAt: number | null
}

const REFRESH_MS = 5000

/**
 * Sizes in decimal units, the way Google states the limit: 750 GB read as
 * "698 GiB" in binary ones.
 */
function formatGigabytes(bytes: number): string {
  if (bytes >= 1e12) return `${(bytes / 1e12).toFixed(2)} TB`
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(bytes >= 1e11 ? 0 : 1)} GB`
  if (bytes >= 1e6) return `${(bytes / 1e6).toFixed(0)} MB`
  if (bytes > 0) return `${(bytes / 1e3).toFixed(0)} KB`
  return '0 GB'
}

function secondsUntil(unixSeconds: number): number {
  return Math.max(0, Math.round(unixSeconds - Date.now() / 1000))
}

/**
 * Each service account's share of Google's daily upload allowance (about
 * 750 GB per account per rolling day): how much this app has used, what is
 * left, and which accounts are set aside until their limit resets. Uploads
 * are started on accounts with room for them, so this is where to look when
 * a big job is planned or the queue is waiting for the limit.
 */
export function AccountsDialog({
  open,
  onOpenChange,
  onResetLimits,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onResetLimits: () => Promise<void>
}) {
  const [accounts, setAccounts] = useState<AccountUsage[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [resetting, setResetting] = useState(false)
  const [generation, setGeneration] = useState(0)

  useEffect(() => {
    if (!open) return
    let cancelled = false
    const load = async () => {
      try {
        const list = await invoke<AccountUsage[]>('account_usage')
        if (!cancelled) {
          setAccounts(list)
          setError(null)
        }
      } catch (failure) {
        if (!cancelled) setError(String(failure))
      }
    }
    void load()
    const timer = setInterval(() => void load(), REFRESH_MS)
    return () => {
      cancelled = true
      clearInterval(timer)
    }
  }, [open, generation])

  const list = accounts ?? []
  const limited = list.filter(account => account.limitedUntil !== null)
  const confirmed = limited.filter(account => account.strikes >= 2)
  const left = list
    .filter(account => account.limitedUntil === null)
    .reduce(
      (sum, account) =>
        sum + Math.max(0, account.limitBytes - account.usedBytes),
      0
    )

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>Service accounts</DialogTitle>
          <DialogDescription>
            Google lets each account upload about 750 GB a day. Uploads go to an
            account with room for them, and an account that hits the limit is
            set aside until it resets. Only what this app uploaded is counted.
          </DialogDescription>
        </DialogHeader>

        {error ? (
          <p className="text-sm text-status-danger">{error}</p>
        ) : accounts === null ? (
          <p className="flex items-center gap-2 text-sm text-muted-foreground">
            <Loader2Icon className="size-4 animate-spin" />
            Reading the accounts…
          </p>
        ) : (
          <>
            <p className="text-sm">
              {list.length} account{list.length === 1 ? '' : 's'} ·{' '}
              <span className="font-medium">{formatGigabytes(left)}</span> left
              today
              {confirmed.length > 0
                ? ` · ${confirmed.length} at the daily limit`
                : ''}
              {limited.length > confirmed.length
                ? ` · ${limited.length - confirmed.length} paused briefly`
                : ''}
            </p>
            <div className="max-h-[360px] overflow-auto rounded-md border">
              {list.map(account => {
                const share = Math.min(
                  100,
                  (account.usedBytes / account.limitBytes) * 100
                )
                const isLimited = account.limitedUntil !== null
                return (
                  <div
                    key={account.file}
                    className="grid grid-cols-[minmax(0,1fr)_160px_150px] items-center gap-3 border-b border-border/50 px-3 py-2 text-xs last:border-b-0"
                  >
                    <div className="min-w-0">
                      <div className="truncate font-medium">
                        {account.email ?? account.file}
                      </div>
                      {account.email ? (
                        <div className="truncate text-muted-foreground">
                          {account.file}
                        </div>
                      ) : null}
                    </div>
                    <div className="space-y-1">
                      <div className="h-1.5 overflow-hidden rounded-full bg-muted">
                        <div
                          className={cn(
                            'h-full rounded-full',
                            isLimited
                              ? 'bg-status-danger'
                              : share > 90
                                ? 'bg-status-warning'
                                : 'bg-status-info'
                          )}
                          style={{ width: `${isLimited ? 100 : share}%` }}
                        />
                      </div>
                      <div className="tabular-nums text-muted-foreground">
                        {formatGigabytes(account.usedBytes)} of{' '}
                        {formatGigabytes(account.limitBytes)}
                      </div>
                    </div>
                    <AccountStatus account={account} />
                  </div>
                )
              })}
            </div>
          </>
        )}

        <DialogFooter className="sm:justify-between">
          <Button
            type="button"
            variant="outline"
            disabled={resetting || limited.length === 0}
            onClick={async () => {
              setResetting(true)
              try {
                await onResetLimits()
              } finally {
                setResetting(false)
                setGeneration(value => value + 1)
              }
            }}
          >
            <RotateCcwIcon />
            Reset daily limits
          </Button>
          <Button type="button" onClick={() => onOpenChange(false)}>
            Done
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/**
 * Where an account stands. One refusal is a short pause - Google sends the
 * daily-limit message for passing rate limiting too - and only a second one
 * is the confirmed daily limit. What Google said is in the tooltip.
 */
function AccountStatus({ account }: { account: AccountUsage }) {
  const until = account.limitedUntil
  const text =
    until === null
      ? account.usedBytes > 0 && account.easesAt
        ? `Available · frees up from ${formatEta(secondsUntil(account.easesAt))}`
        : 'Available'
      : account.strikes >= 2
        ? `At the daily limit · free in ${formatEta(secondsUntil(until))}`
        : `Paused · tried again in ${formatEta(secondsUntil(until))}`
  const content = (
    <div
      className={cn(
        'tabular-nums',
        until === null
          ? 'text-muted-foreground'
          : account.strikes >= 2
            ? 'text-status-danger'
            : 'text-status-warning'
      )}
    >
      {text}
    </div>
  )
  if (until === null || !account.reason) return content
  return (
    <Tooltip>
      <TooltipTrigger asChild>{content}</TooltipTrigger>
      <TooltipContent side="left">
        <div className="max-w-[360px] break-words text-xs">
          {account.reason}
        </div>
      </TooltipContent>
    </Tooltip>
  )
}
