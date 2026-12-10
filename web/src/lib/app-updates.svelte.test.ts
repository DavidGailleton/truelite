import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { NasError, type CallOptions } from './ws';

interface Pending {
	method: string;
	params: unknown[];
	options: CallOptions;
	resolve(v: unknown): void;
	reject(e: unknown): void;
}
const pending: Pending[] = [];

vi.mock('./nas.svelte', async (actual) => ({
	...(await actual<typeof import('./nas.svelte')>()),
	nas: () => ({
		call: (method: string, params: unknown[], options: CallOptions = {}) =>
			new Promise((resolve, reject) => pending.push({ method, params, options, resolve, reject }))
	})
}));

const { batch, findSelfApp, search, searchUpdates, stopBatch, updateAll } =
	await import('./app-updates.svelte');
const { session } = await import('./session.svelte');
const { apps, forgetImageUpdate, loadApps } = await import('./apps.svelte');
const { closeNas, connection } = await import('./nas.svelte');
const settle = () => new Promise((r) => setTimeout(r, 0));

/** The oldest pending call of `method`, taken off the list. */
function take(method: string): Pending {
	const at = pending.findIndex((p) => p.method === method);
	expect(at, `${method} pending`).toBeGreaterThanOrEqual(0);
	return pending.splice(at, 1)[0];
}

const raw = (id: string, over: Record<string, unknown> = {}) => ({
	id,
	name: id,
	state: 'RUNNING',
	upgrade_available: false,
	image_updates_available: false,
	custom_app: false,
	...over
});

async function loadList(list: unknown[]): Promise<void> {
	loadApps();
	take('app.query').resolve(list);
	await settle();
}

beforeEach(() => {
	pending.length = 0;
	connection.status = 'up';
});
afterEach(() => {
	closeNas();
});

describe('search updates', () => {
	it('syncs the catalog and checks images at once, then marks custom apps and reloads', async () => {
		await loadList([raw('web', { custom_app: true }), raw('plex')]);
		const done = searchUpdates(true);
		expect(search.running).toBe(true);
		const check = take('truelite.check_app_images');
		const sync = take('catalog.sync');
		expect(check.params).toEqual([]);
		expect(check.options.timeout).toBeNull();
		check.options.onProgress?.({ percent: 50, description: 'Checked 1 of 2 images' });
		expect(search.progress?.percent).toBe(50);
		sync.resolve(null);
		check.resolve({
			apps: [
				{ app: 'web', update: true, images: [{ service: 'a', image: 'nginx:1', status: 'update' }] }
			]
		});
		await done;
		expect(search.running).toBe(false);
		expect(search.catalog).toBe('synced');
		expect(search.at).toBeInstanceOf(Date);
		// The list is read again; the custom app now shows newer images.
		take('app.query').resolve([
			raw('web', { custom_app: true }),
			raw('plex', { upgrade_available: true })
		]);
		await settle();
		expect(apps.list?.map((a) => [a.id, a.update])).toEqual([
			['web', 'images'],
			['plex', 'version']
		]);
	});

	it('skips the catalog without the role and explains a failed check', async () => {
		const done = searchUpdates(false);
		expect(pending.map((p) => p.method)).toEqual(['truelite.check_app_images']);
		take('truelite.check_app_images').reject(new NasError({ code: 'nas', message: 'Boom.' }));
		await done;
		expect(search.catalog).toBe('no-role');
		expect(search.error).toBe("Couldn't check the custom apps' images: Boom.");
		// No list was loaded: none is read for nobody.
		expect(pending).toEqual([]);
	});

	it("keeps the previous search's finds when the next check fails", async () => {
		await loadList([raw('web', { custom_app: true })]);
		let done = searchUpdates(false);
		take('truelite.check_app_images').resolve({
			apps: [
				{ app: 'web', update: true, images: [{ service: 'a', image: 'x:1', status: 'update' }] }
			]
		});
		await done;
		take('app.query').resolve([raw('web', { custom_app: true })]);
		await settle();
		expect(apps.list?.[0].update).toBe('images');
		done = searchUpdates(false);
		take('truelite.check_app_images').reject(new NasError({ code: 'timeout', message: 'x' }));
		await done;
		take('app.query').resolve([raw('web', { custom_app: true })]);
		await settle();
		expect(search.results).toBeNull();
		expect(search.error).not.toBeNull();
		expect(apps.list?.[0].update).toBe('images');
	});

	it('does not mark again an app updated while the search ran', async () => {
		await loadList([raw('web', { custom_app: true }), raw('api', { custom_app: true })]);
		const done = searchUpdates(false);
		// The row's own Update ends during the search: web now runs its newest images.
		forgetImageUpdate('web');
		const found = (app: string) => ({
			app,
			update: true,
			images: [{ service: 'a', image: 'x:1', status: 'update' }]
		});
		take('truelite.check_app_images').resolve({ apps: [found('web'), found('api')] });
		await done;
		take('app.query').resolve([raw('web', { custom_app: true }), raw('api', { custom_app: true })]);
		await settle();
		expect(apps.list?.map((a) => [a.id, a.update])).toEqual([
			['web', null],
			['api', 'images']
		]);
	});

	it('reads a refused catalog sync as a missing role', async () => {
		const done = searchUpdates(true);
		take('catalog.sync').reject(new NasError({ code: 'nas', message: 'No.', errname: 'EACCES' }));
		take('truelite.check_app_images').resolve({ apps: [] });
		await done;
		expect(search.catalog).toBe('no-role');
		expect(search.error).toBeNull();
	});

	it('forgets everything on logout', async () => {
		const done = searchUpdates(false);
		closeNas();
		take('truelite.check_app_images').resolve({ apps: [{ app: 'web', update: true, images: [] }] });
		await done;
		expect(search.results).toBeNull();
		expect(search.running).toBe(false);
	});
});

describe('finding truelite', () => {
	it('asks the NAS for the containers of the planned apps only', async () => {
		session.user = {
			username: 'admin',
			roles: [],
			two_factor: false,
			link: 'up',
			container: '4f1c2b3a4d5e'
		};
		const found = findSelfApp(['nas-ui', 'plex']);
		const query = take('app.query');
		expect(query.params).toEqual([
			[['id', 'in', ['nas-ui', 'plex']]],
			{ select: ['id', 'active_workloads.container_details'] }
		]);
		query.resolve([
			{ id: 'plex', active_workloads: { container_details: [{ id: 'aaaa' }] } },
			{ id: 'nas-ui', active_workloads: { container_details: [{ id: '4f1c2b3a4d5e99' }] } }
		]);
		expect(await found).toBe('nas-ui');
		session.user = null;
	});

	it('gives up quietly when the NAS refuses, and asks nothing for no app', async () => {
		const found = findSelfApp(['plex']);
		take('app.query').reject(new NasError({ code: 'nas', message: 'No.', errname: 'EACCES' }));
		expect(await found).toBeNull();
		expect(await findSelfApp([])).toBeNull();
		expect(pending).toEqual([]);
	});
});

describe('update all', () => {
	it('updates one app at a time, each with its own job, and reloads after each', async () => {
		await loadList([
			raw('a', { upgrade_available: true }),
			raw('b', { image_updates_available: true })
		]);
		const plan = apps.list!;
		const done = updateAll(plan);
		await settle();
		expect(batch.running).toBe(true);
		expect(batch.current).toBe('a');
		// Only the first app's job is out.
		expect(pending.map((p) => p.method)).toEqual(['app.upgrade']);
		take('app.upgrade').resolve(null);
		await settle();
		take('app.query').resolve([raw('a'), raw('b', { image_updates_available: true })]);
		await settle();
		expect(batch.current).toBe('b');
		const pull = take('app.pull_images');
		expect(pull.params).toEqual(['b']);
		pull.resolve(null);
		await done;
		take('app.query');
		expect(batch).toMatchObject({ running: false, end: 'done', updated: 2, failed: [] });
	});

	it('names failures and stops when asked', async () => {
		await loadList([
			raw('a', { upgrade_available: true }),
			raw('b', { upgrade_available: true }),
			raw('c', { upgrade_available: true })
		]);
		const done = updateAll(apps.list!);
		await settle();
		take('app.upgrade').reject(new NasError({ code: 'nas', message: 'Pull failed.' }));
		await settle();
		stopBatch();
		expect(batch.stopping).toBe(true);
		take('app.upgrade').resolve(null);
		await done;
		expect(batch).toMatchObject({ end: 'stopped', updated: 1, failed: ['a'], done: 2 });
		expect(pending.filter((p) => p.method === 'app.upgrade')).toHaveLength(0);
	});

	it('stops when the link drops and passes over apps that no longer need it', async () => {
		await loadList([raw('a', { upgrade_available: true }), raw('b', { upgrade_available: true })]);
		const plan = apps.list!;
		// `a` was updated elsewhere meanwhile.
		await loadList([raw('a'), raw('b', { upgrade_available: true })]);
		const done = updateAll(plan);
		await settle();
		expect(batch.current).toBe('b');
		take('app.upgrade').reject(new NasError({ code: 'reconnecting', message: 'gone' }));
		await done;
		expect(batch).toMatchObject({ end: 'dropped', updated: 0, failed: [] });

		// An app whose own Update already runs is passed over, not counted as failed.
		connection.status = 'up';
		const { runAction } = await import('./app-actions.svelte');
		void runAction('b', 'update', { method: 'app.upgrade', params: ['b'] }, 'running');
		await updateAll(plan);
		expect(batch).toMatchObject({ end: 'done', updated: 0, failed: [], done: 2 });
		expect(pending.filter((p) => p.method === 'app.upgrade')).toHaveLength(1);
		take('app.upgrade').resolve(null);
		await settle();

		connection.status = 'nas-reconnecting';
		await updateAll(plan);
		expect(batch.end).toBe('dropped');
		expect(pending.filter((p) => p.method === 'app.upgrade')).toHaveLength(0);
	});
});
