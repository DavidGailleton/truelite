// Waiting for the NAS through a restart or a shutdown (#43). The NAS session never survives a
// restart (the NAS forgets truelite's token), so the wait outlives it: it is kept in
// sessionStorage and the login page goes on with it, asking `GET /api/nas` until the NAS
// answers. Framework-free so it can be unit-tested: the Svelte binding lives in
// restart.svelte.ts, the screen in components/RestartScreen.svelte.
//
// The wait ends on what the NAS did, never on a local guess:
// - `back`: the NAS answers with another boot id than when the wait began (proof it restarted,
//   even when truelite runs on the NAS and nothing was seen go down), or, with no boot id to
//   compare, it was seen down and answers again.
// - `not-down`: the NAS is still up on the same boot after NOT_DOWN_GRACE_MS. In the app, where
//   a session can ask the NAS, its power jobs decide first (see `jobsVerdict`): a restart job
//   under way keeps the wait, none ends it at once for a *guess* (the browser's own link
//   dropped after the call went out, so the call may never have reached the NAS).
// - `expired` after MAX_WAIT_MS, `stopped` by the user.
import type { Status } from './ws';

export type RestartKind = 'reboot' | 'shutdown';

export interface RestartWait {
	kind: RestartKind;
	/** The NAS name, when it was known. */
	host: string | null;
	/** When the wait began (ms since the epoch). */
	since: number;
	/** Only a guess that the NAS goes down: the browser's link dropped, not the NAS's. */
	guess: boolean;
	/** The NAS was seen down since the wait began. */
	down: boolean;
	/** The NAS boot id when the wait began, when known: another one proves it restarted. */
	boot: string | null;
	/** When the NAS was last known to be going down (ms since the epoch): the grace runs from it. */
	graceFrom: number;
}

/** sessionStorage key: per tab, gone when the tab closes. */
export const RESTART_KEY = 'truelite.restart';

/** A wait older than this is forgotten: the NAS is not coming back on its own. */
export const MAX_WAIT_MS = 60 * 60 * 1000;

const MINUTE = 60 * 1000;

/**
 * How long the NAS may stay up on the same boot before the wait ends as `not-down`: longer than
 * a busy NAS takes to stop its apps and VMs.
 */
export const NOT_DOWN_GRACE_MS = 15 * MINUTE;

/** The words of the restart screen. */
export function restartTitle({ kind, host }: RestartWait): string {
	const name = host ?? 'the NAS';
	return kind === 'reboot' ? `Restarting ${name}…` : `Shutting down ${name}`;
}

export function restartText(kind: RestartKind): string {
	return kind === 'reboot'
		? 'This takes a few minutes. This page goes on by itself when the NAS is back.'
		: "The NAS stays off until someone powers it on: truelite can't turn it on. This page goes on by itself when it is back.";
}

/** The note on the login form once the NAS answers again. */
export function backText(host: string | null): string {
	return `${host ?? 'The NAS'} is back. Log in again.`;
}

/** The note on the login form when the NAS never went down after all. */
export function notDownText(host: string | null): string {
	return `${host ?? 'The NAS'} didn't restart or shut down: it's still running.`;
}

/** "less than a minute", "1 min", "12 min". */
export function elapsedText(ms: number): string {
	const minutes = Math.floor(Math.max(0, ms) / MINUTE);
	return minutes < 1 ? 'less than a minute' : `${minutes} min`;
}

/**
 * How long to wait before asking again whether the NAS is back: often during a restart, rarely
 * for a NAS that was shut down or that takes far longer than a restart should.
 */
export function pollDelay(kind: RestartKind, elapsedMs: number): number {
	return kind === 'reboot' && elapsedMs < 15 * MINUTE ? 3000 : 15000;
}

/** The stored wait, or `null` when there is none, it is malformed or too old. */
export function parseWait(raw: string | null, now: number): RestartWait | null {
	if (!raw) return null;
	let value: unknown;
	try {
		value = JSON.parse(raw);
	} catch {
		return null;
	}
	if (typeof value !== 'object' || value === null) return null;
	const { kind, host, since, guess, down, boot, graceFrom } = value as Record<string, unknown>;
	if (kind !== 'reboot' && kind !== 'shutdown') return null;
	if (host !== null && typeof host !== 'string') return null;
	if (typeof since !== 'number' || !Number.isFinite(since)) return null;
	// A clock set back would make a fresh wait look like it comes from the future.
	if (now - since > MAX_WAIT_MS || since - now > MINUTE) return null;
	// Entries stored before a field existed load with its default: a sure wait not yet seen
	// down, no boot id, the grace from the start.
	return {
		kind,
		host,
		since,
		guess: guess === true,
		down: down === true,
		boot: typeof boot === 'string' && boot ? boot : null,
		graceFrom:
			typeof graceFrom === 'number' && Number.isFinite(graceFrom) && graceFrom >= since
				? graceFrom
				: since
	};
}

export function serializeWait(wait: RestartWait): string {
	return JSON.stringify(wait);
}

/** Answer of `GET /api/nas`, plus `unreachable` when truelite itself did not answer. */
export type NasReach = 'up' | 'down' | 'cert_mismatch' | 'unreachable';

/** A `GET /api/nas` answer: whether the NAS answers, and its boot id when it gave one. */
export interface NasProbe {
	reach: NasReach;
	boot: string | null;
}

/**
 * What is known of the NAS right now: down; up on the boot the wait began on (`up-same`), on
 * another (`up-new`), or on a boot that can't be compared (`up`); or nothing (`unknown`).
 */
export type WaitSignal = 'down' | 'up-same' | 'up-new' | 'up' | 'unknown';

/** Why a wait ended: the NAS came back, never went down, the wait expired, or the user stopped. */
export type WaitEnd = 'back' | 'not-down' | 'expired' | 'stopped';

/**
 * The signal of the live connection's status. truelite says when its link to the NAS drops;
 * the browser being `offline` says nothing about the NAS. With the session still alive, the NAS
 * still holds truelite's token, so it did not restart: `up` is the same boot.
 */
export function statusSignal(status: Status): WaitSignal {
	return status === 'nas-reconnecting' ? 'down' : status === 'up' ? 'up-same' : 'unknown';
}

/** The signal of a `GET /api/nas` answer. A changed certificate still means the NAS answers. */
export function reachSignal(probe: NasProbe | null, wait: RestartWait | null): WaitSignal {
	if (!probe) return 'unknown';
	if (probe.reach === 'down') return 'down';
	if (probe.reach !== 'up' && probe.reach !== 'cert_mismatch') return 'unknown';
	if (!probe.boot || !wait?.boot) return 'up';
	return probe.boot === wait.boot ? 'up-same' : 'up-new';
}

/**
 * The wait after `signal`: the same object when nothing changed, a new one once the NAS is seen
 * down (or seen back on the same boot after a drop), or why it ended.
 */
export function stepWait(
	wait: RestartWait,
	signal: WaitSignal,
	now: number
): RestartWait | { end: WaitEnd } {
	if (now - wait.since >= MAX_WAIT_MS) return { end: 'expired' };
	switch (signal) {
		case 'down':
			return wait.down ? wait : { ...wait, down: true };
		case 'up-new':
			return { end: 'back' };
		case 'up':
			if (wait.down) return { end: 'back' };
			break;
		case 'up-same':
			// It answers again on the same boot: the drop was not the restart. The grace starts
			// again from now.
			if (wait.down) return { ...wait, down: false, graceFrom: now };
			break;
		case 'unknown':
			return wait;
	}
	return !wait.down && now - wait.graceFrom >= NOT_DOWN_GRACE_MS ? { end: 'not-down' } : wait;
}

/** When `stepWait` may end the wait with no new signal (ms since the epoch). */
export function waitDeadline(wait: RestartWait): number {
	return Math.min(
		wait.since + MAX_WAIT_MS,
		wait.down ? Infinity : wait.graceFrom + NOT_DOWN_GRACE_MS
	);
}

/** What the NAS's power jobs say: one under way, none, or the NAS couldn't be asked. */
export type JobsVerdict = 'going-down' | 'not-down' | 'unknown';

/**
 * Reads the answer of the `core.get_jobs` lookup (the server fixes the query: the power jobs of
 * this boot, with `method` and `state`). A restart or shutdown job waiting, running or done
 * means the NAS is going down; so does an update still installing (it restarts once done).
 */
export function jobsVerdict(rows: unknown): JobsVerdict {
	if (!Array.isArray(rows)) return 'unknown';
	const live = ['WAITING', 'RUNNING'];
	const going = rows.some((row: unknown) => {
		if (typeof row !== 'object' || row === null) return false;
		const { method, state } = row as Record<string, unknown>;
		if (typeof state !== 'string') return false;
		if (method === 'system.reboot' || method === 'system.shutdown') {
			return live.includes(state) || state === 'SUCCESS';
		}
		return method === 'update.run' && live.includes(state);
	});
	return going ? 'going-down' : 'not-down';
}

/** Asks truelite whether the NAS answers, and its boot id. Never throws. */
export async function probeNas(fetchFn: typeof fetch = fetch): Promise<NasProbe> {
	try {
		const res = await fetchFn('/api/nas', { cache: 'no-store', credentials: 'same-origin' });
		if (!res.ok) return { reach: 'unreachable', boot: null };
		const body = (await res.json()) as { nas?: unknown; boot?: unknown };
		const reach =
			body.nas === 'up' || body.nas === 'down' || body.nas === 'cert_mismatch'
				? body.nas
				: 'unreachable';
		const boot = reach === 'up' && typeof body.boot === 'string' && body.boot ? body.boot : null;
		return { reach, boot };
	} catch {
		return { reach: 'unreachable', boot: null };
	}
}

/** The login page, waiting for the NAS, then back to `next`. */
export function restartLoginUrl(next: string): string {
	return `/login?restarting=1&next=${encodeURIComponent(next)}`;
}

export const CERT_CHANGED =
	"The NAS now uses another security certificate than the one truelite trusts. An admin must update truelite's TRUELITE_NAS_FINGERPRINT setting.";
