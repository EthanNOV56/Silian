import { ref } from 'vue';

export type ThemeMode = 'dark' | 'light';

const STORAGE_KEY = 'silian_admin_theme';

function loadInitialTheme(): ThemeMode {
  try {
    const saved = window.localStorage.getItem(STORAGE_KEY);
    if (saved === 'light' || saved === 'dark') {
      return saved;
    }
  } catch {
    // Ignore storage access restrictions.
  }
  return 'dark';
}

export const themeMode = ref<ThemeMode>(loadInitialTheme());

export function applyTheme(mode: ThemeMode): void {
  themeMode.value = mode;
  if (typeof document !== 'undefined') {
    document.documentElement.setAttribute('data-theme', mode);
  }
  try {
    window.localStorage.setItem(STORAGE_KEY, mode);
  } catch {
    // Ignore storage access restrictions.
  }
}

export function toggleTheme(): void {
  applyTheme(themeMode.value === 'dark' ? 'light' : 'dark');
}
