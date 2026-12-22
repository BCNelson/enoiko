<script lang="ts">
	/**
	 * One plugin's limits, in its admin dialog: what runs use, where that
	 * comes from (the admin's override, the author's recommendation, or the
	 * instance default) and the instance ceiling.
	 *
	 * docs/plan/plugin-actions-and-permissions.md § Limits. A capped limit
	 * shows what was asked for beside what runs, and names the setting that
	 * raises the ceiling: the ceiling is not what the plugin needs.
	 */
	import { t } from '$lib/i18n/index.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import { errorMessage } from '$lib/utils/errors';
	import {
		formatLimit,
		limitSource,
		parseLimitInput,
		requestedLimit
	} from '$lib/utils/pluginLimits';
	import {
		setPluginLimits,
		type PluginInfo,
		type PluginLimit,
		type PluginLimitKey
	} from '$lib/api/endpoints/admin';

	interface Props {
		plugin: PluginInfo;
		onchange: (info: PluginInfo) => void;
	}
	let { plugin, onchange }: Props = $props();

	let busy = $state(false);
	let error = $state<string | null>(null);
	/** Edited, unsaved override fields, by key. */
	let drafts = $state<Partial<Record<PluginLimitKey, string>>>({});

	const limits = $derived(plugin.limits ?? []);

	function label(key: PluginLimitKey): string {
		switch (key) {
			case 'memory_pages':
				return t('admin.plugin_limits.memory_pages', 'Memory');
			case 'run_fuel':
				return t('admin.plugin_limits.run_fuel', 'Fuel per run');
			case 'run_timeout_ms':
				return t('admin.plugin_limits.run_timeout_ms', 'Run time');
			case 'action_timeout_ms':
				return t('admin.plugin_limits.action_timeout_ms', 'Action time');
			case 'fuel_refill_per_s':
				return t('admin.plugin_limits.fuel_refill_per_s', 'Fuel refill');
			case 'fuel_capacity':
				return t('admin.plugin_limits.fuel_capacity', 'Fuel reserve');
			case 'max_concurrent':
				return t('admin.plugin_limits.max_concurrent', 'Runs at once');
			case 'max_inflight':
				return t('admin.plugin_limits.max_inflight', 'Calls in flight');
		}
	}

	function sourceLabel(l: PluginLimit): string {
		switch (limitSource(l)) {
			case 'override':
				return t('admin.plugin_limits.from_override', 'your override');
			case 'recommended':
				return t('admin.plugin_limits.from_recommended', 'author’s recommendation');
			default:
				return t('admin.plugin_limits.from_default', 'instance default');
		}
	}

	function draftOf(l: PluginLimit): string {
		return drafts[l.key] ?? (l.override != null ? String(l.override) : '');
	}

	const parsed = $derived(
		Object.fromEntries(
			Object.entries(drafts).map(([k, v]) => [k, parseLimitInput(v ?? '')])
		) as Partial<Record<PluginLimitKey, number | null | 'invalid'>>
	);
	const anyInvalid = $derived(Object.values(parsed).some((v) => v === 'invalid'));
	const dirty = $derived(Object.keys(drafts).length > 0);

	async function save(changes: Partial<Record<PluginLimitKey, number | null>>) {
		busy = true;
		error = null;
		try {
			onchange(await setPluginLimits(plugin.id, changes));
			drafts = {};
		} catch (e) {
			error = errorMessage(e);
		} finally {
			busy = false;
		}
	}

	function saveDrafts() {
		const changes: Partial<Record<PluginLimitKey, number | null>> = {};
		for (const [k, v] of Object.entries(parsed)) {
			if (v !== 'invalid' && v !== undefined) changes[k as PluginLimitKey] = v;
		}
		void save(changes);
	}
</script>

<section class="plugin-limits" data-testid="plugin-limits-panel">
	<h3>{t('admin.plugin_limits.title', 'Limits')}</h3>
	{#if error}<p class="plugin-limits__error" role="alert">{error}</p>{/if}

	<ul class="plugin-limits__list">
		{#each limits as l (l.key)}
			<li class="plugin-limits__row" data-testid="plugin-limit-{l.key}">
				<div class="plugin-limits__what">
					<strong>{label(l.key)}</strong>
					<span class="plugin-limits__value" data-testid="plugin-limit-effective-{l.key}">
						{formatLimit(l.key, l.effective)}
					</span>
					<span class="muted">· {sourceLabel(l)}</span>
					{#if l.capped}
						<p class="plugin-limits__warn" data-testid="plugin-limit-capped-{l.key}">
							<Icon name="exclamation-triangle" />
							{t(
								'admin.plugin_limits.capped',
								{
									asked: formatLimit(l.key, requestedLimit(l)),
									ceiling: formatLimit(l.key, l.ceiling),
									setting: l.ceiling_setting
								},
								`Asked for ${formatLimit(l.key, requestedLimit(l))}, but the instance maximum is ${formatLimit(l.key, l.ceiling)}. Runs get less than the plugin needs; raise ${l.ceiling_setting} to fix it.`
							)}
						</p>
					{/if}
					{#if l.below_recommendation && l.recommended != null}
						<p class="plugin-limits__note" data-testid="plugin-limit-below-{l.key}">
							{t(
								'admin.plugin_limits.below',
								{ recommended: formatLimit(l.key, l.recommended) },
								`Below the author’s recommendation of ${formatLimit(l.key, l.recommended)}.`
							)}
						</p>
					{/if}
					<span class="plugin-limits__meta muted">
						{t('admin.plugin_limits.default', 'Default')}
						{formatLimit(l.key, l.default)}
						{#if l.recommended != null}
							· {t('admin.plugin_limits.recommended', 'Recommended')}
							{formatLimit(l.key, l.recommended)}
						{/if}
						· {t('admin.plugin_limits.ceiling', 'Maximum')}
						{formatLimit(l.key, l.ceiling)}
					</span>
				</div>
				<div class="plugin-limits__edit">
					<input
						type="text"
						inputmode="numeric"
						aria-label={t(
							'admin.plugin_limits.override_for',
							{ name: label(l.key) },
							`Override for ${label(l.key)}`
						)}
						placeholder={t('admin.plugin_limits.no_override', 'no override')}
						class:plugin-limits__input--invalid={parsed[l.key] === 'invalid'}
						data-testid="plugin-limit-input-{l.key}"
						value={draftOf(l)}
						disabled={busy}
						oninput={(e) => (drafts = { ...drafts, [l.key]: e.currentTarget.value })}
					/>
					{#if l.override != null}
						<button
							class="btn btn-secondary btn-sm"
							data-testid="plugin-limit-reset-{l.key}"
							disabled={busy}
							onclick={() => save({ [l.key]: null })}
						>
							{t('admin.plugin_limits.reset', 'Reset')}
						</button>
					{/if}
				</div>
			</li>
		{/each}
	</ul>

	<div class="plugin-limits__actions">
		<button
			class="btn btn-primary"
			data-testid="plugin-limits-save"
			disabled={busy || !dirty || anyInvalid}
			onclick={saveDrafts}
		>
			{t('admin.plugin_limits.save', 'Save limits')}
		</button>
		{#if anyInvalid}
			<span class="plugin-limits__error">
				{t('admin.plugin_limits.invalid', 'A limit is a whole number of at least 1, or empty.')}
			</span>
		{/if}
	</div>
</section>

<style>
	.plugin-limits {
		display: grid;
		gap: 0.75rem;
		margin-block: 1rem;
	}

	.plugin-limits__error {
		color: var(--color-error-text);
	}

	.plugin-limits__list {
		display: grid;
		gap: 0.75rem;
		margin: 0;
		padding: 0;
		list-style: none;
	}

	.plugin-limits__row {
		display: grid;
		gap: 0.5rem;
		container-type: inline-size;
	}

	@container (min-width: 40rem) {
		.plugin-limits__row {
			grid-template-columns: 1fr auto;
			align-items: start;
		}
	}

	.plugin-limits__value {
		margin-inline-start: 0.375rem;
		font-variant-numeric: tabular-nums;
	}

	.plugin-limits__meta {
		display: block;
		font-size: var(--text-sm);
	}

	.plugin-limits__warn {
		display: flex;
		gap: 0.375rem;
		margin: 0.25rem 0;
		padding: 0.375rem 0.5rem;
		border: 1px solid var(--color-warning-border);
		background: var(--color-warning-bg);
		color: var(--color-warning-text);
		border-radius: 0.375rem;
	}

	.plugin-limits__note {
		margin: 0.25rem 0;
		font-size: var(--text-sm);
		color: var(--color-text-secondary);
	}

	.plugin-limits__edit {
		display: flex;
		gap: 0.375rem;
		align-items: center;
	}

	.plugin-limits__edit input {
		width: 10rem;
	}

	.plugin-limits__input--invalid {
		border-color: var(--color-error-text);
	}

	.plugin-limits__actions {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem;
		align-items: center;
	}
</style>
