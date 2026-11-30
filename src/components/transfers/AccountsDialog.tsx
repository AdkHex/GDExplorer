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
import { formatBytes, formatEta } from './format'

/** One account as `account_usage` reports it. */
interface AccountUsage {
  file: string
  email: string | null
  /** Bytes this app uploaded or copied on the account over the last day. */
  usedBytes: number
  limitBytes: number
  /** Unix seconds until which the account is set aside at the limit. */
  limitedUntil: number | null
  /** Unix seconds at which its oldest counted upload leaves the day. */
  easesAt: number | null
}

const REFRESH_MS = 5000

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
              <span className="font-medium">{formatBytes(left)}</span> left
              today
              {limited.length > 0
                ? ` · ${limited.length} at the daily limit`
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
                        {formatBytes(account.usedBytes)} of{' '}
                        {formatBytes(account.limitBytes)}
                      </div>
                    </div>
                    <div
                      className={cn(
                        'tabular-nums',
                        isLimited
                          ? 'text-status-danger'
                          : 'text-muted-foreground'
                      )}
                    >
                      {isLimited && account.limitedUntil
                        ? `At the limit · free in ${formatEta(secondsUntil(account.limitedUntil))}`
                        : account.usedBytes > 0 && account.easesAt
                          ? `Available · frees up from ${formatEta(secondsUntil(account.easesAt))}`
                          : 'Available'}
                    </div>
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
