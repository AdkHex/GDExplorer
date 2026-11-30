import { describe, it, expect, beforeEach } from 'vitest'
import { useLocalUploadQueue } from './local-upload-queue-store'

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
      expect(b).toMatchObject({ status: 'failed', failureReason: 'limit' })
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
})
