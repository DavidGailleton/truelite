// The wait for a restarting or shut-down NAS (#43), as reactive state kept in sessionStorage so
// it survives the session ending and a page reload. Deliberately not reset by onNasClose: the
// login page goes on with it. The rules live in restart.ts.
import { untrack } from 'svelte';
import {
	parseWait,
	RESTART_KEY,
	serializeWait,
	stepWait,
	waitDeadline,
	type JobsVerdict,
	type RestartKind,
	type RestartWait,
	type WaitEnd,
	type WaitSignal
} from './restart';

function storage(): Storage | null {
	try {
		return sessionStorage;
	} catch {
		return null;
	}
}

function read(): RestartWait | null {
	try {
		return parseWait(storage()?.getItem(RESTART_KEY) ?? null, Date.now());
	} catch {
		return null;
	}
}

export const restart = $state<{ wait: RestartWait | null }>({ wait: read() });

const ends: ((reason: WaitEnd) => void)[] = [];

/**
 * Registers a reset run by {@link endRestartWait} with why the wait ended, so a store that took
 * the NAS for going down stops saying so (and stops blocking its buttons) once the wait ends.
 * Stores call it once, at module load.
 */
export function onRestartEnd(reset: (reason: WaitEnd) => void): void {
	ends.push(reset);
}

function store(wait: RestartWait): void {
	restart.wait = wait;
	try {
		storage()?.setItem(RESTART_KEY, serializeWait(wait));
	} catch {
		// Private mode or full storage: the wait only lasts until a reload.
	}
}

/**
 * The NAS is going down: show the restart screen until it is back. `guess`: only the browser's
 * link dropped, so the NAS may still be up. `down`: the NAS is already seen down. `boot`: the
 * NAS boot id before the action, when known.
 */
export function beginRestartWait(
	kind: RestartKind,
	host: string | null,
	{
		guess = false,
		down = false,
		boot = null
	}: { guess?: boolean; down?: boolean; boot?: string | null } = {}
): void {
	const now = Date.now();
	store({ kind, host, since: now, guess, down, boot, graceFrom: now });
}

/** The NAS is back, never went down, the wait expired, or the user stopped waiting. */
export function endRestartWait(reason: WaitEnd = 'stopped'): void {
	restart.wait = null;
	try {
		storage()?.removeItem(RESTART_KEY);
	} catch {
		// Nothing stored then.
	}
	for (const reset of ends) reset(reason);
}

/**
 * Applies what is known of the NAS to the wait (see `stepWait`): stores it once the NAS is seen
 * down, ends it when the NAS is back, never went down, or the wait expired. Returns why it ended,
 * else `null`.
 */
export function applyWaitSignal(signal: WaitSignal): WaitEnd | null {
	const wait = restart.wait;
	if (!wait) return null;
	const next = stepWait(wait, signal, Date.now());
	if ('end' in next) {
		endRestartWait(next.end);
		return next.end;
	}
	if (next !== wait) store(next);
	return null;
}

export interface WatchOptions {
	/** Runs when this watch ended the wait, with the wait that ended. */
	onend?: (reason: WaitEnd, wait: RestartWait) => void;
	/**
	 * Asks the NAS whether a restart is under way (its power jobs). Only where a session can
	 * ask: then a guess is checked as soon as the NAS answers, and no wait ends as `not-down`
	 * while a restart job is under way.
	 */
	confirm?: () => Promise<JobsVerdict>;
}

/** A confirmation under way: one at a time. */
let confirming = false;

/**
 * Asks the NAS's jobs about `wait`. `grace`: its grace ran out, so anything but a restart under
 * way ends it as `not-down`; otherwise it is a guess, ended only when no restart job exists.
 */
function confirmWait(
	wait: RestartWait,
	grace: boolean,
	confirm: () => Promise<JobsVerdict>,
	ended: (reason: WaitEnd, wait: RestartWait) => void
): void {
	if (confirming) return;
	confirming = true;
	confirm()
		.catch((): JobsVerdict => 'unknown')
		.then((verdict) => {
			confirming = false;
			// The wait changed or ended meanwhile: the answer is about another state.
			if (restart.wait !== wait) return;
			if (verdict === 'going-down') {
				store({ ...wait, guess: false, graceFrom: Date.now() });
			} else if (grace || verdict === 'not-down') {
				endRestartWait('not-down');
				ended('not-down', wait);
			}
		});
}

/**
 * Applies `signal` to the wait as {@link useRestartWatch} does: like {@link applyWaitSignal}, but
 * with `confirm` a guess is checked as soon as the NAS answers on the same boot, and the grace
 * running out asks the NAS's jobs before ending the wait as `not-down`.
 */
export function followWait(signal: WaitSignal, { onend, confirm }: WatchOptions = {}): void {
	const ended = (reason: WaitEnd, wait: RestartWait) => onend?.(reason, wait);
	const wait = restart.wait;
	if (!wait) return;
	const next = stepWait(wait, signal, Date.now());
	if ('end' in next) {
		if (next.end === 'not-down' && confirm) {
			confirmWait(wait, true, confirm, ended);
			return;
		}
		endRestartWait(next.end);
		ended(next.end, wait);
		return;
	}
	if (next !== wait) store(next);
	// The NAS answers on the same boot: did the action reach it?
	else if (confirm && wait.guess && !wait.down && signal === 'up-same') {
		confirmWait(wait, false, confirm, ended);
	}
}

/**
 * Follows the wait while the calling component is mounted: applies `signal()` whenever it or the
 * wait changes, and again at the wait's deadline (see {@link followWait}).
 * Call from component setup.
 */
export function useRestartWatch(signal: () => WaitSignal, options: WatchOptions = {}): void {
	const apply = () => followWait(signal(), options);
	$effect(() => {
		const wait = restart.wait;
		if (!wait) return;
		signal(); // re-run when it changes
		untrack(apply);
		// A changed or ended wait runs this effect again, which sets the right timer.
		if (untrack(() => restart.wait) !== wait) return;
		const timer = setTimeout(apply, Math.max(0, waitDeadline(wait) - Date.now()));
		return () => clearTimeout(timer);
	});
}
