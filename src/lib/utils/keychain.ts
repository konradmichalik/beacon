import { isTauri } from './storage';

export type Forge = 'github' | 'gitlab';

/** The Keychain account for a connection: forge username plus host, so
 * multiple instances of the same forge type stay distinguishable. */
export function buildKeychainAccount(username: string, host: string): string {
  return `${username}@${host}`;
}

async function callKeychain<T>(cmd: string, args: Record<string, unknown>): Promise<T> {
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke<T>(cmd, args);
}

/** Store `token` in the Keychain, creating or overwriting the item. No-op
 * outside Tauri (dev/demo runs in a plain browser have no Keychain; the
 * token stays in memory for the session, as it already did before this). */
export async function setToken(forge: Forge, account: string, token: string): Promise<void> {
  if (!isTauri()) return;
  await callKeychain('keychain_set_token', { forge, account, token });
}

/** Read the token for `forge`/`account`, or `null` if there is none or the
 * app isn't running under Tauri. */
export async function getToken(forge: Forge, account: string): Promise<string | null> {
  if (!isTauri()) return null;
  return callKeychain<string | null>('keychain_get_token', { forge, account });
}

/** What the backend rejects a read with when macOS would have had to show its
 * authorization dialog and Beacon did not ask for one. */
const KEYCHAIN_LOCKED = 'keychain_locked';

/** Tauri rejects a command with the plain string the backend returned. */
export function isKeychainLocked(error: unknown): boolean {
  return error === KEYCHAIN_LOCKED;
}

/** Read the Keychain with the macOS dialog allowed. Only ever call this from a
 * click, nothing in the background may raise that dialog. Rejects when the
 * dialog is denied. No-op outside Tauri. */
export async function unlockKeychain(): Promise<void> {
  if (!isTauri()) return;
  await callKeychain('keychain_unlock', {});
}

/** Whether the token lives in an item of the macOS `security` tool. */
export async function usesSecurityTool(): Promise<boolean> {
  if (!isTauri()) return false;
  return callKeychain<boolean>('keychain_uses_security_tool', {});
}

/** Moves the token to the `security` tool or back to the app's own Keychain
 * item. Reading the old item is the click's job, so macOS may ask once. */
export async function setSecurityTool(enabled: boolean): Promise<void> {
  if (!isTauri()) return;
  await callKeychain('keychain_set_backend', { useSecurityTool: enabled });
}

/** Tells the other windows that a connection was added or unlocked, so the
 * popup starts polling without a restart. No-op outside Tauri. */
export async function announceConnectionsChanged(): Promise<void> {
  if (!isTauri()) return;
  const { emit } = await import('@tauri-apps/api/event');
  await emit('connections:changed');
}

/** Remove the Keychain item for `forge`/`account`. No-op outside Tauri. */
export async function deleteToken(forge: Forge, account: string): Promise<void> {
  if (!isTauri()) return;
  await callKeychain('keychain_delete_token', { forge, account });
}
