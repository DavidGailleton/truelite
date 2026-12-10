import { describe, expect, it } from 'vitest';
import {
	appsWithUpdates,
	batchSummary,
	catalogNote,
	checkError,
	isTruelite,
	parseCheck,
	searchSummary,
	selfAppId,
	selfQuery,
	uncheckedImages,
	updatePlan,
	type AppImages
} from './app-updates';
import { withImageUpdate, type App } from './apps';

const app = (id: string, over: Partial<App> = {}): App => ({
	id,
	name: id,
	state: 'running',
	update: null,
	custom: false,
	version: '1.0',
	...over
});

const RESULT = {
	apps: [
		{
			app: 'web',
			update: true,
			images: [
				{ service: 'app', image: 'nginx:1', status: 'update' },
				{
					service: 'db',
					image: '${DB}',
					status: 'skipped',
					reason: 'the image name uses a variable'
				},
				{ service: 'cache', image: 'redis:7', status: 'not_pulled' },
				{ service: 'odd', image: 'x', status: 'exploded' },
				{ service: 'old', image: 'y:1', status: 'failed' }
			]
		},
		{ app: 'broken', update: false, error: "couldn't read its compose file", images: [] },
		{ app: 'quiet', update: false, images: [{ service: 's', image: 'z:1', status: 'current' }] },
		{ app: '', update: true, images: [] },
		'nonsense'
	]
};

describe('image check results', () => {
	it('are parsed, dropping what is unreadable', () => {
		const parsed = parseCheck(RESULT)!;
		expect(parsed.map((a) => a.app)).toEqual(['web', 'broken', 'quiet']);
		expect(parsed[0].images.map((i) => i.status)).toEqual([
			'update',
			'skipped',
			'not_pulled',
			'failed'
		]);
		expect(parsed[0].images[1].reason).toBe('the image name uses a variable');
		expect(parsed[0].images[0].reason).toBeNull();
		expect(parsed[1].error).toBe("couldn't read its compose file");
		expect(appsWithUpdates(parsed)).toEqual(['web']);
		expect(parseCheck(null)).toBeNull();
		expect(parseCheck({ apps: 'x' })).toBeNull();
		expect(parseCheck({ apps: [] })).toEqual([]);
	});

	it("say what couldn't be checked, in plain words", () => {
		const unchecked = uncheckedImages(parseCheck(RESULT)!);
		expect(unchecked).toEqual([
			{ app: 'web', image: '${DB}', reason: 'the image name uses a variable' },
			{ app: 'web', image: 'redis:7', reason: 'not downloaded on the NAS (is the app stopped?)' },
			{ app: 'web', image: 'y:1', reason: "couldn't check" },
			{ app: 'broken', image: null, reason: "couldn't read its compose file" }
		]);
	});

	it('show an update only on custom apps the NAS reports up to date', () => {
		const found = new Set(['web', 'cat', 'pinned']);
		expect(withImageUpdate(app('web', { custom: true }), found).update).toBe('images');
		// A catalog app: its updates come from the catalog, never from truelite's check.
		expect(withImageUpdate(app('cat'), found).update).toBeNull();
		// The NAS's own flag wins.
		const own = app('pinned', { custom: true, update: 'version' });
		expect(withImageUpdate(own, found)).toBe(own);
		const other = app('other', { custom: true });
		expect(withImageUpdate(other, found)).toBe(other);
	});
});

describe('search messages', () => {
	it('sum up the list after a search', () => {
		const at = new Date(2026, 11, 9, 14, 5);
		expect(searchSummary(at, 0, true)).toMatch(/^Searched at .*05.*: all apps are up to date\.$/);
		expect(searchSummary(at, 1, true)).toMatch(/1 app has an update\.$/);
		expect(searchSummary(at, 3, false)).toMatch(/3 apps have an update\.$/);
	});

	it('never say all is up to date after a partial search', () => {
		const at = new Date(2026, 11, 9, 14, 5);
		const line = searchSummary(at, 0, false);
		expect(line).not.toContain('up to date');
		expect(line).toMatch(/no update found, but part of the search didn't run\.$/);
	});

	it('explain the catalog only when it was not refreshed', () => {
		expect(catalogNote('synced')).toBeNull();
		expect(catalogNote(null)).toBeNull();
		expect(catalogNote('no-role')).toContain('CATALOG_WRITE');
		expect(catalogNote('failed')).toContain("couldn't sync");
	});

	it('explain a failed check', () => {
		expect(checkError({ code: 'nas', message: 'x', errname: 'EACCES' })).toContain('APPS_READ');
		expect(checkError({ code: 'reconnecting', message: 'x' })).toContain('connection dropped');
		expect(checkError({ code: 'logged_out', message: 'x', sent: true })).toContain(
			'connection dropped'
		);
		expect(checkError({ code: 'check_running', message: 'x' })).toContain('already running');
		expect(checkError({ code: 'busy', message: 'x' })).toContain('NAS is busy');
		expect(checkError({ code: 'timeout', message: 'x' })).toContain('too long');
		expect(checkError({ code: 'nas', message: 'Boom.' })).toBe(
			"Couldn't check the custom apps' images: Boom."
		);
	});
});

describe('update all', () => {
	const truelite: AppImages = {
		app: 'ui',
		update: true,
		error: null,
		images: [
			{
				service: 'truelite',
				image: 'ghcr.io/davidgailleton/truelite:latest',
				status: 'update',
				reason: null
			}
		]
	};

	it('updates running and crashed apps by name, truelite last, and skips stopped ones', () => {
		const apps = [
			app('ui', { update: 'images', custom: true }),
			app('zed', { update: 'version' }),
			app('alpha', { update: 'images', state: 'crashed' }),
			app('sleepy', { update: 'version', state: 'stopped' }),
			app('moving', { update: 'version', state: 'deploying' }),
			app('fine')
		];
		const plan = updatePlan(apps, [truelite]);
		expect(plan.apps.map((a) => a.id)).toEqual(['alpha', 'zed', 'ui']);
		expect(plan.skipped.map((a) => a.id)).toEqual(['sleepy']);
		// Without a search, only the name tells.
		const named = updatePlan([
			app('truelite', { update: 'images' }),
			app('b', { update: 'version' })
		]);
		expect(named.apps.map((a) => a.id)).toEqual(['b', 'truelite']);
		expect(updatePlan([app('fine')])).toEqual({ apps: [], skipped: [] });
	});

	it('knows truelite by its image name only', () => {
		const withImage = (image: string): AppImages[] => [
			{ ...truelite, images: [{ ...truelite.images[0], image }] }
		];
		const ui = app('ui');
		expect(isTruelite(ui, withImage('truelite'))).toBe(true);
		expect(isTruelite(ui, withImage('ghcr.io/x/truelite@sha256:ab'))).toBe(true);
		expect(isTruelite(ui, withImage('ghcr.io/x/truelite-extra:1'))).toBe(false);
		expect(isTruelite(ui, withImage('ghcr.io/truelite/other:1'))).toBe(false);
		expect(isTruelite(ui, [])).toBe(false);
	});

	it('puts the app truelite runs in last without a search', () => {
		const apps = [
			app('nas-ui', { update: 'images', custom: true }),
			app('plex', { update: 'version' }),
			app('immich', { update: 'version' })
		];
		expect(updatePlan(apps).apps.map((a) => a.id)).toEqual(['immich', 'nas-ui', 'plex']);
		expect(updatePlan(apps, [], 'nas-ui').apps.map((a) => a.id)).toEqual([
			'immich',
			'plex',
			'nas-ui'
		]);
		expect(isTruelite(app('nas-ui'), [], 'nas-ui')).toBe(true);
		expect(isTruelite(app('plex'), [], 'nas-ui')).toBe(false);
	});

	it('finds the app truelite runs in by its container, else by its image', () => {
		expect(selfQuery(['a', 'b'])).toEqual([
			[['id', 'in', ['a', 'b']]],
			{ select: ['id', 'active_workloads.container_details'] }
		]);
		const full = '4f1c2b3a4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8';
		const entry = (id: string, containers: Record<string, unknown>[]) => ({
			id,
			active_workloads: { container_details: containers }
		});
		const answer = [
			entry('plex', [{ id: 'aaaa1111bbbb', image: 'plexinc/pms-docker:latest' }]),
			entry('other-ui', [{ id: 'cccc', image: 'ghcr.io/x/truelite:1' }]),
			entry('nas-ui', [{ id: full, image: 'myreg.local/ui:1' }])
		];
		// The short id (hostname) and the full one both match; the container wins over the image.
		expect(selfAppId(answer, '4f1c2b3a4d5e')).toBe('nas-ui');
		expect(selfAppId(answer, full)).toBe('nas-ui');
		// No container id from the server, or none matches: a truelite image tells.
		expect(selfAppId(answer, undefined)).toBe('other-ui');
		expect(selfAppId(answer, 'ffffffffffff')).toBe('other-ui');
		expect(selfAppId([answer[0]], 'ffffffffffff')).toBeNull();
		// Unreadable answers and entries.
		expect(selfAppId(null, full)).toBeNull();
		expect(selfAppId([null, { id: 3 }, { id: 'x', active_workloads: 'no' }], full)).toBeNull();
	});

	it('sums up how a batch ended', () => {
		expect(batchSummary('done', 3, [])).toBe('3 apps updated.');
		expect(batchSummary('done', 1, ['plex', 'sonarr'])).toBe(
			'1 app updated; failed: plex, sonarr.'
		);
		expect(batchSummary('stopped', 2, [])).toBe('2 apps updated; stopped before the rest.');
		expect(batchSummary('done', 0, [])).toBe('Nothing was updated.');
		expect(batchSummary('dropped', 1, [])).toContain('connection dropped');
		// truelite's restart ends every session: the page comes back to the login.
		expect(batchSummary('dropped', 1, [])).toContain('log in again');
	});
});
