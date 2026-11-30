import { describe, it, expect, beforeEach } from 'vitest'
import {
  claimFreshLaunch,
  itemDisplayName,
  useLocalUploadQueue,
} from './local-upload-queue-store'

describe('localUploadQueue', () => {
  beforeEach(() => {
    useLocalUploadQueue.setState({ items: [] })
  })

  it('adds files and folders', () => {
    useLocalUploadQueue.getState().addFiles(['/tmp/a.txt'])
    useLocalUploadQueue.getState().addFolders(['/tmp/folder'])

    const items = useLocalUploadQueue.getState().items
    expect(items).toHaveLength(2)
    expect(items[0]).toMatchObject({
      id: '/tmp/a.txt',
      path: '/tmp/a.txt',
      kind: 'file',
    })
    expect(items[1]).toMatchObject({
      id: '/tmp/folder',
      path: '/tmp/folder',
      kind: 'folder',
    })
  })

  it('deduplicates by path', () => {
    useLocalUploadQueue.getState().addFiles(['/tmp/a.txt', '/tmp/a.txt'])
    useLocalUploadQueue.getState().addFolders(['/tmp/a.txt'])
    expect(useLocalUploadQueue.getState().items).toHaveLength(1)
  })

  it('preserves insertion order with mixed items', () => {
    useLocalUploadQueue.getState().addItems([
      { path: '/tmp/1', kind: 'folder' },
      { path: '/tmp/2.txt', kind: 'file' },
    ])

    expect(useLocalUploadQueue.getState().items.map(i => i.path)).toEqual([
      '/tmp/1',
      '/tmp/2.txt',
    ])
  })

  it('removes items by path', () => {
    useLocalUploadQueue.getState().addFiles(['/tmp/a.txt', '/tmp/b.txt'])
    useLocalUploadQueue.getState().remove('/tmp/a.txt')
    expect(useLocalUploadQueue.getState().items.map(i => i.path)).toEqual([
      '/tmp/b.txt',
    ])
  })

  it('clears the queue', () => {
    useLocalUploadQueue.getState().addFolders(['/tmp/folder'])
    useLocalUploadQueue.getState().clear()
    expect(useLocalUploadQueue.getState().items).toEqual([])
  })

  describe('applySnapshot (after a reload)', () => {
    const entry = (
      itemId: string,
      status: string,
      extra: Partial<{ reason: string; bytesSent: number }> = {}
    ) => ({
      itemId,
      path: itemId,
      kind: 'file',
      status,
      message: null,
      saEmail: 'sa@x',
      reason: extra.reason ?? null,
      bytesSent: extra.bytesSent ?? 0,
      totalBytes: 100,
    })

    it('brings rows up to date with what the backend did meanwhile', () => {
      useLocalUploadQueue.getState().addFiles(['/a', '/b'])
      useLocalUploadQueue
        .getState()
        .applySnapshot([
          entry('/a', 'uploading', { bytesSent: 40 }),
          entry('/b', 'failed', { reason: 'limit' }),
        ])
      const [a, b] = useLocalUploadQueue.getState().items
      expect(a).toMatchObject({ status: 'uploading', bytesSent: 40 })
      expect(b).toMatchObject({ status: 'failed', statusReason: 'limit' })
    })

    it('puts back running work the list lost, and frees rows nothing runs for', () => {
      useLocalUploadQueue.getState().addFiles(['/stale'])
      useLocalUploadQueue.getState().setItemStatus('/stale', 'uploading')
      useLocalUploadQueue
        .getState()
        .applySnapshot([entry('/lost', 'uploading'), entry('/gone', 'done')])
      const items = useLocalUploadQueue.getState().items
      expect(items.find(i => i.id === '/stale')?.status).toBe('queued')
      expect(items.find(i => i.id === '/lost')?.status).toBe('uploading')
      // Finished work the user already removed is not brought back.
      expect(items.find(i => i.id === '/gone')).toBeUndefined()
    })

    it('ignores a snapshot that is not a list', () => {
      useLocalUploadQueue.getState().addFiles(['/a'])
      useLocalUploadQueue
        .getState()
        .applySnapshot(undefined as unknown as never[])
      expect(useLocalUploadQueue.getState().items).toHaveLength(1)
    })
  })

  describe('after the app restarts', () => {
    it('puts uploads that were running back to queued, flagged', () => {
      useLocalUploadQueue.getState().addFiles(['/running', '/done', '/queued'])
      const state = useLocalUploadQueue.getState()
      state.setItemStatus('/running', 'uploading')
      state.setItemProgress('/running', 50, 100)
      state.setItemStatus('/done', 'done', null, null, 'verified')

      expect(useLocalUploadQueue.getState().markInterrupted()).toEqual([
        '/running',
      ])
      const items = useLocalUploadQueue.getState().items
      expect(items[0]).toMatchObject({
        status: 'queued',
        interrupted: true,
        bytesSent: undefined,
      })
      // Finished work stays finished, which is what kept the queue from
      // being saved before: it used to come back as work still to do.
      expect(items[1]).toMatchObject({
        status: 'done',
        statusReason: 'verified',
      })
      expect(items[2]?.interrupted).toBeFalsy()

      useLocalUploadQueue.getState().clearInterrupted(['/running'])
      expect(useLocalUploadQueue.getState().items[0]?.interrupted).toBe(false)
    })

    it('tells a fresh launch from a reload', () => {
      sessionStorage.removeItem('gdexplorer-launched')
      expect(claimFreshLaunch()).toBe(true)
      expect(claimFreshLaunch()).toBe(false)
    })
  })

  it('queues a copy from a Drive link once, under its source name', () => {
    const source = {
      id: 'abc123def456',
      name: 'Season 1',
      isFolder: true,
      size: null,
      resourceKey: null,
    }
    useLocalUploadQueue.getState().addDriveItems([source, source])
    const items = useLocalUploadQueue.getState().items
    expect(items).toHaveLength(1)
    expect(items[0]).toMatchObject({
      id: 'drive:abc123def456',
      kind: 'drive',
      sourceIsFolder: true,
    })
    const [copy] = items
    if (!copy) throw new Error('no item')
    expect(itemDisplayName(copy)).toBe('Season 1')
    expect(itemDisplayName({ kind: 'folder', path: '/a/b/' })).toBe('b')
  })
})
