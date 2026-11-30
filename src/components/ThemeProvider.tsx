import { useEffect, useLayoutEffect, useState, useRef } from 'react'
import { ThemeProviderContext, type Theme } from '@/lib/theme-context'
import { usePreferences } from '@/services/preferences'

interface ThemeProviderProps {
  children: React.ReactNode
  defaultTheme?: Theme
  storageKey?: string
}

export function ThemeProvider({
  children,
  defaultTheme = 'system',
  storageKey = 'ui-theme',
  ...props
}: ThemeProviderProps) {
  const getStoredTheme = (): Theme | null => {
    try {
      const storage = globalThis.localStorage
      if (!storage || typeof storage.getItem !== 'function') return null
      return storage.getItem(storageKey) as Theme
    } catch {
      return null
    }
  }

  const [theme, setTheme] = useState<Theme>(
    () => getStoredTheme() || defaultTheme
  )

  // Load theme from persistent preferences
  const { data: preferences } = usePreferences()
  const hasSyncedPreferences = useRef(false)

  // Sync theme with preferences when they load
  // This is a legitimate case of syncing with external async state (persistent preferences)
  // The ref ensures this only happens once when preferences first load
  useLayoutEffect(() => {
    if (preferences?.theme && !hasSyncedPreferences.current) {
      hasSyncedPreferences.current = true
      // eslint-disable-next-line react-hooks/set-state-in-effect -- Syncing with external async preferences on initial load
      setTheme(preferences.theme as Theme)
    }
  }, [preferences?.theme])

  useEffect(() => {
    const root = window.document.documentElement

    root.classList.remove('light', 'dark')

    if (theme === 'system') {
      // Followed, not read once: an OS that switches to dark at sunset left
      // the app light until it was restarted.
      const query = window.matchMedia('(prefers-color-scheme: dark)')
      const apply = () => {
        root.classList.remove('light', 'dark')
        root.classList.add(query.matches ? 'dark' : 'light')
      }
      apply()
      query.addEventListener('change', apply)
      return () => query.removeEventListener('change', apply)
    }

    root.classList.add(theme)
  }, [theme])

  const value = {
    theme,
    setTheme: (theme: Theme) => {
      try {
        const storage = globalThis.localStorage
        if (storage && typeof storage.setItem === 'function') {
          storage.setItem(storageKey, theme)
        }
      } catch {
        // ignore storage errors
      }
      setTheme(theme)
    },
  }

  return (
    <ThemeProviderContext.Provider {...props} value={value}>
      {children}
    </ThemeProviderContext.Provider>
  )
}
