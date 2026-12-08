<script lang="ts">
  import './app.css';
  import TrayPopup from './lib/components/layout/TrayPopup.svelte';
  import SettingsView from './lib/components/settings/SettingsView.svelte';
  import { initializeConnections, hasAnyServiceConfigured } from './lib/stores/connections.svelte';
  import {
    settingsState,
    initializeSettings,
    setPollingChangeCallback,
    setBadgeModeChangeCallback,
    setGlobalShortcutChangeCallback,
    setDebugLogChangeCallback,
    setIssuesChangeCallback,
    setExportDataChangeCallback,
    listenForExternalSettingsChanges
  } from './lib/stores/settings.svelte';
  import {
    initializeMuteRules,
    setMuteRulesChangeCallback,
    listenForExternalMuteRuleChanges
  } from './lib/stores/mute-rules.svelte';
  import { initializeSnoozed, setSnoozeChangeCallback } from './lib/stores/snooze.svelte';
  import { loadStarredPRs } from './lib/stores/starred-prs.svelte';
  import {
    startPolling,
    stopPolling,
    restartPolling,
    refreshBadge,
    isDemoMode,
    loadDemoData,
    setupNotificationListener,
    loadPersistedReadIds,
    loadPersistedDismissedIds,
    loadPersistedSyntheticNotifications
  } from './lib/stores/notifications.svelte';
  import { setupPlatformStatusListener } from './lib/stores/platform-status.svelte';
  import {
    startPRPolling,
    stopPRPolling,
    restartPRPolling,
    loadDemoPRs
  } from './lib/stores/pull-requests.svelte';
  import { startIssuePolling, stopIssuePolling, loadDemoIssues } from './lib/stores/issues.svelte';
  import { initExportEffect, requestExportDelete } from './lib/stores/export.svelte';
  import Toast from './lib/components/ui/Toast.svelte';
  import { startConsoleCapture, stopConsoleCapture, info as logInfo } from './lib/utils/logger';
  import { onMount } from 'svelte';
  import { isTauri } from './lib/utils/storage';
  import { playLogo } from './lib/stores/logo-motion.svelte';

  const isSettingsWindow = new URLSearchParams(window.location.search).get('window') === 'settings';

  let isInitializing = $state(true);
  let opening = $state(true);
  let initialTab: 'notifications' | 'settings' = $state('notifications');

  onMount(() => {
    let unlistenNotifications: (() => void) | undefined;
    let unlistenSettings: (() => void) | undefined;
    let unlistenKeychain: (() => void) | undefined;
    let unlistenMuteRules: (() => void) | undefined;
    let unlistenPlatformStatus: (() => void) | undefined;
    let stopExportEffect: (() => void) | undefined;
    let unlistenPopupShown: (() => void) | undefined;
    let destroyed = false;

    async function initialize(): Promise<void> {
      try {
        // Registered before any other await so a status event emitted while
        // the rest of init is still running isn't missed until the next poll.
        unlistenPlatformStatus = await setupPlatformStatusListener();

        await initializeSettings();

        if (settingsState.debugLog) {
          startConsoleCapture();
          logInfo('app', 'frontend initializing (debug log enabled)');
        }
        await initializeMuteRules();
        // Both windows render the mute-rule editor, so both need to follow the
        // other's edits. Only the tray window gets the badge callback below.
        unlistenMuteRules = await listenForExternalMuteRuleChanges();
        await initializeSnoozed();
        await loadStarredPRs();

        if (isSettingsWindow) {
          await initializeConnections();
          return;
        }

        const { invoke } = await import('@tauri-apps/api/core');

        // If user disabled the global shortcut, unregister it (Rust registers by default)
        if (!settingsState.globalShortcut) {
          await invoke('unregister_global_shortcut');
        }
        setGlobalShortcutChangeCallback(async (enabled) => {
          await invoke(enabled ? 'register_global_shortcut' : 'unregister_global_shortcut');
        });

        setPollingChangeCallback(() => {
          restartPolling();
          restartPRPolling();
          if (settingsState.enableIssues) startIssuePolling();
        });
        setBadgeModeChangeCallback(refreshBadge);
        setMuteRulesChangeCallback(refreshBadge);
        setSnoozeChangeCallback(refreshBadge);
        setIssuesChangeCallback((enabled) => {
          if (enabled && hasAnyServiceConfigured()) {
            startIssuePolling();
          } else {
            stopIssuePolling();
          }
        });
        unlistenSettings = await listenForExternalSettingsChanges();
        // The unlock happens in whichever window shows the card. Polling only
        // starts for connected services, so a launch that found them all locked
        // has to start it now.
        const { listen } = await import('@tauri-apps/api/event');
        unlistenKeychain = await listen('keychain:unlocked', async () => {
          await initializeConnections();
          if (!hasAnyServiceConfigured()) return;
          startPolling();
          startPRPolling();
          if (settingsState.enableIssues) startIssuePolling();
        });
        setDebugLogChangeCallback((enabled) => {
          if (enabled) {
            startConsoleCapture();
            logInfo('app', 'debug log enabled');
          } else {
            logInfo('app', 'debug log disabled');
            stopConsoleCapture();
          }
        });
        setExportDataChangeCallback((enabled) => {
          if (!enabled) {
            requestExportDelete();
          }
        });
        // Reconciles a leftover data.json from a process that exited between
        // persisting the disabled setting and deleting the file.
        if (!settingsState.exportData) {
          requestExportDelete();
        }
        // Store-level, not component-level (GH-127): must keep running for
        // the lifetime of this window regardless of whether the tray popup
        // is ever opened, since that's where the export data is expected to
        // come from in normal background use.
        // The component may have unmounted while an earlier `await` above was
        // still pending — in that case the cleanup below already ran (with
        // `stopExportEffect` still undefined, a no-op) and starting the
        // effect now would leak it for the rest of this JS context.
        if (!destroyed) {
          stopExportEffect = initExportEffect();
        }
        await initializeConnections();

        // Restore persisted read/dismissed state before listening for updates
        await loadPersistedReadIds();
        await loadPersistedDismissedIds();
        await loadPersistedSyntheticNotifications();

        // Listen for notification updates from Rust backend
        unlistenNotifications = await setupNotificationListener();

        if (isDemoMode()) {
          loadDemoData();
          loadDemoPRs();
          loadDemoIssues();
        } else if (hasAnyServiceConfigured()) {
          startPolling();
          startPRPolling();
          if (settingsState.enableIssues) startIssuePolling();
        } else {
          initialTab = 'settings';
        }
      } finally {
        isInitializing = false;
        playLogo('open');
      }
    }

    // Replays the open animation each time the tray window is shown again.
    async function listenForPopupShown(): Promise<void> {
      if (!isTauri()) return;
      const { listen } = await import('@tauri-apps/api/event');
      const unlisten = await listen('popup-shown', () => {
        opening = false;
        requestAnimationFrame(() => (opening = true));
        playLogo('open');
      });
      if (destroyed) unlisten();
      else unlistenPopupShown = unlisten;
    }

    initialize();
    listenForPopupShown();

    return () => {
      destroyed = true;
      stopPolling();
      stopPRPolling();
      stopIssuePolling();
      unlistenNotifications?.();
      unlistenSettings?.();
      unlistenKeychain?.();
      unlistenMuteRules?.();
      unlistenPlatformStatus?.();
      unlistenPopupShown?.();
      stopExportEffect?.();
    };
  });
</script>

{#if isInitializing}
  <div class="flex h-screen items-center justify-center bg-background">
    <div
      class="h-5 w-5 animate-spin rounded-full border-2 border-primary border-t-transparent"
    ></div>
  </div>
{:else if isSettingsWindow}
  <div class="h-screen overflow-y-auto bg-background">
    <SettingsView />
  </div>
{:else}
  <div class={opening ? 'animate-popup-open' : 'opacity-0'}>
    <TrayPopup {initialTab} />
  </div>
{/if}
<Toast />
