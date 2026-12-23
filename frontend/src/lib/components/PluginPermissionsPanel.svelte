<script lang="ts">
	/**
	 * One plugin's permissions, in its admin dialog: each declared permission
	 * with the author's reason and a grant switch, a held upgrade waiting for
	 * approval, and what an upgrade with new permissions does.
	 *
	 * docs/plan/plugin-actions-and-permissions.md § Permissions and § Admin UI.
	 * The dialog opens on this right after an install that needs a decision,
	 * which makes it the consent screen. Nothing is granted until a switch is
	 * turned on: "undecided" counts as denied.
	 */
	import { t } from '$lib/i18n/index.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import { errorMessage } from '$lib/utils/errors';
	import {
		approvePluginUpgrade,
		rejectPluginUpgrade,
		setPluginPermission,
		setPluginUpgradeMode,
		type PluginInfo,
		type PluginPermission,
		type PluginUpgradeMode
	} from '$lib/api/endpoints/admin';

	interface Props {
		plugin: PluginInfo;
		/** Called with the server's view after every change. */
		onchange: (info: PluginInfo) => void;
	}
	let { plugin, onchange }: Props = $props();

	let busy = $state(false);
	let error = $state<string | null>(null);
	/** New permissions ticked for the held upgrade. Start unticked. */
	let approveGrants = $state<string[]>([]);

	const permissions = $derived(plugin.permissions ?? []);
	const missing = $derived(plugin.missing_required ?? []);
	const held = $derived(plugin.held_upgrade ?? null);

	async function run(op: () => Promise<PluginInfo>) {
		busy = true;
		error = null;
		try {
			onchange(await op());
		} catch (e) {
			error = errorMessage(e);
		} finally {
			busy = false;
		}
	}

	function grantLabel(p: PluginPermission): string {
		switch (p.grant) {
			case 'granted':
				return t('admin.plugin_perms.granted', 'Granted');
			case 'denied':
				return t('admin.plugin_perms.denied', 'Denied');
			default:
				return t('admin.plugin_perms.undecided', 'Not granted');
		}
	}

	function toggleApprove(name: string, on: boolean) {
		approveGrants = on ? [...approveGrants, name] : approveGrants.filter((n) => n !== name);
	}

	function onModeChange(e: Event) {
		const v = (e.currentTarget as HTMLSelectElement).value;
		const mode: PluginUpgradeMode | null = v === '' ? null : (v as PluginUpgradeMode);
		void run(() => setPluginUpgradeMode(plugin.id, mode));
	}
</script>

{#snippet broadNote(p: PluginPermission)}
	{#if p.broad}
		<span class="plugin-perms__broad" data-testid="plugin-perm-broad-{p.name}">
			{t(
				'admin.plugin_perms.broad',
				'Broad: reaches every user’s data, not one user’s. Grant it only to a plugin you trust as you would an admin.'
			)}
		</span>
	{/if}
{/snippet}

<section class="plugin-perms" data-testid="plugin-permissions-panel">
	<h3>{t('admin.plugin_perms.title', 'Permissions')}</h3>
	{#if error}<p class="plugin-perms__error" role="alert">{error}</p>{/if}

	{#if missing.length > 0}
		<div class="plugin-perms__notice" data-testid="plugin-perms-missing">
			<Icon name="exclamation-triangle" />
			<p>
				{t(
					'admin.plugin_perms.missing',
					{ list: missing.join(', ') },
					`Inactive: it receives no events until you grant ${missing.join(', ')}.`
				)}
			</p>
		</div>
	{/if}

	{#if held}
		<div class="plugin-perms__held" data-testid="plugin-perms-held">
			<strong>
				{t(
					'admin.plugin_perms.held_title',
					{ version: held.version, running: plugin.version ?? '' },
					`Upgrade to ${held.version} is waiting for approval. ${plugin.version ?? ''} keeps running meanwhile.`
				)}
			</strong>
			<p class="muted">
				{t('admin.plugin_perms.held_body', 'It asks for these new permissions:')}
			</p>
			<ul class="plugin-perms__list">
				{#each held.new_permissions as p (p.name)}
					<li>
						<label class="plugin-perms__row">
							<input
								type="checkbox"
								data-testid="plugin-perms-approve-{p.name}"
								checked={approveGrants.includes(p.name)}
								onchange={(e) => toggleApprove(p.name, e.currentTarget.checked)}
							/>
							<span>
								<code>{p.name}</code>
								{#if p.required}<span class="section-chip">
										{t('admin.plugin_perms.required', 'Required')}
									</span>{/if}
								<span class="plugin-perms__reason">{p.reason}</span>
								{@render broadNote(p)}
							</span>
						</label>
					</li>
				{/each}
			</ul>
			<div class="plugin-perms__actions">
				<button
					class="btn btn-primary"
					data-testid="plugin-perms-approve-btn"
					disabled={busy}
					onclick={() => run(() => approvePluginUpgrade(plugin.id, approveGrants))}
				>
					{t('admin.plugin_perms.approve', 'Approve and upgrade')}
				</button>
				<button
					class="btn btn-secondary"
					data-testid="plugin-perms-reject-btn"
					disabled={busy}
					onclick={() => run(() => rejectPluginUpgrade(plugin.id))}
				>
					{t('admin.plugin_perms.reject', 'Reject upgrade')}
				</button>
			</div>
		</div>
	{/if}

	{#if permissions.length === 0}
		<p class="muted">{t('admin.plugin_perms.none', 'This plugin asks for no permissions.')}</p>
	{:else}
		<ul class="plugin-perms__list">
			{#each permissions as p (p.name)}
				<li class="plugin-perms__row" data-testid="plugin-perm-{p.name}">
					<span>
						<code>{p.name}</code>
						{#if p.required}<span class="section-chip">
								{t('admin.plugin_perms.required', 'Required')}
							</span>{/if}
						<span class="plugin-perms__reason">{p.reason}</span>
						{@render broadNote(p)}
					</span>
					<label class="plugin-perms__switch">
						<input
							type="checkbox"
							data-testid="plugin-perm-toggle-{p.name}"
							checked={p.grant === 'granted'}
							disabled={busy}
							onchange={(e) =>
								run(() => setPluginPermission(plugin.id, p.name, e.currentTarget.checked))}
						/>
						<span>{grantLabel(p)}</span>
					</label>
				</li>
			{/each}
		</ul>
	{/if}

	<label class="plugin-perms__mode">
		<span>{t('admin.plugin_perms.mode', 'When an upgrade asks for new permissions')}</span>
		<select
			data-testid="plugin-perms-mode-select"
			value={plugin.upgrade_mode_override ?? ''}
			disabled={busy}
			onchange={onModeChange}
		>
			<option value="">
				{t('admin.plugin_perms.mode_default', 'Instance default')}
				({plugin.upgrade_mode === 'apply_denied'
					? t('admin.plugin_perms.mode_apply_denied', 'apply, new permissions denied')
					: t('admin.plugin_perms.mode_hold', 'hold for approval')})
			</option>
			<option value="hold">{t('admin.plugin_perms.mode_hold', 'hold for approval')}</option>
			<option value="apply_denied">
				{t('admin.plugin_perms.mode_apply_denied', 'apply, new permissions denied')}
			</option>
		</select>
	</label>
</section>

<style>
	.plugin-perms {
		display: grid;
		gap: 0.75rem;
		margin-block: 1rem;
	}

	.plugin-perms__error {
		color: var(--color-error-text);
	}

	.plugin-perms__notice,
	.plugin-perms__held {
		padding: 0.5rem 0.75rem;
		border: 1px solid var(--color-warning-border);
		background: var(--color-warning-bg);
		color: var(--color-warning-text);
		border-radius: 0.375rem;
	}

	.plugin-perms__notice {
		display: flex;
		gap: 0.5rem;
	}

	.plugin-perms__notice p {
		margin: 0;
	}

	.plugin-perms__list {
		display: grid;
		gap: 0.5rem;
		margin: 0;
		padding: 0;
		list-style: none;
	}

	.plugin-perms__row {
		display: flex;
		gap: 0.75rem;
		align-items: flex-start;
		justify-content: space-between;
	}

	.plugin-perms__broad {
		display: block;
		margin-top: 0.25rem;
		padding: 0.25rem 0.5rem;
		border-left: 3px solid var(--color-warning-border);
		background: var(--color-warning-bg);
		color: var(--color-warning-text);
		font-size: 0.85em;
	}

	.plugin-perms__reason {
		display: block;
		font-size: var(--text-sm);
		color: var(--color-text-secondary);
	}

	.plugin-perms__switch {
		display: flex;
		gap: 0.375rem;
		align-items: center;
		white-space: nowrap;
	}

	.plugin-perms__actions {
		display: flex;
		flex-wrap: wrap;
		gap: 0.5rem;
		margin-top: 0.5rem;
	}

	.plugin-perms__mode {
		display: grid;
		gap: 0.25rem;
	}
</style>
