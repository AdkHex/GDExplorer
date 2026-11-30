import { useState } from 'react'
import { invoke } from '@tauri-apps/api/core'
import { Loader2Icon } from 'lucide-react'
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
import type { DriveSource } from '@/store/local-upload-queue-store'

/**
 * Adds copies from Drive links to the queue. Drive copies them server-side
 * into the destination - nothing is downloaded to this machine - using the
 * same service accounts, rotation and daily limits as uploads. The links must
 * be readable by the accounts: shared with them, or "Anyone with the link".
 */
export function DriveLinkDialog({
  open,
  onOpenChange,
  onAdd,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onAdd: (sources: DriveSource[]) => void
}) {
  const [text, setText] = useState('')
  const [busy, setBusy] = useState(false)
  const [failures, setFailures] = useState<string[]>([])

  const links = text
    .split(/\s+/)
    .map(line => line.trim())
    .filter(Boolean)

  const close = (next: boolean) => {
    if (busy) return
    if (!next) {
      setText('')
      setFailures([])
    }
    onOpenChange(next)
  }

  const add = async () => {
    if (links.length === 0) return
    setBusy(true)
    const found: DriveSource[] = []
    const failed: string[] = []
    const left: string[] = []
    for (const link of links) {
      try {
        found.push(
          await invoke<DriveSource>('resolve_drive_source', { args: { link } })
        )
      } catch (error) {
        failed.push(`${link}: ${String(error)}`)
        left.push(link)
      }
    }
    setBusy(false)
    if (found.length > 0) onAdd(found)
    if (failed.length === 0) {
      close(false)
      return
    }
    // Keep only the links that did not work, so they can be fixed and retried.
    setText(left.join('\n'))
    setFailures(failed)
  }

  return (
    <Dialog open={open} onOpenChange={close}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>Copy from Drive links</DialogTitle>
          <DialogDescription>
            Paste Drive file or folder links, one per line. Drive copies them
            straight into the destination, so nothing is downloaded here. Each
            link has to be shared with your service accounts or set to
            &ldquo;Anyone with the link&rdquo;.
          </DialogDescription>
        </DialogHeader>
        <textarea
          autoFocus
          value={text}
          onChange={event => setText(event.target.value)}
          rows={5}
          spellCheck={false}
          placeholder="https://drive.google.com/drive/folders/…"
          aria-label="Drive links"
          className={cn(
            'w-full resize-y rounded-md border bg-transparent px-3 py-2 font-mono text-xs shadow-xs outline-none',
            'focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50'
          )}
        />
        {failures.length > 0 ? (
          <div className="max-h-32 space-y-1 overflow-auto text-xs text-status-danger">
            {failures.map(failure => (
              <p key={failure} className="break-all">
                {failure}
              </p>
            ))}
          </div>
        ) : null}
        <DialogFooter>
          <Button
            type="button"
            variant="secondary"
            disabled={busy}
            onClick={() => close(false)}
          >
            Cancel
          </Button>
          <Button
            type="button"
            disabled={busy || links.length === 0}
            onClick={() => void add()}
          >
            {busy ? <Loader2Icon className="animate-spin" /> : null}
            {busy
              ? 'Looking up…'
              : `Add ${links.length || ''} ${links.length === 1 ? 'link' : 'links'}`.replace(
                  '  ',
                  ' '
                )}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
