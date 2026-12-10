<script lang="ts">
	// Under the apps page header: what Search updates and Update all are doing, then what they
	// found or did (app-updates.svelte.ts). Images the search couldn't check are listed in a
	// `<details>`, with the reason in plain words.
	import { batchSummary, catalogNote, searchSummary, uncheckedImages } from '#lib/app-updates.js';
	import { batch, search, stopBatch } from '#lib/app-updates.svelte.js';
	import ErrorBanner from './ErrorBanner.svelte';
	import JobProgress from './JobProgress.svelte';

	let {
		updates
	}: {
		/** Apps with an update in the live list, `null` until it loads. */
		updates: number | null;
	} = $props();

	const unchecked = $derived(search.results ? uncheckedImages(search.results) : []);
	const note = $derived(search.running ? null : catalogNote(search.catalog));
	// Images checked and catalog refreshed: only then does no update mean up to date.
	const complete = $derived(
		search.results !== null && search.error === null && search.catalog === 'synced'
	);
	const batchLine = $derived(
		batch.current
			? `Updating ${Math.min(batch.done + 1, batch.total)} of ${batch.total}: ${batch.current}…`
			: 'Updating…'
	);
</script>

{#if search.running || search.at || search.error || batch.running || batch.end}
	<div class="status">
		{#if batch.running}
			<div class="line">
				<JobProgress progress={null} label={batchLine} />
				<button
					type="button"
					class="button-outline small"
					disabled={batch.stopping}
					onclick={stopBatch}
				>
					{batch.stopping ? 'Stopping after this one…' : 'Stop after this one'}
				</button>
			</div>
		{:else if batch.end}
			<div class="line">
				<p role="status">{batchSummary(batch.end, batch.updated, batch.failed)}</p>
				<button
					type="button"
					class="dismiss"
					aria-label="Dismiss"
					onclick={() => (batch.end = null)}
				>
					×
				</button>
			</div>
		{/if}

		{#if search.running}
			<JobProgress
				progress={search.progress}
				label={search.progress ? 'Checking images…' : 'Searching for updates…'}
			/>
		{:else}
			{#if search.at && updates !== null}
				<p role="status">{searchSummary(search.at, updates, complete)}</p>
			{/if}
			{#if note}<p class="secondary">{note}</p>{/if}
			{#if search.error}
				<ErrorBanner message={search.error} ondismiss={() => (search.error = null)} />
			{/if}
			{#if unchecked.length > 0}
				<details>
					<summary>
						{unchecked.length}
						{unchecked.length === 1 ? 'image' : 'images'} of custom apps couldn't be checked
					</summary>
					<ul>
						{#each unchecked as u, i (i)}
							<li>
								<span class="app">{u.app}</span>
								{#if u.image}<span class="image">{u.image}</span>{/if}
								<span class="secondary">{u.reason}</span>
							</li>
						{/each}
					</ul>
				</details>
			{/if}
		{/if}
	</div>
{/if}

<style>
	p {
		margin: 0;
	}
	.status {
		display: grid;
		gap: var(--space-2);
		font-size: var(--text-sm);
	}
	.line {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: var(--space-2) var(--space-3);
	}
	.line > :global(.job),
	.line > p {
		flex: 1 1 12rem;
	}
	.small {
		height: 2rem;
	}
	@media (pointer: coarse) {
		.small {
			height: var(--touch);
		}
	}
	button:disabled {
		opacity: 0.5;
		cursor: not-allowed;
	}
	.dismiss {
		display: grid;
		flex: none;
		place-items: center;
		width: 2rem;
		height: 2rem;
		padding: 0;
		border: 0;
		border-radius: var(--radius-md);
		background: transparent;
		color: var(--text-secondary);
		font: inherit;
		font-size: var(--text-base);
		cursor: pointer;
	}
	.dismiss:hover {
		background: var(--surface-hover);
	}
	@media (pointer: coarse) {
		.dismiss {
			width: var(--touch);
			height: var(--touch);
		}
	}
	.secondary {
		color: var(--text-secondary);
	}
	details summary {
		min-height: 2rem;
		align-content: center;
		color: var(--text-secondary);
		cursor: pointer;
	}
	@media (pointer: coarse) {
		details summary {
			min-height: var(--touch);
		}
	}
	ul {
		display: grid;
		gap: var(--space-2);
		margin: var(--space-1) 0 0;
		padding: var(--space-2) var(--space-3);
		list-style: none;
		border-radius: var(--radius-md);
		background: var(--container-inset);
	}
	li {
		display: grid;
		gap: 0.125rem;
	}
	.app {
		font-weight: var(--weight-medium);
	}
	.image {
		font-family: var(--font-mono);
		font-size: var(--text-xs);
		overflow-wrap: anywhere;
	}
</style>
