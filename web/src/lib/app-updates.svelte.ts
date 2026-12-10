// Svelte binding of Search updates and Update all (app-updates.ts). Kept for the whole visit, so
// a search or a batch survives leaving the apps page and coming back; cleared on logout.
import { actionCall } from './app-actions';
import { isRunning, runAction } from './app-actions.svelte';
import {
	appsWithUpdates,
	CATALOG_SYNC,
	CHECK_IMAGES,
	checkError,
	parseCheck,
	selfAppId,
	selfQuery,
	type AppImages,
	type BatchEnd,
	type CatalogOutcome
} from './app-updates';
import type { App } from './apps';
import { APP_QUERY } from './apps';
import {
	apps,
	beginImageSearch,
	endImageSearch,
	refreshApps,
	setImageUpdates
} from './apps.svelte';
import { connection, nas, onNasClose } from './nas.svelte';
import { session } from './session.svelte';
import { actionCode, failure, type JobProgress } from './ws';

interface SearchState {
	running: boolean;
	/** The image check's progress. */
	progress: JobProgress | null;
	/** When the last search ended. */
	at: Date | null;
	/** The last image check's answer. */
	results: AppImages[] | null;
	/** Why the image check failed, in plain words. */
	error: string | null;
	catalog: CatalogOutcome | null;
}

const IDLE: SearchState = {
	running: false,
	progress: null,
	at: null,
	results: null,
	error: null,
	catalog: null
};

export const search = $state<SearchState>({ ...IDLE });

interface BatchState {
	running: boolean;
	/** The user asked to stop after the current app. */
	stopping: boolean;
	total: number;
	/** Apps whose job has ended, well or not. */
	done: number;
	/** The app being updated. */
	current: string | null;
	updated: number;
	failed: string[];
	/** How the last batch ended; `null` while one runs or before the first. */
	end: BatchEnd | null;
}

const NO_BATCH: BatchState = {
	running: false,
	stopping: false,
	total: 0,
	done: 0,
	current: null,
	updated: 0,
	failed: [],
	end: null
};

export const batch = $state<BatchState>({ ...NO_BATCH, failed: [] });

// Bumped on logout: a search or batch of the previous account drops its answers.
let generation = 0;

onNasClose(() => {
	generation++;
	Object.assign(search, IDLE);
	Object.assign(batch, NO_BATCH, { failed: [] });
});

/**
 * Searches for updates: refreshes the catalog (when `canSyncCatalog`: CATALOG_WRITE) and
 * checks the custom apps' images, at the same time; then reads the app list again (no
 * `app.query` event follows a catalog sync).
 */
export async function searchUpdates(canSyncCatalog: boolean): Promise<void> {
	if (search.running) return;
	const mine = generation;
	Object.assign(search, {
		running: true,
		progress: null,
		results: null,
		error: null,
		catalog: null
	});
	beginImageSearch();
	const check = nas().call(CHECK_IMAGES, [], {
		timeout: null,
		onProgress: (progress) => {
			if (mine === generation) search.progress = progress;
		}
	});
	const sync = canSyncCatalog
		? nas().call(CATALOG_SYNC, [], { timeout: null })
		: Promise.reject(new Error('no role'));
	const [checked, synced] = await Promise.allSettled([check, sync]);
	if (mine !== generation) return;
	const results = checked.status === 'fulfilled' ? parseCheck(checked.value) : null;
	// A failed check (another tab's search running, a timeout) keeps the earlier finds: they
	// stay true until the app is updated or redeployed, which drops them.
	if (results) setImageUpdates(appsWithUpdates(results));
	else endImageSearch();
	if (results) {
		search.results = results;
	} else if (checked.status === 'fulfilled') {
		search.error = "The server sent an answer truelite can't read.";
	} else {
		search.error = checkError(failure(checked.reason));
	}
	search.catalog = !canSyncCatalog
		? 'no-role'
		: synced.status === 'fulfilled'
			? 'synced'
			: failure(synced.reason).errname === 'EACCES'
				? 'no-role'
				: 'failed';
	search.running = false;
	search.progress = null;
	search.at = new Date();
	refreshApps();
}

/**
 * Which of the apps `ids` is truelite itself (`selfAppId` in app-updates.ts), asked of the NAS
 * when Update all opens: no search is needed for it. `null` when none is, or on any error (the
 * name and image checks of `isTruelite` still apply).
 */
export async function findSelfApp(ids: readonly string[]): Promise<string | null> {
	if (ids.length === 0) return null;
	try {
		const raw = await nas().call(APP_QUERY, selfQuery(ids));
		return selfAppId(raw, session.user?.container);
	} catch {
		return null;
	}
}

/** Asks a running Update all to stop once the current app is done. */
export function stopBatch(): void {
	if (batch.running) batch.stopping = true;
}

/**
 * Updates `plan` (`updatePlan` in app-updates.ts) one app at a time. Each app is read again
 * from the live list first: one that no longer has an update, is no longer running, or
 * already has an action running is passed over. Stops early when asked, and when the link drops (truelite may be the app being
 * updated).
 */
export async function updateAll(plan: readonly App[]): Promise<void> {
	if (batch.running || plan.length === 0) return;
	const mine = generation;
	Object.assign(batch, NO_BATCH, { running: true, total: plan.length, failed: [] });
	let end: BatchEnd = 'done';
	for (const planned of plan) {
		if (batch.stopping) {
			end = 'stopped';
			break;
		}
		if (connection.status !== 'up') {
			end = 'dropped';
			break;
		}
		const app = apps.list?.find((a) => a.id === planned.id);
		// Another action on it (a row's own Update, say) already runs: pass over it.
		const ready =
			app &&
			app.update !== null &&
			(app.state === 'running' || app.state === 'crashed') &&
			!isRunning(app.id);
		if (ready) {
			batch.current = app.name;
			const error = await runAction(app.id, 'update', actionCall('update', app), app.state);
			if (mine !== generation) return;
			if (error === null) {
				batch.updated++;
			} else {
				const code = actionCode(error);
				if (code === 'disconnected' || code === 'reconnecting' || code === 'logged_out') {
					batch.done++;
					end = 'dropped';
					break;
				}
				batch.failed.push(app.name);
			}
		}
		batch.done++;
	}
	Object.assign(batch, { running: false, stopping: false, current: null, end });
}
