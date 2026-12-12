import type {
  ExportSnapshotV1,
  ExportView,
  NotificationSource,
  UnifiedNotification,
  UnifiedPullRequest,
  UnifiedIssue
} from '$lib/types';
import { repoShortName } from './repository';

const SCHEMA_VERSION = 1;
const APP_SLUG = 'beacon';
const HOUR_MS = 60 * 60 * 1000;
export const DEFAULT_REVIEW_WARN_HOURS = 24;

export interface ExportSnapshotInput {
  readonly displayName: string;
  readonly ttlSeconds: number;
  readonly notificationsLoaded: boolean;
  readonly filteredNotifications: readonly UnifiedNotification[];
  readonly prsLoaded: boolean;
  readonly filteredPRs: readonly UnifiedPullRequest[];
  readonly issuesEnabled: boolean;
  readonly issuesLoaded: boolean;
  readonly filteredIssues: readonly UnifiedIssue[];
  /** A review request older than this many hours puts both review views in warn. */
  readonly reviewWarnHours?: number;
  readonly now?: Date;
}

function sourceLabel(source: NotificationSource): string {
  return source === 'github' ? 'GitHub' : 'GitLab';
}

function unreadView(notifications: readonly UnifiedNotification[]): ExportView {
  const unread = notifications.filter((n) => n.unread);

  const bySource = new Map<NotificationSource, number>();
  for (const n of unread) {
    bySource.set(n.source, (bySource.get(n.source) ?? 0) + 1);
  }
  const detail = [...bySource.entries()]
    .map(([source, count]) => `${count} ${sourceLabel(source)}`)
    .join(', ');
  return {
    id: 'unread',
    label: 'Inbox',
    value: String(unread.length),
    detail: detail || undefined,
    state: unread.length > 0 ? 'warn' : 'idle'
  };
}

function oldestReviewRequest(prs: readonly UnifiedPullRequest[]): UnifiedPullRequest | undefined {
  return prs
    .filter((pr) => pr.reviewRequestedFromMe)
    .sort((a, b) => new Date(a.createdAt).getTime() - new Date(b.createdAt).getTime())[0];
}

function ageMs(pr: UnifiedPullRequest, now: Date): number {
  return Math.max(now.getTime() - new Date(pr.createdAt).getTime(), 0);
}

// German like every other on-key string of the Stream Deck plugin. Hours and
// minutes stay attached to the number, so the plugin draws them as a unit.
export function formatReviewAge(ms: number): string {
  const minutes = Math.floor(ms / 60_000);
  if (minutes < 60) return `${minutes}min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `${hours}h`;
  return `${Math.floor(hours / 24)} Tage`;
}

function reviewsView(prs: readonly UnifiedPullRequest[], now: Date, warnMs: number): ExportView {
  const requested = prs.filter((pr) => pr.reviewRequestedFromMe);
  const oldest = oldestReviewRequest(prs);
  const isStale = oldest ? ageMs(oldest, now) > warnMs : false;
  return {
    id: 'reviews',
    label: 'Review',
    value: String(requested.length),
    detail: oldest?.repository,
    state: requested.length === 0 ? 'idle' : isStale ? 'warn' : 'ok'
  };
}

/**
 * Age and repository of the review request waiting longest. Left out while no
 * review is requested, so a key cycling through the views skips it.
 */
function oldestReviewView(
  prs: readonly UnifiedPullRequest[],
  now: Date,
  warnMs: number
): ExportView | undefined {
  const oldest = oldestReviewRequest(prs);
  if (!oldest) return undefined;
  const age = ageMs(oldest, now);
  return {
    id: 'oldest-review',
    label: 'Oldest review',
    value: formatReviewAge(age),
    detail: repoShortName(oldest.repository),
    state: age > warnMs ? 'warn' : 'ok'
  };
}

function mineView(prs: readonly UnifiedPullRequest[]): ExportView {
  const mine = prs.filter((pr) => !pr.reviewRequestedFromMe);
  const failing = mine.filter((pr) => pr.ciStatus === 'failure').length;
  const mergeable = mine.filter((pr) => pr.mergeStatus === 'mergeable').length;
  const detailParts: string[] = [];
  if (failing > 0) detailParts.push(`${failing} red`);
  if (mergeable > 0) detailParts.push(`${mergeable} mergeable`);
  return {
    id: 'mine',
    label: 'Mine',
    value: String(mine.length),
    detail: detailParts.length > 0 ? detailParts.join(', ') : undefined,
    state: mine.length === 0 ? 'idle' : failing > 0 ? 'critical' : 'ok'
  };
}

function issuesView(issues: readonly UnifiedIssue[]): ExportView {
  return {
    id: 'issues',
    label: 'Issues',
    value: String(issues.length),
    detail: 'assigned',
    state: issues.length > 0 ? 'ok' : 'idle'
  };
}

/**
 * Pure serializer for the schema-v1 export snapshot (see GH-124). Callers own
 * applying the active filter bar/popover state to each list before calling
 * this — it only aggregates and formats what it is handed.
 */
export function buildExportSnapshot(input: ExportSnapshotInput): ExportSnapshotV1 | null {
  if (!input.notificationsLoaded || !input.prsLoaded) return null;
  if (input.issuesEnabled && !input.issuesLoaded) return null;

  const now = input.now ?? new Date();
  const warnMs = (input.reviewWarnHours ?? DEFAULT_REVIEW_WARN_HOURS) * HOUR_MS;
  const oldestReview = oldestReviewView(input.filteredPRs, now, warnMs);
  const views: ExportView[] = [
    unreadView(input.filteredNotifications),
    reviewsView(input.filteredPRs, now, warnMs),
    ...(oldestReview ? [oldestReview] : []),
    mineView(input.filteredPRs)
  ];
  if (input.issuesEnabled) {
    views.push(issuesView(input.filteredIssues));
  }

  return {
    schemaVersion: SCHEMA_VERSION,
    app: APP_SLUG,
    displayName: input.displayName,
    updatedAt: now.toISOString(),
    ttlSeconds: input.ttlSeconds,
    views
  };
}
