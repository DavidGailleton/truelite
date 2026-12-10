// Search updates (#59, #60) and Update all (#62) on the apps page. Framework-free so it can be
// unit-tested: the Svelte binding lives in app-updates.svelte.ts.
//
// Search updates runs two jobs at once:
// - `catalog.sync` (CATALOG_WRITE): TrueNAS refreshes its catalog now instead of at its daily
//   sync, so catalog apps report new versions in `app.query`;
// - `truelite.check_app_images`: truelite's server asks the registries whether the tags in each
//   custom app's compose file now point to newer images (docs/ws-protocol.md). TrueNAS itself
//   checks only once a day and the API can't start that check.
import type { App } from './apps';
import { isObj, isStr } from './system';
import { actionCode, type ErrorBody } from './ws';

export const CATALOG_SYNC = 'catalog.sync';
export const CHECK_IMAGES = 'truelite.check_app_images';

export type ImageStatus = 'update' | 'current' | 'pinned' | 'not_pulled' | 'skipped' | 'failed';

const STATUSES: readonly ImageStatus[] = [
	'update',
	'current',
	'pinned',
	'not_pulled',
	'skipped',
	'failed'
];

export interface ImageCheck {
	/** The compose service. */
	service: string;
	/** The image as written in the compose file. */
	image: string;
	status: ImageStatus;
	/** Why it wasn't checked, in plain words. */
	reason: string | null;
}

export interface AppImages {
	app: string;
	/** At least one image has a newer build under the same tag. */
	update: boolean;
	/** Why the app's compose file couldn't be read. */
	error: string | null;
	images: ImageCheck[];
}

function parseImage(raw: unknown): ImageCheck | null {
	if (!isObj(raw) || !isStr(raw.service) || !isStr(raw.image)) return null;
	const status = STATUSES.find((s) => s === raw.status);
	if (!status) return null;
	return {
		service: raw.service,
		image: raw.image,
		status,
		reason: isStr(raw.reason) && raw.reason !== '' ? raw.reason : null
	};
}

/** The answer of {@link CHECK_IMAGES}; `null` when it isn't one. Unreadable entries are dropped. */
export function parseCheck(raw: unknown): AppImages[] | null {
	if (!isObj(raw) || !Array.isArray(raw.apps)) return null;
	const apps: AppImages[] = [];
	for (const a of raw.apps) {
		if (!isObj(a) || !isStr(a.app) || a.app === '') continue;
		const images = Array.isArray(a.images)
			? a.images.map(parseImage).filter((i): i is ImageCheck => i !== null)
			: [];
		apps.push({
			app: a.app,
			update: images.some((i) => i.status === 'update'),
			error: isStr(a.error) && a.error !== '' ? a.error : null,
			images
		});
	}
	return apps;
}

/** The apps with newer images. */
export function appsWithUpdates(results: readonly AppImages[]): string[] {
	return results.filter((a) => a.update).map((a) => a.app);
}

/** Something the check couldn't tell, for the "couldn't check" list. */
export interface Unchecked {
	app: string;
	/** The image, or `null` when the whole app couldn't be read. */
	image: string | null;
	reason: string;
}

const UNCHECKED_REASON: Partial<Record<ImageStatus, string>> = {
	not_pulled: 'not downloaded on the NAS (is the app stopped?)',
	skipped: 'not checked',
	failed: "couldn't check"
};

/** What the check couldn't tell: unreadable apps, skipped, failed and missing images. */
export function uncheckedImages(results: readonly AppImages[]): Unchecked[] {
	const out: Unchecked[] = [];
	for (const a of results) {
		if (a.error) out.push({ app: a.app, image: null, reason: a.error });
		for (const i of a.images) {
			const fallback = UNCHECKED_REASON[i.status];
			if (fallback) out.push({ app: a.app, image: i.image, reason: i.reason ?? fallback });
		}
	}
	return out;
}

/** What became of the catalog sync. */
export type CatalogOutcome = 'synced' | 'no-role' | 'failed';

/** The catalog part of the search, when it needs saying. */
export function catalogNote(outcome: CatalogOutcome | null): string | null {
	switch (outcome) {
		case 'no-role':
			return "Catalog apps weren't refreshed: that needs the Catalog write role (CATALOG_WRITE).";
		case 'failed':
			return "Catalog apps weren't refreshed: the NAS couldn't sync its catalog.";
		default:
			return null;
	}
}

/**
 * The line after a search: when it ran and what the list now shows. `complete` is false when the
 * image check or the catalog sync didn't run or failed: no update found then doesn't mean none.
 */
export function searchSummary(at: Date, updates: number, complete: boolean): string {
	const time = at.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
	const found =
		updates > 0
			? `${updates} ${updates === 1 ? 'app has' : 'apps have'} an update`
			: complete
				? 'all apps are up to date'
				: "no update found, but part of the search didn't run";
	return `Searched at ${time}: ${found}.`;
}

/** The image check's failure in plain words. */
export function checkError(error: ErrorBody): string {
	if (error.errname === 'EACCES') {
		return "Your account can't read the apps' settings. It needs the Apps read role (APPS_READ).";
	}
	switch (actionCode(error)) {
		case 'disconnected':
		case 'reconnecting':
		case 'logged_out':
			return 'The connection dropped during the search. Try again once it is back.';
		case 'check_running':
			return 'A search for updates is already running. Try again when it ends.';
		case 'busy':
			return 'The NAS is busy right now. Try again in a moment.';
		case 'timeout':
			return 'The NAS or the registries took too long to answer. Try again later.';
		default:
			return `Couldn't check the custom apps' images: ${error.message}`;
	}
}

/** The apps of an Update all, in order, and those it leaves out. */
export interface UpdatePlan {
	apps: App[];
	/** Stopped apps with an update: TrueNAS updates only running (or crashed) apps. */
	skipped: App[];
}

/** Whether `image` (`ghcr.io/x/truelite:1`, `truelite@sha256:…`) is a truelite image. */
function isTrueliteImage(image: string): boolean {
	return /^truelite([:@]|$)/.test(image.split('/').pop() ?? '');
}

/**
 * Whether `app` is truelite itself: the app whose container truelite runs in (`selfId`, see
 * {@link selfAppId}), its name, or an image named `…/truelite` in the image check's results.
 */
export function isTruelite(
	app: App,
	results: readonly AppImages[],
	selfId: string | null = null
): boolean {
	if (app.id === selfId || app.name === 'truelite') return true;
	const checked = results.find((r) => r.app === app.id);
	return checked?.images.some((i) => isTrueliteImage(i.image)) ?? false;
}

/** `app.query` params for the containers of the apps `ids`: to find truelite among them. */
export function selfQuery(ids: readonly string[]): unknown[] {
	return [[['id', 'in', [...ids]]], { select: ['id', 'active_workloads.container_details'] }];
}

/**
 * The id of the app truelite runs in, from a {@link selfQuery} answer: the app with a container
 * whose id starts with `container` (the server's own, `container` in the session; the full id or
 * Docker's 12-digit short one), else one running a `…/truelite` image. `null` when none is.
 */
export function selfAppId(raw: unknown, container: string | undefined): string | null {
	if (!Array.isArray(raw)) return null;
	const entries = raw.filter(isObj).map((a) => {
		const workloads = isObj(a.active_workloads) ? a.active_workloads : {};
		const details = Array.isArray(workloads.container_details)
			? workloads.container_details.filter(isObj)
			: [];
		return { id: isStr(a.id) ? a.id : null, details };
	});
	const find = (match: (c: Record<string, unknown>) => boolean) =>
		entries.find((e) => e.id !== null && e.details.some(match))?.id ?? null;
	const own = container?.toLowerCase();
	return (
		(own ? find((c) => isStr(c.id) && c.id.toLowerCase().startsWith(own)) : null) ??
		find((c) => isStr(c.image) && isTrueliteImage(c.image))
	);
}

/**
 * The apps Update all updates, by name, truelite itself last: updating it restarts the server
 * this page talks to. Stopped apps are skipped, changing ones (starting, stopping) left out.
 * `selfId` is the app truelite runs in, when known ({@link selfAppId}).
 */
export function updatePlan(
	apps: readonly App[],
	results: readonly AppImages[] = [],
	selfId: string | null = null
): UpdatePlan {
	const withUpdate = apps
		.filter((a) => a.update !== null)
		.sort((a, b) => a.name.localeCompare(b.name));
	const ready = withUpdate.filter((a) => a.state === 'running' || a.state === 'crashed');
	const self = ready.filter((a) => isTruelite(a, results, selfId));
	return {
		apps: [...ready.filter((a) => !self.includes(a)), ...self],
		skipped: withUpdate.filter((a) => a.state === 'stopped')
	};
}

/** Why an Update all ended early, or `done`. */
export type BatchEnd = 'done' | 'stopped' | 'dropped';

/** The line after an Update all. */
export function batchSummary(end: BatchEnd, updated: number, failed: readonly string[]): string {
	if (end === 'dropped') {
		return "The connection dropped, so the remaining updates weren't started. If truelite was updating itself, this is expected: log in again once it's back, then check the list.";
	}
	const parts: string[] = [];
	if (updated > 0) parts.push(`${updated} ${updated === 1 ? 'app' : 'apps'} updated`);
	if (failed.length > 0) parts.push(`failed: ${failed.join(', ')}`);
	if (end === 'stopped') parts.push('stopped before the rest');
	return parts.length > 0 ? `${capitalize(parts.join('; '))}.` : 'Nothing was updated.';
}

function capitalize(s: string): string {
	return s.charAt(0).toUpperCase() + s.slice(1);
}
