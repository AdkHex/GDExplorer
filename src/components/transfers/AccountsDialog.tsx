import { useEffect, useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { FlaskConicalIcon, Loader2Icon, RotateCcwIcon } from 'lucide-react'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { cn } from '@/lib/utils'
import { useUploadDestinationStore } from '@/store/upload-destination-store'
import {
  accountState,
  diagnose,
  formatGigabytes,
  type AccountUsage,
  type AccountsReport,
  type Tone,
} from './accounts-state'

const REFRESH_MS = 5000

const TONE_TEXT: Record<Tone, string> = {
  ok: 'text-status-success',
  warn: 'text-status-warning',
  bad: 'text-status-danger',
  muted: 'text-muted-foreground',
}

const TONE_BOX: Record<Tone, string> = {
  ok: 'border-status-success/40 bg-status-success/10',
  warn: 'border-status-warning/40 bg-status-warning/10',
  bad: 'border-status-danger/40 bg-status-danger/10',
  muted: 'border-border bg-muted/40',
}

const nowSeconds = () => Date.now() / 1000

/**
 * Every service account: how much of Google's daily allowance (about 750 GB
 * each) this app used on it, whether it is set aside and - since Google words
 * an account's daily limit and the project's shared request quota the same
 * way - what a test upload found it really was. "Test all accounts" runs that
 * test on every account against the current destination.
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
  const [report, setReport] = useState<AccountsReport | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [resetting, setResetting] = useState(false)
  const [testing, setTesting] = useState<{
    done: number
    total: number
  } | null>(null)
  const [generation, setGeneration] = useState(0)
  const destinationFolderId = useUploadDestinationStore(
    state => state.destinationFolderId
  )
  const destinationName = useUploadDestinationStore(
    state => state.destinationName
  )

  useEffect(() => {
    if (!open) return
    let cancelled = false
    const load = async () => {
      try {
        const next = await invoke<AccountsReport>('account_usage')
        if (!cancelled) {
          setReport(next)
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

  const testAll = async () => {
    if (!destinationFolderId) return
    setTesting({ done: 0, total: report?.accounts.length ?? 0 })
    const unlisten = await listen<{ done: number; total: number }>(
      'account-check-progress',
      event => setTesting(event.payload)
    )
    try {
      const tested = await invoke<number>('check_accounts', {
        args: { destinationFolderId },
      })
      toast.success(`Tested ${tested} account${tested === 1 ? '' : 's'}`)
    } catch (failure) {
      toast.error('Could not test the accounts', {
        description: String(failure),
      })
    } finally {
      unlisten()
      setTesting(null)
      setGeneration(value => value + 1)
    }
  }

  const now = nowSeconds()
  const accounts = report?.accounts ?? []
  const held = accounts.filter(
    account => account.limitedUntil !== null && account.limitedUntil > now
  )
  const left = accounts
    .filter(
      account => account.limitedUntil === null || account.limitedUntil <= now
    )
    .reduce(
      (sum, account) =>
        sum + Math.max(0, account.limitBytes - account.usedBytes),
      0
    )
  const main = accounts.filter(account => !account.backup)
  const backup = accounts.filter(account => account.backup)
  const findings = report ? diagnose(report, now) : []

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-3xl">
        <DialogHeader>
          <DialogTitle>Service accounts</DialogTitle>
          <DialogDescription>
            Each service account can upload about 750 GB a day. Your own Google
            account is not used for uploads. What every account shares is the
            destination&apos;s storage, the shared drive&apos;s item limit and
            the Cloud project&apos;s request quota. Google words that quota
            running out the same way as the daily limit, so a refused account
            gets a tiny test upload before it is held for the day.
          </DialogDescription>
        </DialogHeader>

        {error ? (
          <p className="text-sm text-status-danger">{error}</p>
        ) : report === null ? (
          <p className="flex items-center gap-2 text-sm text-muted-foreground">
            <Loader2Icon className="size-4 animate-spin" />
            Reading the accounts…
          </p>
        ) : (
          <>
            <p className="text-sm">
              {accounts.length} account{accounts.length === 1 ? '' : 's'}
              {backup.length > 0
                ? ` (${main.length} main, ${backup.length} backup)`
                : ''}{' '}
              · <span className="font-medium">{formatGigabytes(left)}</span>{' '}
              left today by this app&apos;s count
              {held.length > 0 ? ` · ${held.length} set aside` : ''}
            </p>
            {findings.length > 0 ? (
              <div className="space-y-1.5">
                {findings.map(finding => (
                  <p
                    key={finding.text}
                    className={cn(
                      'rounded-md border px-3 py-2 text-xs',
                      TONE_BOX[finding.tone]
                    )}
                  >
                    {finding.text}
                  </p>
                ))}
              </div>
            ) : null}
            <div className="max-h-[380px] overflow-auto rounded-md border">
              {backup.length > 0 ? <GroupHeader title="Main folder" /> : null}
              {main.map(account => (
                <AccountRow key={account.file} account={account} now={now} />
              ))}
              {backup.length > 0 ? (
                <>
                  <GroupHeader title="Backup folder · used once every main account is set aside" />
                  {backup.map(account => (
                    <AccountRow
                      key={`backup-${account.file}`}
                      account={account}
                      now={now}
                    />
                  ))}
                </>
              ) : null}
            </div>
          </>
        )}

        <DialogFooter className="items-center sm:justify-between">
          <div className="flex items-center gap-2">
            <Tooltip>
              <TooltipTrigger asChild>
                <span>
                  <Button
                    type="button"
                    variant="outline"
                    disabled={
                      testing !== null ||
                      !destinationFolderId ||
                      accounts.length === 0
                    }
                    onClick={() => void testAll()}
                  >
                    {testing ? (
                      <Loader2Icon className="animate-spin" />
                    ) : (
                      <FlaskConicalIcon />
                    )}
                    {testing
                      ? `Testing ${testing.done}/${testing.total}…`
                      : 'Test all accounts'}
                  </Button>
                </span>
              </TooltipTrigger>
              <TooltipContent side="top">
                <div className="max-w-[320px] text-xs">
                  {destinationFolderId
                    ? `Uploads a tiny file into ${destinationName ?? 'the destination'} as each account, then deletes it. It tells which accounts are at their own daily limit, which can upload, and whether the destination itself is the problem.`
                    : 'Choose a destination first: the test uploads into it.'}
                </div>
              </TooltipContent>
            </Tooltip>
            <Button
              type="button"
              variant="outline"
              disabled={resetting || held.length === 0}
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
              Reset limits
            </Button>
          </div>
          <Button type="button" onClick={() => onOpenChange(false)}>
            Done
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function GroupHeader({ title }: { title: string }) {
  return (
    <div className="sticky top-0 z-10 border-b bg-muted px-3 py-1.5 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
      {title}
    </div>
  )
}

function AccountRow({ account, now }: { account: AccountUsage; now: number }) {
  const state = accountState(account, now)
  const share = Math.min(100, (account.usedBytes / account.limitBytes) * 100)
  const counted = `${formatGigabytes(account.usedBytes)} of ${formatGigabytes(account.limitBytes)}`
  const status = (
    <div className="min-w-0 space-y-0.5">
      <div className={cn('font-medium tabular-nums', TONE_TEXT[state.tone])}>
        {state.label}
      </div>
      {state.explanation ? (
        <div className="text-[11px] leading-snug text-muted-foreground">
          {state.explanation}
        </div>
      ) : null}
    </div>
  )
  return (
    <div className="grid grid-cols-[minmax(0,1fr)_150px_minmax(0,1.3fr)] items-start gap-3 border-b border-border/50 px-3 py-2 text-xs last:border-b-0">
      <div className="min-w-0">
        <div className="truncate font-medium">
          {account.email ?? account.file}
        </div>
        <div className="truncate text-muted-foreground">{account.file}</div>
      </div>
      <div className="space-y-1 pt-0.5">
        <div className="h-1.5 overflow-hidden rounded-full bg-muted">
          <div
            className={cn(
              'h-full rounded-full',
              state.full
                ? 'bg-status-danger'
                : share > 90
                  ? 'bg-status-warning'
                  : 'bg-status-info'
            )}
            style={{ width: `${state.full ? 100 : share}%` }}
          />
        </div>
        <div className="tabular-nums text-muted-foreground">
          {state.full && share < 90
            ? `${formatGigabytes(account.usedBytes)} counted here · Google says full`
            : counted}
        </div>
      </div>
      {state.googleSaid ? (
        <Tooltip>
          <TooltipTrigger asChild>{status}</TooltipTrigger>
          <TooltipContent side="left">
            <div className="max-w-[360px] break-words text-xs">
              Google said: {state.googleSaid}
            </div>
          </TooltipContent>
        </Tooltip>
      ) : (
        status
      )}
    </div>
  )
}
