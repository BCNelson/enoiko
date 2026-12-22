<script lang="ts">
	/**
	 * One plugin's settings, rendered from its manifest's `[settings]`
	 * schema. Plugins never supply markup: plugin HTML inside the admin
	 * pages would be an XSS hole (docs/plan/plugin-actions-and-permissions.md
	 * § Settings). Every value is checked again by the server against the
	 * schema; a `user` or `group` id is checked to exist.
	 */
	import { t } from '$lib/i18n/index.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import { errorMessage } from '$lib/utils/errors';
	import { parseSettingInput } from '$lib/utils/pluginLimits';
	import {
		setPluginSettings,
		type PluginInfo,
		type PluginSetting,
		type PluginSettingValue
	} from '$lib/api/endpoints/admin';

	interface Props {
		plugin: PluginInfo;
		onchange: (info: PluginInfo) => void;
	}
	let { plugin, onchange }: Props = $props();

	let busy = $state(false);
	let error = $state<string | null>(null);
	/** Edited, unsaved fields, by key, as the control holds them. */
	let drafts = $state<Record<string, string | boolean>>({});

	const fields = $derived(plugin.settings ?? []);

	function shown(s: PluginSetting): string | boolean {
		if (s.key in drafts) return drafts[s.key];
		if (s.type === 'boolean') return s.value === true;
		return s.is_set && s.value != null ? String(s.value) : '';
	}

	const parsed = $derived(
		Object.fromEntries(
			fields.filter((s) => s.key in drafts).map((s) => [s.key, parseSettingInput(s, drafts[s.key])])
		) as Record<string, PluginSettingValue | 'invalid'>
	);
	const anyInvalid = $derived(Object.values(parsed).some((v) => v === 'invalid'));
	const dirty = $derived(Object.keys(drafts).length > 0);

	function edit(key: string, v: string | boolean) {
		drafts = { ...drafts, [key]: v };
	}

	async function save(changes: Record<string, PluginSettingValue>) {
		busy = true;
		error = null;
		try {
			onchange(await setPluginSettings(plugin.id, changes));
			drafts = {};
		} catch (e) {
			error = errorMessage(e);
		} finally {
			busy = false;
		}
	}

	function saveDrafts() {
		const changes: Record<string, PluginSettingValue> = {};
		for (const [k, v] of Object.entries(parsed)) if (v !== 'invalid') changes[k] = v;
		void save(changes);
	}

	function placeholder(s: PluginSetting): string {
		if (s.default != null) {
			return t(
				'admin.plugin_settings.default_is',
				{ value: String(s.default) },
				`default: ${s.default}`
			);
		}
		if (s.type === 'user') return t('admin.plugin_settings.user_id', 'user id');
		if (s.type === 'group') return t('admin.plugin_settings.group_id', 'group id');
		return '';
	}
</script>

{#if fields.length > 0}
	<section class="plugin-settings" data-testid="plugin-settings-panel">
		<h3>{t('admin.plugin_settings.title', 'Settings')}</h3>
		{#if error}<p class="plugin-settings__error" role="alert">{error}</p>{/if}

		{#each fields as s (s.key)}
			<div class="plugin-settings__field" data-testid="plugin-setting-{s.key}">
				{#if s.type === 'boolean'}
					<label class="plugin-settings__check">
						<input
							type="checkbox"
							data-testid="plugin-setting-input-{s.key}"
							checked={shown(s) === true}
							disabled={busy}
							onchange={(e) => edit(s.key, e.currentTarget.checked)}
						/>
						<span>{s.label}</span>
					</label>
				{:else}
					<label for="plugin-setting-{s.key}">{s.label}</label>
					{#if s.type === 'choice'}
						<select
							id="plugin-setting-{s.key}"
							data-testid="plugin-setting-input-{s.key}"
							value={shown(s)}
							disabled={busy}
							onchange={(e) => edit(s.key, e.currentTarget.value)}
						>
							<option value="">
								{s.default != null
									? t(
											'admin.plugin_settings.use_default',
											{ value: String(s.default) },
											`Default (${s.default})`
										)
									: t('admin.plugin_settings.unset', 'Not set')}
							</option>
							{#each s.options as o (o)}<option value={o}>{o}</option>{/each}
						</select>
					{:else}
						<input
							id="plugin-setting-{s.key}"
							type="text"
							inputmode={s.type === 'integer' ? 'numeric' : undefined}
							class:plugin-settings__input--invalid={parsed[s.key] === 'invalid'}
							data-testid="plugin-setting-input-{s.key}"
							placeholder={placeholder(s)}
							value={shown(s)}
							disabled={busy}
							oninput={(e) => edit(s.key, e.currentTarget.value)}
						/>
					{/if}
				{/if}
				{#if s.stored_invalid}
					<p class="plugin-settings__warn" data-testid="plugin-setting-stale-{s.key}">
						<Icon name="exclamation-triangle" />
						{t(
							'admin.plugin_settings.stale',
							'The saved value no longer fits this field after an upgrade; the default is used until you set a new one.'
						)}
					</p>
				{/if}
			</div>
		{/each}

		<div class="plugin-settings__actions">
			<button
				class="btn btn-primary"
				data-testid="plugin-settings-save"
				disabled={busy || !dirty || anyInvalid}
				onclick={saveDrafts}
			>
				{t('admin.plugin_settings.save', 'Save settings')}
			</button>
			{#if anyInvalid}
				<span class="plugin-settings__error">
					{t('admin.plugin_settings.invalid', 'A field holds a value it cannot take.')}
				</span>
			{/if}
		</div>
	</section>
{/if}

<style>
	.plugin-settings {
		display: grid;
		gap: 0.75rem;
		margin-block: 1rem;
	}

	.plugin-settings__field {
		display: grid;
		gap: 0.25rem;
	}

	.plugin-settings__check {
		display: flex;
		gap: 0.375rem;
		align-items: center;
	}

	.plugin-settings__error {
		color: var(--color-error-text);
	}

	.plugin-settings__input--invalid {
		border-color: var(--color-error-text);
	}

	.plugin-settings__warn {
		display: flex;
		gap: 0.375rem;
		margin: 0;
		padding: 0.375rem 0.5rem;
		border: 1px solid var(--color-warning-border);
		background: var(--color-warning-bg);
		color: var(--color-warning-text);
		border-radius: 0.375rem;
	}

	.plugin-settings__actions {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem;
		align-items: center;
	}
</style>
