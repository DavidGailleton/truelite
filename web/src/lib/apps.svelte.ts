// Svelte binding of the apps summary: the list follows `app.query` events, and is queried again
// on (re)subscription. No timer polling. Custom apps found with newer images by Search updates
// (app-updates.svelte.ts) show an update on top of what the NAS reports.
import { SvelteSet } from 'svelte/reactivity';
import { nas, onNasClose, useTopic } from './nas.svelte';
import {
	APP_QUERY,
	APP_SELECT,
	applyAppEvent,
	deployingId,
	parseApps,
	summarize,
	withImageUpdate,
	type App,
	type AppSummary
} from './apps';
import { needsRefetch, shownError, type ErrorBody, type TopicMessage } from './ws';

const store = $state<{
	/** As the NAS reports it; `null` until the first answer. */
	list: App[] | null;
	error: ErrorBody | null;
}>({ list: null, error: null });

/** Custom apps with newer images, found by Search updates. */
const found = new SvelteSet<string>();

const list = $derived(store.list && store.list.map((a) => withImageUpdate(a, found)));

export const apps = {
	/** `null` until the first answer. */
	get list(): App[] | null {
		return list;
	},
	/** Why the app list failed; `null` after a success. */
	get error(): ErrorBody | null {
		return store.error;
	}
};

/** `app` with the newer images Search updates found, if any. Reactive. */
export function imageOverlay(app: App): App {
	return withImageUpdate(app, found);
}

/**
 * Apps whose finds were dropped while a search runs (updated, or redeployed): the search's
 * answer was worked out before, so it can't mark them again. `null` while no search runs.
 */
let droppedDuringSearch: Set<string> | null = null;

/** Drops the newer images found for app `id`: it now runs the images it just pulled. */
function drop(id: string): void {
	found.delete(id);
	droppedDuringSearch?.add(id);
}

/** A search for updates starts: remember the finds dropped until its answer. */
export function beginImageSearch(): void {
	droppedDuringSearch = new Set();
}

/**
 * Search updates found newer images for these custom apps: they replace the last search's,
 * except for the apps updated or redeployed since the search began.
 */
export function setImageUpdates(ids: Iterable<string>): void {
	const dropped = droppedDuringSearch;
	droppedDuringSearch = null;
	found.clear();
	for (const id of ids) if (!dropped?.has(id)) found.add(id);
}

/** The search gave no answer: the earlier finds stay. */
export function endImageSearch(): void {
	droppedDuringSearch = null;
}

/** App `id` was updated: its newer images are the ones it runs now. */
export function forgetImageUpdate(id: string): void {
	drop(id);
}

let request = 0;

const summary = $derived(list ? summarize(list) : null);

/** The apps counted by state, `null` until the first answer. Reactive. */
export function appSummary(): AppSummary | null {
	return summary;
}

onNasClose(() => {
	request++;
	store.list = null;
	store.error = null;
	found.clear();
	droppedDuringSearch = null;
});

/**
 * Reads the app list again after something changed it, only when it was already loaded: a list
 * no page has asked for is fetched by its own subscription when one does.
 */
export function refreshApps(): void {
	if (store.list !== null) loadApps();
}

/** Queries the app list. */
export function loadApps(): void {
	const mine = ++request;
	nas()
		.call(APP_QUERY, [[], { select: [...APP_SELECT] }])
		.then((raw) => {
			if (mine !== request) return;
			const parsed = parseApps(raw);
			if (!parsed) {
				store.error = { code: 'bad_request', message: "The NAS sent apps truelite can't read." };
				return;
			}
			store.list = parsed;
			store.error = null;
		})
		.catch((e: unknown) => {
			if (mine !== request) return;
			const error = shownError(e);
			if (error) store.error = error;
		});
}

function onAppMessage(message: TopicMessage): void {
	if ('data' in message) {
		// An app redeploying (updated from the TrueNAS UI too) runs the images it just pulled:
		// newer images found before no longer apply. A start or restart also drops them; Search
		// updates finds them again.
		const deploying = deployingId(message.data);
		if (deploying !== null) drop(deploying);
		// After a failed reload the list may lack events: read it again rather than patch it.
		const next = !store.error && store.list && applyAppEvent(store.list, message.data);
		if (next) store.list = next;
		else loadApps();
	} else if (message.status === 'ended') {
		store.error = message.error;
	} else if (needsRefetch(message)) {
		loadApps();
	}
}

/**
 * Follows the apps while the calling component is mounted. Call from component setup.
 * `retry()` subscribes again after the topic ended.
 */
export function useApps(): { retry(): void } {
	const topic = useTopic(APP_QUERY, onAppMessage);
	return {
		retry: () => {
			store.error = null;
			topic.retry();
		}
	};
}
