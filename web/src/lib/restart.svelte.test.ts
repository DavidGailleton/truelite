import { afterEach, describe, expect, it } from 'vitest';
import {
	NOT_DOWN_GRACE_MS,
	RESTART_KEY,
	type JobsVerdict,
	type WaitEnd,
	type WaitSignal
} from './restart';
import {
	applyWaitSignal,
	beginRestartWait,
	endRestartWait,
	followWait,
	onRestartEnd,
	restart
} from './restart.svelte';

const ended: WaitEnd[] = [];
onRestartEnd((reason) => ended.push(reason));

const settle = () => new Promise((r) => setTimeout(r, 0));

afterEach(() => {
	endRestartWait();
	ended.length = 0;
});

describe('restart wait', () => {
	it('stores the NAS seen down, then ends once it is back', () => {
		beginRestartWait('reboot', 'nas', { boot: 'b1' });
		expect(applyWaitSignal('up-same')).toBeNull();
		expect(restart.wait).toMatchObject({ guess: false, down: false, boot: 'b1' });
		applyWaitSignal('down');
		expect(restart.wait).toMatchObject({ down: true });
		expect(JSON.parse(sessionStorage.getItem(RESTART_KEY) ?? '{}')).toMatchObject({ down: true });
		expect(applyWaitSignal('up')).toBe('back');
		expect(restart.wait).toBeNull();
		expect(sessionStorage.getItem(RESTART_KEY)).toBeNull();
		expect(ended).toEqual(['back']);
	});

	it('ends on a new boot even when never seen down', () => {
		beginRestartWait('reboot', 'nas', { guess: true, boot: 'b1' });
		expect(applyWaitSignal('up-new')).toBe('back');
	});

	it('does nothing without a wait', () => {
		expect(applyWaitSignal('up-new')).toBeNull();
		applyWaitSignal('down');
		expect(restart.wait).toBeNull();
		expect(ended).toEqual([]);
	});

	it('says the user stopped by default', () => {
		beginRestartWait('shutdown', null, { guess: true });
		endRestartWait();
		expect(ended).toEqual(['stopped']);
	});
});

describe('followWait with the NAS jobs', () => {
	/** Applies `signal` with a `confirm` answering `verdict`; returns the calls made. */
	function watch(signal: WaitSignal, verdict: JobsVerdict | Error) {
		const asked: number[] = [];
		const ends: WaitEnd[] = [];
		followWait(signal, {
			onend: (reason) => ends.push(reason),
			confirm: () => {
				asked.push(Date.now());
				return verdict instanceof Error ? Promise.reject(verdict) : Promise.resolve(verdict);
			}
		});
		return { asked, ends };
	}

	it('makes a guess sure when a restart job is under way', async () => {
		beginRestartWait('reboot', 'nas', { guess: true, boot: 'b1' });
		const { asked } = watch('up-same', 'going-down');
		await settle();
		expect(asked).toHaveLength(1);
		expect(restart.wait).toMatchObject({ guess: false, down: false });
	});

	it('ends a guess at once when no restart job exists', async () => {
		beginRestartWait('reboot', 'nas', { guess: true, boot: 'b1' });
		const { ends } = watch('up-same', 'not-down');
		await settle();
		expect(restart.wait).toBeNull();
		expect(ends).toEqual(['not-down']);
		expect(ended).toEqual(['not-down']);
	});

	it('keeps a guess when the jobs cannot be read', async () => {
		beginRestartWait('reboot', 'nas', { guess: true, boot: 'b1' });
		watch('up-same', new Error('offline'));
		await settle();
		expect(restart.wait).toMatchObject({ guess: true });
		expect(ended).toEqual([]);
	});

	it('never asks about a sure wait within the grace', async () => {
		beginRestartWait('reboot', 'nas', { boot: 'b1' });
		const { asked } = watch('up-same', 'not-down');
		await settle();
		expect(asked).toEqual([]);
		expect(restart.wait).not.toBeNull();
	});

	it('keeps a sure wait past the grace while a restart job is under way, ends it after', async () => {
		beginRestartWait('reboot', 'nas', { boot: 'b1' });
		// The grace ran out: the wait began longer ago than that.
		const old = { ...restart.wait!, since: Date.now() - NOT_DOWN_GRACE_MS - 1000 };
		restart.wait = { ...old, graceFrom: old.since };
		const going = watch('up-same', 'going-down');
		await settle();
		expect(going.asked).toHaveLength(1);
		expect(restart.wait!.graceFrom).toBeGreaterThan(old.since);

		restart.wait = { ...old, graceFrom: old.since };
		const unknown = watch('up-same', new Error('offline'));
		await settle();
		expect(restart.wait).toBeNull();
		expect(unknown.ends).toEqual(['not-down']);
	});
});
