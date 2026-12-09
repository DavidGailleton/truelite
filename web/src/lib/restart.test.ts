import { describe, expect, it } from 'vitest';
import {
	MAX_WAIT_MS,
	NOT_DOWN_GRACE_MS,
	backText,
	elapsedText,
	jobsVerdict,
	notDownText,
	parseWait,
	pollDelay,
	probeNas,
	reachSignal,
	restartLoginUrl,
	restartText,
	restartTitle,
	serializeWait,
	statusSignal,
	stepWait,
	waitDeadline,
	type RestartWait
} from './restart';

const NOW = 1_800_000_000_000;
const MIN = 60_000;

describe('restart wording', () => {
	it('names the NAS when known', () => {
		const wait = { since: NOW, guess: false, down: false, boot: null, graceFrom: NOW };
		expect(restartTitle({ ...wait, kind: 'reboot', host: 'nas' })).toBe('Restarting nas…');
		expect(restartTitle({ ...wait, kind: 'reboot', host: null })).toBe('Restarting the NAS…');
		expect(restartTitle({ ...wait, kind: 'shutdown', host: 'nas' })).toBe('Shutting down nas');
		expect(backText('nas')).toBe('nas is back. Log in again.');
		expect(backText(null)).toBe('The NAS is back. Log in again.');
		expect(notDownText('nas')).toBe("nas didn't restart or shut down: it's still running.");
	});

	it('says a shut-down NAS needs someone to power it on', () => {
		expect(restartText('shutdown')).toContain('powers it on');
		expect(restartText('reboot')).toContain('few minutes');
	});

	it('counts whole minutes', () => {
		expect(elapsedText(0)).toBe('less than a minute');
		expect(elapsedText(59_999)).toBe('less than a minute');
		expect(elapsedText(MIN)).toBe('1 min');
		expect(elapsedText(12.5 * MIN)).toBe('12 min');
		expect(elapsedText(-5)).toBe('less than a minute');
	});
});

describe('poll delay', () => {
	it('asks often during a restart, rarely after a shutdown or a very long restart', () => {
		expect(pollDelay('reboot', 0)).toBe(3000);
		expect(pollDelay('reboot', 14 * MIN)).toBe(3000);
		expect(pollDelay('reboot', 15 * MIN)).toBe(15000);
		expect(pollDelay('shutdown', 0)).toBe(15000);
	});
});

describe('stored wait', () => {
	const wait: RestartWait = {
		kind: 'reboot',
		host: 'nas',
		since: NOW - MIN,
		guess: false,
		down: false,
		boot: 'b1',
		graceFrom: NOW - MIN
	};

	it('round-trips', () => {
		expect(parseWait(serializeWait(wait), NOW)).toEqual(wait);
		expect(parseWait(serializeWait({ ...wait, host: null }), NOW)).toEqual({ ...wait, host: null });
		const guessed = { ...wait, guess: true, down: true, boot: null, graceFrom: NOW };
		expect(parseWait(serializeWait(guessed), NOW)).toEqual(guessed);
	});

	it('loads entries from before a field existed with its default', () => {
		const old = JSON.stringify({ kind: 'shutdown', host: null, since: NOW - MIN });
		expect(parseWait(old, NOW)).toEqual({
			kind: 'shutdown',
			host: null,
			since: NOW - MIN,
			guess: false,
			down: false,
			boot: null,
			graceFrom: NOW - MIN
		});
		const odd = JSON.stringify({ ...wait, guess: 'yes', down: 1, boot: 7, graceFrom: 'x' });
		expect(parseWait(odd, NOW)).toEqual({ ...wait, boot: null });
		const early = JSON.stringify({ ...wait, graceFrom: NOW - 2 * MIN });
		expect(parseWait(early, NOW)).toEqual(wait);
	});

	it('drops missing, malformed, old and future waits', () => {
		expect(parseWait(null, NOW)).toBeNull();
		expect(parseWait('', NOW)).toBeNull();
		expect(parseWait('{', NOW)).toBeNull();
		expect(parseWait('42', NOW)).toBeNull();
		expect(parseWait(JSON.stringify({ ...wait, kind: 'halt' }), NOW)).toBeNull();
		expect(parseWait(JSON.stringify({ ...wait, host: 3 }), NOW)).toBeNull();
		expect(parseWait(JSON.stringify({ ...wait, since: 'x' }), NOW)).toBeNull();
		expect(parseWait(serializeWait({ ...wait, since: NOW - MAX_WAIT_MS - 1 }), NOW)).toBeNull();
		expect(parseWait(serializeWait({ ...wait, since: NOW + 2 * MIN }), NOW)).toBeNull();
	});
});

describe('wait signals', () => {
	it('reads only the NAS link from the connection status, a live session as the same boot', () => {
		expect(statusSignal('nas-reconnecting')).toBe('down');
		expect(statusSignal('up')).toBe('up-same');
		expect(statusSignal('offline')).toBe('unknown');
		expect(statusSignal('connecting')).toBe('unknown');
		expect(statusSignal('logged-out')).toBe('unknown');
	});

	it('compares boot ids, and reads a changed certificate as the NAS answering', () => {
		const wait: RestartWait = {
			kind: 'reboot',
			host: null,
			since: NOW,
			guess: false,
			down: false,
			boot: 'b1',
			graceFrom: NOW
		};
		const noBoot = { ...wait, boot: null };
		expect(reachSignal({ reach: 'up', boot: 'b1' }, wait)).toBe('up-same');
		expect(reachSignal({ reach: 'up', boot: 'b2' }, wait)).toBe('up-new');
		expect(reachSignal({ reach: 'up', boot: null }, wait)).toBe('up');
		expect(reachSignal({ reach: 'up', boot: 'b2' }, noBoot)).toBe('up');
		expect(reachSignal({ reach: 'cert_mismatch', boot: null }, wait)).toBe('up');
		expect(reachSignal({ reach: 'down', boot: null }, wait)).toBe('down');
		expect(reachSignal({ reach: 'unreachable', boot: null }, wait)).toBe('unknown');
		expect(reachSignal(null, wait)).toBe('unknown');
	});
});

describe('stepWait', () => {
	const sure: RestartWait = {
		kind: 'reboot',
		host: 'nas',
		since: NOW,
		guess: false,
		down: false,
		boot: 'b1',
		graceFrom: NOW
	};
	const guess: RestartWait = { ...sure, guess: true };
	const down: RestartWait = { ...sure, down: true };
	const GRACE = NOT_DOWN_GRACE_MS;

	it.each([
		['sure, same boot right away', sure, 'up-same', NOW + MIN, sure],
		['sure, same boot within the grace', sure, 'up-same', NOW + GRACE - 1, sure],
		['sure, same boot after the grace', sure, 'up-same', NOW + GRACE, { end: 'not-down' }],
		['sure, no boot after the grace', sure, 'up', NOW + GRACE, { end: 'not-down' }],
		['sure, unknown after the grace', sure, 'unknown', NOW + GRACE, sure],
		['sure, new boot, never seen down', sure, 'up-new', NOW + MIN, { end: 'back' }],
		['sure, seen down', sure, 'down', NOW + MIN, down],
		['down, still down', down, 'down', NOW + MIN, down],
		['down, back up, no boot to compare', down, 'up', NOW + MIN, { end: 'back' }],
		['down, back on a new boot', down, 'up-new', NOW + MIN, { end: 'back' }],
		[
			'down, back on the same boot',
			down,
			'up-same',
			NOW + 2 * MIN,
			{ ...sure, graceFrom: NOW + 2 * MIN }
		],
		['down, unknown', down, 'unknown', NOW + GRACE, down],
		['guess, same boot within the grace', guess, 'up-same', NOW + MIN, guess],
		['guess, same boot after the grace', guess, 'up-same', NOW + GRACE, { end: 'not-down' }],
		['guess, new boot', guess, 'up-new', NOW + MIN, { end: 'back' }],
		['guess, seen down', guess, 'down', NOW + MIN, { ...guess, down: true }],
		[
			'grace from when it was last known going down',
			{ ...sure, graceFrom: NOW + 10 * MIN },
			'up-same',
			NOW + GRACE,
			{ ...sure, graceFrom: NOW + 10 * MIN }
		],
		['too old', down, 'down', NOW + MAX_WAIT_MS, { end: 'expired' }],
		['too old, unknown', sure, 'unknown', NOW + MAX_WAIT_MS + 1, { end: 'expired' }]
	] as const)('%s', (_, wait, signal, now, expected) => {
		expect(stepWait(wait, signal, now)).toEqual(expected);
	});

	it('keeps the same object when nothing changes', () => {
		expect(stepWait(down, 'down', NOW + MIN)).toBe(down);
		expect(stepWait(sure, 'up-same', NOW + MIN)).toBe(sure);
	});

	it('gives the time to look again', () => {
		expect(waitDeadline(guess)).toBe(NOW + GRACE);
		expect(waitDeadline({ ...sure, graceFrom: NOW + 5 * MIN })).toBe(NOW + 5 * MIN + GRACE);
		expect(waitDeadline({ ...sure, graceFrom: NOW + 50 * MIN })).toBe(NOW + MAX_WAIT_MS);
		expect(waitDeadline(down)).toBe(NOW + MAX_WAIT_MS);
	});
});

describe('jobsVerdict', () => {
	it.each([
		['a restart running', [{ method: 'system.reboot', state: 'RUNNING' }], 'going-down'],
		['a shutdown waiting', [{ method: 'system.shutdown', state: 'WAITING' }], 'going-down'],
		['a restart done on this boot', [{ method: 'system.reboot', state: 'SUCCESS' }], 'going-down'],
		['an update installing', [{ method: 'update.run', state: 'RUNNING' }], 'going-down'],
		['an update done', [{ method: 'update.run', state: 'SUCCESS' }], 'not-down'],
		['a failed restart', [{ method: 'system.reboot', state: 'FAILED' }], 'not-down'],
		['an aborted shutdown', [{ method: 'system.shutdown', state: 'ABORTED' }], 'not-down'],
		['no job', [], 'not-down'],
		['odd rows', [null, 3, { method: 'system.reboot' }], 'not-down'],
		['not a list', { method: 'system.reboot', state: 'RUNNING' }, 'unknown']
	] as const)('%s', (_, rows, expected) => {
		expect(jobsVerdict(rows)).toBe(expected);
	});
});

describe('probeNas', () => {
	const answer = (status: number, body: unknown) =>
		(() => Promise.resolve(new Response(JSON.stringify(body), { status }))) as typeof fetch;
	const unreachable = { reach: 'unreachable', boot: null };

	it('passes on what the server says, with the boot id when up', async () => {
		expect(await probeNas(answer(200, { nas: 'up', boot: 'b1' }))).toEqual({
			reach: 'up',
			boot: 'b1'
		});
		expect(await probeNas(answer(200, { nas: 'up' }))).toEqual({ reach: 'up', boot: null });
		expect(await probeNas(answer(200, { nas: 'up', boot: 4 }))).toEqual({
			reach: 'up',
			boot: null
		});
		expect(await probeNas(answer(200, { nas: 'down', boot: 'b1' }))).toEqual({
			reach: 'down',
			boot: null
		});
		expect(await probeNas(answer(200, { nas: 'cert_mismatch' }))).toEqual({
			reach: 'cert_mismatch',
			boot: null
		});
	});

	it('is unreachable on an error, a strange answer or no answer', async () => {
		expect(await probeNas(answer(503, { error: 'no NAS is configured' }))).toEqual(unreachable);
		expect(await probeNas(answer(200, { nas: 'maybe' }))).toEqual(unreachable);
		expect(
			await probeNas((() => Promise.reject(new TypeError('offline'))) as typeof fetch)
		).toEqual(unreachable);
	});
});

it('sends the login page back to where the user was', () => {
	expect(restartLoginUrl('/system?x=1#power')).toBe(
		'/login?restarting=1&next=%2Fsystem%3Fx%3D1%23power'
	);
});
