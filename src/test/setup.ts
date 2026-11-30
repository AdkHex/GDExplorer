import '@testing-library/jest-dom'
import { vi } from 'vitest'

/**
 * Node 25 and later define their own `localStorage`, which is undefined
 * unless Node is started with `--localstorage-file`, and it shadows jsdom's.
 * CI installs the current LTS, so once that became Node 26 every store
 * persisted to localStorage failed with "Cannot read properties of undefined
 * (reading 'setItem')" - and the failing checks stopped the release. The
 * tests get a plain in-memory storage whenever the one present is unusable.
 */
function memoryStorage(): Storage {
  const data = new Map<string, string>()
  return {
    get length() {
      return data.size
    },
    clear: () => data.clear(),
    getItem: key => data.get(key) ?? null,
    key: index => [...data.keys()][index] ?? null,
    removeItem: key => {
      data.delete(key)
    },
    setItem: (key, value) => {
      data.set(key, String(value))
    },
  }
}

for (const name of ['localStorage', 'sessionStorage'] as const) {
  let usable = false
  try {
    usable = typeof globalThis[name]?.setItem === 'function'
  } catch {
    usable = false
  }
  if (!usable) {
    Object.defineProperty(globalThis, name, {
      value: memoryStorage(),
      configurable: true,
      writable: true,
    })
  }
}

// Mock ResizeObserver for libraries like react-resizable-panels
class ResizeObserverMock {
  observe() {
    return
  }
  unobserve() {
    return
  }
  disconnect() {
    return
  }
}

;(
  globalThis as unknown as { ResizeObserver: typeof ResizeObserverMock }
).ResizeObserver = ResizeObserverMock

// Mock matchMedia for tests
Object.defineProperty(window, 'matchMedia', {
  writable: true,
  value: vi.fn().mockImplementation(query => ({
    matches: false,
    media: query,
    onchange: null,
    addListener: vi.fn(), // deprecated
    removeListener: vi.fn(), // deprecated
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    dispatchEvent: vi.fn(),
  })),
})

// Radix primitives use pointer capture and scrollIntoView, neither of which
// jsdom implements. Without these, opening a menu or select throws.
Element.prototype.hasPointerCapture = vi.fn(() => false)
Element.prototype.setPointerCapture = vi.fn()
Element.prototype.releasePointerCapture = vi.fn()
Element.prototype.scrollIntoView = vi.fn()

// Mock Tauri APIs for tests
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn().mockResolvedValue(() => {
    // Mock unlisten function
  }),
}))

vi.mock('@tauri-apps/plugin-updater', () => ({
  check: vi.fn().mockResolvedValue(null),
}))
