<script lang="ts">
	// The apps page's header buttons (#59, #60, #62): Search updates (catalog sync + truelite's
	// check of the custom apps' images; reads only, so no dialog) and Update all, the page's
	// primary action, confirmed in a dialog that lists the apps. Their progress and results show
	// under the header (AppUpdateStatus.svelte); both are kept for the visit
	// (app-updates.svelte.ts).
	import { isTruelite, updatePlan } from '#lib/app-updates.js';
	import { batch, findSelfApp, search, searchUpdates, updateAll } from '#lib/app-updates.svelte.js';
	import type { App } from '#lib/apps.js';
	import ConfirmDialog from './ConfirmDialog.svelte';
	import Icon from './Icon.svelte';

	let {
		list,
		canSearch,
		canUpdate,
		canSyncCatalog
	}: {
		/** The live app list; `null` until loaded. */
		list: App[] | null;
		/** The list is shown and the NAS link is up. */
		canSearch: boolean;
		/** Also the Apps write role (APPS_WRITE). */
		canUpdate: boolean;
		/** The Catalog write role (CATALOG_WRITE): Search updates also refreshes the catalog. */
		canSyncCatalog: boolean;
	} = $props();

	const plan = $derived(list ? updatePlan(list, search.results ?? []) : null);

	/**
	 * The apps the open dialog lists: frozen when it opened, so Update sends what was shown.
	 * `selfId` is the app truelite runs in, found as the dialog opens.
	 */
	let asked = $state.raw<{ apps: App[]; skipped: App[]; selfId: string | null } | null>(null);
	/** Asking the NAS which app is truelite, before the dialog opens. */
	let finding = $state(false);
	// The dialog no longer applies (link dropped, role gone, a batch started elsewhere): close it.
	$effect(() => {
		if (asked && (!canUpdate || batch.running)) asked = null;
	});
	const selfLast = $derived(
		asked?.apps.some((a) => isTruelite(a, search.results ?? [], asked?.selfId)) ?? false
	);

	/** Finds which app is truelite (it goes last: updating it restarts this server), then asks. */
	async function ask(): Promise<void> {
		if (!plan || finding) return;
		finding = true;
		const selfId = await findSelfApp(plan.apps.map((a) => a.id));
		finding = false;
		// The list, the role or the link may have changed meanwhile.
		if (!list || !canUpdate || batch.running) return;
		const fresh = updatePlan(list, search.results ?? [], selfId);
		if (fresh.apps.length > 0) asked = { ...fresh, selfId };
	}

	function confirm(): void {
		if (asked) void updateAll(asked.apps);
		asked = null;
	}
</script>

<div class="buttons">
	<button
		type="button"
		class="button-outline with-icon"
		disabled={!canSearch || search.running}
		onclick={() => void searchUpdates(canSyncCatalog)}
	>
		<Icon name="refresh-cw" size={16} />{search.running ? 'Searching…' : 'Search updates'}
	</button>
	{#if canUpdate && plan && plan.apps.length > 0}
		<button
			type="button"
			class="button-primary"
			disabled={batch.running || finding}
			onclick={() => void ask()}
		>
			<Icon name="circle-arrow-up" size={16} />Update all ({plan.apps.length})
		</button>
	{/if}
</div>

{#if asked}
	<ConfirmDialog
		title={`Update ${asked.apps.length} ${asked.apps.length === 1 ? 'app' : 'apps'}?`}
		text="One after the other: each app stops, downloads its update and starts again. This can take a while."
		confirm="Update all"
		onconfirm={confirm}
		oncancel={() => (asked = null)}
	>
		<ul class="list">
			{#each asked.apps as app (app.id)}
				<li>
					<span class="name">{app.name}</span>
					<span class="kind">{app.update === 'version' ? 'New version' : 'Newer images'}</span>
				</li>
			{/each}
		</ul>
		{#if selfLast}
			<p class="note">
				truelite updates itself last. This page loses its connection for a moment, then comes back.
			</p>
		{/if}
		{#if asked.skipped.length > 0}
			<p class="note">
				Not updated, because they are stopped: {asked.skipped.map((a) => a.name).join(', ')}. Start
				them to update them.
			</p>
		{/if}
	</ConfirmDialog>
{/if}

<style>
	p {
		margin: 0;
	}
	.buttons {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
	}
	.with-icon {
		display: inline-flex;
		align-items: center;
		gap: var(--space-2);
	}
	button:disabled {
		opacity: 0.5;
		cursor: not-allowed;
	}

	.list {
		display: grid;
		max-height: 14rem;
		margin: 0;
		padding: 0;
		overflow-y: auto;
		list-style: none;
		border-radius: var(--radius-md);
		background: var(--container-inset);
		font-size: var(--text-sm);
	}
	.list li {
		display: flex;
		justify-content: space-between;
		gap: var(--space-3);
		padding: var(--space-2) var(--space-3);
	}
	.list li + li {
		border-top: 1px solid var(--border-subdued);
	}
	.name {
		min-width: 0;
		font-weight: var(--weight-medium);
		overflow-wrap: anywhere;
	}
	.kind {
		flex: none;
		color: var(--text-secondary);
	}
	.note {
		color: var(--text-secondary);
		font-size: var(--text-sm);
	}
</style>
