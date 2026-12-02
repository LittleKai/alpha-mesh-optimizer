import { getCurrentWindow } from '@tauri-apps/api/window';

export type ThemePreference = 'light' | 'dark' | 'system';
export type ResolvedTheme = 'light' | 'dark';

const THEME_STORAGE_KEY = 'alpha-mesh-opt:theme';

function isThemePreference(value: string | null): value is ThemePreference {
  return value === 'light' || value === 'dark' || value === 'system';
}

export function loadThemePreference(): ThemePreference {
  try {
    const saved = localStorage.getItem(THEME_STORAGE_KEY);
    return isThemePreference(saved) ? saved : 'system';
  } catch {
    return 'system';
  }
}

export function saveThemePreference(pref: ThemePreference): void {
  try {
    localStorage.setItem(THEME_STORAGE_KEY, pref);
  } catch {
    // Storage may be unavailable in restricted WebView contexts.
  }
}

export function resolveSystemTheme(): ResolvedTheme {
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  }
  return 'light';
}

export function applyDomTheme(pref: ThemePreference, resolved: ResolvedTheme): void {
  const root = document.documentElement;
  root.dataset.theme = pref;
  root.dataset.resolvedTheme = resolved;
  root.style.colorScheme = resolved;
}

let nativeThemeSyncSeq = 0;

export async function syncNativeWindowTheme(
  pref: ThemePreference,
  getCurrentPref: () => ThemePreference
): Promise<void> {
  const seq = ++nativeThemeSyncSeq;
  try {
    const win = getCurrentWindow();
    await win.setTheme(pref === 'system' ? null : pref);
    if (seq !== nativeThemeSyncSeq) return;
    if (pref === 'system' && getCurrentPref() === 'system') {
      // Re-read Tauri's resolved native theme to avoid the Windows WebView2
      // race where matchMedia briefly lags behind setTheme(null).
      const nativeTheme = await win.theme();
      if (seq !== nativeThemeSyncSeq) return;
      if (getCurrentPref() === 'system') {
        const resolved: ResolvedTheme =
          nativeTheme === 'dark' || nativeTheme === 'light'
            ? nativeTheme
            : resolveSystemTheme();
        applyDomTheme('system', resolved);
      }
    }
  } catch {
    // Native Tauri window API is unavailable during standalone browser preview.
  }
}

export function bindSystemThemeListeners(getCurrentPref: () => ThemePreference): void {
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    const media = window.matchMedia('(prefers-color-scheme: dark)');
    const onMediaChange = (ev: MediaQueryListEvent) => {
      if (getCurrentPref() === 'system') {
        applyDomTheme('system', ev.matches ? 'dark' : 'light');
      }
    };
    media.addEventListener('change', onMediaChange);
  }

  try {
    void getCurrentWindow()
      .onThemeChanged(({ payload }) => {
        if (getCurrentPref() === 'system' && (payload === 'light' || payload === 'dark')) {
          applyDomTheme('system', payload);
        }
      })
      .catch(() => {
        // Ignore when running outside Tauri shell.
      });
  } catch {
    // Ignore when running outside Tauri shell.
  }
}
