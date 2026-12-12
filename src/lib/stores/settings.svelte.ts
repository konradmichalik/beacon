import { getStorageItem, setStorageItem, isTauri } from '$lib/utils/storage';

const STORAGE_KEY = 'settings';

export type BadgeMode = 'count' | 'hidden';
export type NotifyMode = 'disabled' | 'instant' | 'summary';
export type IndicatorMode = 'none' | 'dot' | 'waves';
export type IndicatorColor = 'blue' | 'red' | 'yellow' | 'green';
export const NOTIFY_SOUNDS = [
  'none',
  'bell',
  'breeze',
  'bubble',
  'chime',
  'drop',
  'echo',
  'glow',
  'harp',
  'ping',
  'pluck',
  'pop',
  'ripple',
  'shimmer',
  'sonar',
  'spark'
] as const;

export type NotifySound = (typeof NOTIFY_SOUNDS)[number];

interface Settings {
  pollingInterval: number; // in seconds
  theme: 'light' | 'dark' | 'system';
  badgeMode: BadgeMode;
  indicatorMode: IndicatorMode;
  indicatorColor: IndicatorColor;
  notifyMode: NotifyMode;
  notifySummaryMinutes: number; // summary interval in minutes
  notifySound: NotifySound;
  enrichPullRequests: boolean;
  groupPullRequests: boolean;
  enableIssues: boolean;
  globalShortcut: boolean;
  debugLog: boolean;
  exportData: boolean;
  exportReviewWarnHours: number;
}

const defaultSettings: Settings = {
  pollingInterval: 300,
  theme: 'system',
  badgeMode: 'count',
  indicatorMode: 'none',
  indicatorColor: 'blue',
  notifyMode: 'disabled',
  notifySummaryMinutes: 15,
  notifySound: 'none',
  enrichPullRequests: true,
  groupPullRequests: true,
  enableIssues: false,
  globalShortcut: true,
  debugLog: false,
  exportData: false,
  exportReviewWarnHours: 24
};

export const settingsState: Settings = $state({ ...defaultSettings });

let onPollingChange: (() => void) | null = null;
let onBadgeModeChange: (() => void) | null = null;
let onNotifyChange: (() => void) | null = null;
let onGlobalShortcutChange: ((enabled: boolean) => void) | null = null;
let onDebugLogChange: ((enabled: boolean) => void) | null = null;
let onIssuesChange: ((enabled: boolean) => void) | null = null;
let onExportDataChange: ((enabled: boolean) => void) | null = null;

export function setPollingChangeCallback(callback: () => void): void {
  onPollingChange = callback;
}

export function setBadgeModeChangeCallback(callback: () => void): void {
  onBadgeModeChange = callback;
}

export function setNotifyChangeCallback(callback: () => void): void {
  onNotifyChange = callback;
}

export function setGlobalShortcutChangeCallback(callback: (enabled: boolean) => void): void {
  onGlobalShortcutChange = callback;
}

export function setDebugLogChangeCallback(callback: (enabled: boolean) => void): void {
  onDebugLogChange = callback;
}

export function setIssuesChangeCallback(callback: (enabled: boolean) => void): void {
  onIssuesChange = callback;
}

export function setExportDataChangeCallback(callback: (enabled: boolean) => void): void {
  onExportDataChange = callback;
}

export async function initializeSettings(): Promise<void> {
  const stored = await getStorageItem<Settings>(STORAGE_KEY);
  if (stored) {
    const raw = stored as unknown as Record<string, unknown>;
    const wasDotBadge = raw.badgeMode === 'dot';
    const hadLegacyDotColor = 'dotColor' in raw;
    let migrated = false;

    // Legacy badgeMode: 'dot' migration
    if (wasDotBadge) {
      stored.badgeMode = 'hidden';
      migrated = true;
    }

    // Legacy dotColor migration
    if (hadLegacyDotColor) {
      const legacyDotColor = raw.dotColor as string;
      if (legacyDotColor === 'none') {
        stored.indicatorMode = 'none';
        stored.indicatorColor = 'blue';
      } else {
        stored.indicatorMode = 'waves';
        stored.indicatorColor = (legacyDotColor || 'blue') as IndicatorColor;
      }
      delete raw.dotColor;
      migrated = true;
    }

    // Legacy badgeMode: 'dot' without dotColor
    if (wasDotBadge && !hadLegacyDotColor && !stored.indicatorMode) {
      stored.indicatorMode = 'waves';
      stored.indicatorColor = 'blue';
      migrated = true;
    }

    Object.assign(settingsState, stored);
    if (migrated) {
      await setStorageItem(STORAGE_KEY, { ...settingsState });
    }
  }
  // Allow URL param override (used by landing page demo)
  // eslint-disable-next-line svelte/prefer-svelte-reactivity -- one-shot URL check, not reactive state
  const themeParam = new URLSearchParams(window.location.search).get('theme');
  if (themeParam === 'dark' || themeParam === 'light') {
    settingsState.theme = themeParam;
  }
  applyTheme();
}

export async function updateSettings(updates: Partial<Settings>): Promise<void> {
  const pollingChanged =
    updates.pollingInterval !== undefined &&
    updates.pollingInterval !== settingsState.pollingInterval;

  Object.assign(settingsState, updates);
  await setStorageItem(STORAGE_KEY, { ...settingsState });

  if (updates.theme) {
    applyTheme();
  }
  if (pollingChanged && onPollingChange) {
    onPollingChange();
  }
  if (
    (updates.badgeMode !== undefined ||
      updates.indicatorMode !== undefined ||
      updates.indicatorColor !== undefined) &&
    onBadgeModeChange
  ) {
    onBadgeModeChange();
  }
  if (
    (updates.notifyMode !== undefined || updates.notifySummaryMinutes !== undefined) &&
    onNotifyChange
  ) {
    onNotifyChange();
  }
  if (updates.globalShortcut !== undefined && onGlobalShortcutChange) {
    onGlobalShortcutChange(updates.globalShortcut);
  }
  if (updates.debugLog !== undefined && onDebugLogChange) {
    onDebugLogChange(updates.debugLog);
  }
  if (updates.enableIssues !== undefined && onIssuesChange) {
    onIssuesChange(updates.enableIssues);
  }
  if (updates.exportData !== undefined && onExportDataChange) {
    onExportDataChange(updates.exportData);
  }
}

function applyTheme(): void {
  const { theme } = settingsState;
  let resolved: 'light' | 'dark';

  if (theme === 'system') {
    resolved = window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  } else {
    resolved = theme;
  }

  document.documentElement.setAttribute('data-color-mode', resolved);
  if (resolved === 'dark') {
    document.documentElement.classList.add('dark');
  } else {
    document.documentElement.classList.remove('dark');
  }
}

/**
 * Listen for settings changes made in a separate window (e.g. the settings window).
 * Uses the Tauri store's onKeyChange to detect writes from other webviews.
 */
export async function listenForExternalSettingsChanges(): Promise<() => void> {
  if (!isTauri()) return () => {};

  const { Store } = await import('@tauri-apps/plugin-store');
  const store = await Store.load('settings.json');

  const unlisten = await store.onKeyChange<Settings>(STORAGE_KEY, (updated) => {
    if (!updated) return;

    const prev = { ...settingsState };
    Object.assign(settingsState, updated);

    if (updated.theme !== prev.theme) applyTheme();
    if (updated.pollingInterval !== prev.pollingInterval) onPollingChange?.();
    if (
      updated.badgeMode !== prev.badgeMode ||
      updated.indicatorMode !== prev.indicatorMode ||
      updated.indicatorColor !== prev.indicatorColor
    ) {
      onBadgeModeChange?.();
    }
    if (
      updated.notifyMode !== prev.notifyMode ||
      updated.notifySummaryMinutes !== prev.notifySummaryMinutes
    ) {
      onNotifyChange?.();
    }
    if (updated.globalShortcut !== prev.globalShortcut) {
      onGlobalShortcutChange?.(updated.globalShortcut);
    }
    if (updated.debugLog !== prev.debugLog) {
      onDebugLogChange?.(updated.debugLog);
    }
    if (updated.enableIssues !== prev.enableIssues) {
      onIssuesChange?.(updated.enableIssues);
    }
    if (updated.exportData !== prev.exportData) {
      onExportDataChange?.(updated.exportData);
    }
  });

  return unlisten;
}

// Listen for system theme changes
if (typeof window !== 'undefined') {
  window.matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => {
    if (settingsState.theme === 'system') {
      applyTheme();
    }
  });
}
