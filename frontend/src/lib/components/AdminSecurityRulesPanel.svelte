<script lang="ts">
	/**
	 * Admin → Security rules. What the emergency request filter is doing
	 * and the three things an admin may do about it: override one rule for
	 * its current revision, undo that, and upload a bundle by hand.
	 *
	 * Self-contained, like the policies and jobs panels: it loads its own
	 * status, so the admin page has no `loaded[tab]` entry for it.
	 *
	 * An override is per REVISION. When a feed changes a rule, the
	 * override stops applying and the rule is enforced again, showing
	 * "Needs review" — so the admin re-decides with the new rule in view
	 * rather than leaving a fixed rule silently off.
	 */
	import { onMount } from 'svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import Banner from '$lib/components/Banner.svelte';
	import DataTable from '$lib/components/DataTable.svelte';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import Modal from '$lib/components/Modal.svelte';
	import SkeletonList from '$lib/components/SkeletonList.svelte';
	import { t } from '$lib/i18n/index.svelte';
	import { ui } from '$lib/stores/ui.svelte';
	import { errorMessage } from '$lib/utils/errors';
	import { coarseTimeAgo } from '$lib/utils/time';
	import { setSecurityRules } from '$lib/stores/adminAdvisories.svelte';
	import {
		clearRuleOverride,
		getSecurityRules,
		setRuleOverride,
		uploadBundle
	} from '$lib/api/endpoints/adminSecurityRules';
	import type {
		FeedStatus,
		OverrideStateDto,
		RuleReport,
		SecurityRulesStatus,
		StoredOverride
	} from '$lib/api/generated/openapi/types.gen';

	let status = $state<SecurityRulesStatus | null>(null);
	let loadError = $state<string | null>(null);

	async function load() {
		try {
			status = await getSecurityRules();
			loadError = null;
			// Keep the emergency banner in step with what this tab just did.
			setSecurityRules(status.active_rule_count, status.upgrade_to ?? null);
		} catch (err) {
			loadError = errorMessage(err);
		}
	}

	onMount(() => {
		void load();
	});

	/** One table across every feed: a rule's feed is a column, not a section. */
	const rules = $derived<RuleReport[]>(status?.feeds.flatMap((f) => f.rules) ?? []);

	function overrideFor(rule: RuleReport): StoredOverride | undefined {
		return status?.overrides.find((o) => o.feed === rule.key.feed && o.rule_id === rule.key.id);
	}

	/** Whether the rule runs at all, which is what Disable / Log-only act on. */
	function isEnforced(rule: RuleReport): boolean {
		return rule.status === 'active' || rule.status === 'needs_review';
	}

	function statusLabel(rule: RuleReport): string {
		switch (rule.status) {
			case 'active':
				return rule.mode === 'block'
					? t('admin.security_rules.status_blocking', 'Blocking')
					: t('admin.security_rules.status_logging', 'Log only');
			case 'disabled':
				return t('admin.security_rules.status_disabled', 'Disabled');
			case 'needs_review':
				return t('admin.security_rules.status_needs_review', 'Needs review');
			case 'not_affected':
				return t('admin.security_rules.status_not_affected', 'Not affected');
			case 'unsupported':
				return t('admin.security_rules.status_unsupported', 'Unsupported');
			case 'compile_error':
				return t('admin.security_rules.status_compile_error', 'Failed to load');
		}
	}

	function statusDetail(rule: RuleReport): string | null {
		switch (rule.status) {
			case 'needs_review':
				return t(
					'admin.security_rules.needs_review_detail',
					{ revision: String(rule.override_revision) },
					'The feed changed this rule after revision {{revision}} was overridden. The new revision is enforced until you decide again.'
				);
			case 'not_affected':
				return t(
					'admin.security_rules.not_affected_detail',
					'This version is outside the affected range.'
				);
			case 'unsupported':
				return rule.reason;
			case 'compile_error':
				return rule.error;
			default:
				return null;
		}
	}

	/** `{"cve": "CVE-…"}` → `CVE-…`; a bare string or URL as written. */
	function referenceLabels(rule: RuleReport): string[] {
		return rule.references.flatMap((r) =>
			typeof r === 'string' ? [r] : Object.values(r).map((v) => String(v))
		);
	}

	// ── Override dialog ──

	let dialog = $state<{ rule: RuleReport; state: OverrideStateDto } | null>(null);
	let reason = $state('');
	let saving = $state(false);
	/**
	 * Failure text for the OPEN dialog. Not a toast: a dialog's errors
	 * belong inside it (`docs/architecture/ui-conventions.md`).
	 */
	let dialogError = $state<string | null>(null);

	function openOverride(rule: RuleReport, state: OverrideStateDto) {
		dialog = { rule, state };
		reason = '';
		dialogError = null;
	}

	function closeOverride() {
		dialog = null;
	}

	async function submitOverride() {
		if (!dialog) return;
		const trimmed = reason.trim();
		if (!trimmed) {
			dialogError = t(
				'admin.security_rules.reason_required',
				'Say why — it goes in the audit log.'
			);
			return;
		}
		saving = true;
		dialogError = null;
		try {
			await setRuleOverride(dialog.rule.key.feed, dialog.rule.key.id, dialog.state, trimmed);
			dialog = null;
			await load();
		} catch (err) {
			dialogError = errorMessage(err);
		} finally {
			saving = false;
		}
	}

	async function reEnable(rule: RuleReport) {
		try {
			await clearRuleOverride(rule.key.feed, rule.key.id);
			ui.notify(t('admin.security_rules.re_enabled', 'Rule re-enabled'), 'success');
			await load();
		} catch (err) {
			ui.notify(errorMessage(err), 'error');
		}
	}

	// ── Upload dialog (air-gapped installs) ──

	let uploadFeed = $state<string | null>(null);
	let bundleFile = $state<File | null>(null);
	let signatureFile = $state<File | null>(null);
	let uploading = $state(false);
	let uploadError = $state<string | null>(null);

	function openUpload(feed: FeedStatus) {
		uploadFeed = feed.name;
		bundleFile = null;
		signatureFile = null;
		uploadError = null;
	}

	function pickFile(e: Event): File | null {
		return (e.currentTarget as HTMLInputElement).files?.[0] ?? null;
	}

	async function submitUpload() {
		if (!uploadFeed || !bundleFile || !signatureFile) return;
		uploading = true;
		uploadError = null;
		try {
			const res = await uploadBundle(uploadFeed, bundleFile, signatureFile);
			uploadFeed = null;
			ui.notify(
				res.applied
					? t('admin.security_rules.upload_applied', 'Bundle verified and applied')
					: t(
							'admin.security_rules.upload_current',
							'Bundle verified — this instance already had it'
						),
				'success'
			);
			await load();
		} catch (err) {
			uploadError = errorMessage(err);
		} finally {
			uploading = false;
		}
	}
</script>

{#if loadError}
	<EmptyState icon="exclamation-circle" title={loadError} error />
{:else if !status}
	<SkeletonList count={3} />
{:else}
	<section class="section-card" data-testid="security-rules-summary">
		<h2>{t('admin.security_rules.title', 'Emergency security rules')}</h2>
		<p class="muted">
			{t(
				'admin.security_rules.help',
				'Signed rules that block requests matching a known vulnerability until this instance is upgraded past it. They stop applying on their own once the version is fixed. None active is the normal state.'
			)}
		</p>
		<dl class="secrules__facts">
			<dt>{t('admin.security_rules.version', 'This version')}</dt>
			<dd class="section-mono">{status.instance_version}</dd>
			<dt>{t('admin.security_rules.active', 'Active rules')}</dt>
			<dd data-testid="security-rules-active-count">{status.active_rule_count}</dd>
		</dl>
	</section>

	{#if status.upstream_disabled_by_operator}
		<Banner
			severity="warning"
			title={t('admin.security_rules.upstream_off_title', 'The Enoiko rule feed is turned off')}
			body={t(
				'admin.security_rules.upstream_off_body',
				'OXICLOUD_SECURITY_RULES_UPSTREAM_ENABLED is false, so this instance gets no emergency rules from the project.'
			)}
			testid="security-rules-upstream-off"
		/>
	{:else if status.upstream_has_no_key}
		<p class="muted" data-testid="security-rules-upstream-no-key">
			{t(
				'admin.security_rules.upstream_no_key',
				'The Enoiko rule feed has no signing key in this build yet, so it is not polled. Feeds set in OXICLOUD_SECURITY_RULES_FEEDS still apply.'
			)}
		</p>
	{/if}

	{#if status.feeds.length === 0}
		<EmptyState
			icon="shield-alt"
			title={t('admin.security_rules.no_feeds', 'No rule feeds configured.')}
			hint={t(
				'admin.security_rules.no_feeds_hint',
				'Add one with OXICLOUD_SECURITY_RULES_FEEDS and restart.'
			)}
		/>
	{:else}
		{#each status.feeds as feed (feed.name)}
			<section class="section-card" data-testid={`security-rules-feed-${feed.name}`}>
				<h2 class="section-mono">{feed.name}</h2>
				{#if feed.stale}
					<Banner
						severity="warning"
						title={t('admin.security_rules.stale_title', 'No successful check in 24 hours')}
						body={feed.last_error
							? `${feed.last_error.reason}: ${feed.last_error.message}`
							: t(
									'admin.security_rules.stale_body',
									'The rules last accepted from this feed stay in force. New rules will not arrive until a check succeeds.'
								)}
						testid={`security-rules-stale-${feed.name}`}
					/>
				{:else if feed.last_error}
					<p class="secrules__error" role="status">
						{feed.last_error.reason}: {feed.last_error.message}
					</p>
				{/if}
				<dl class="secrules__facts">
					<dt>{t('admin.security_rules.url', 'URL')}</dt>
					<dd class="section-mono">{feed.url}</dd>
					<dt>{t('admin.security_rules.keys', 'Signing keys')}</dt>
					<dd class="section-mono">{feed.key_fingerprints.join(', ')}</dd>
					<dt>{t('admin.security_rules.serial', 'Bundle serial')}</dt>
					<dd>{feed.serial ?? t('admin.security_rules.none_yet', 'None accepted yet')}</dd>
					<dt>{t('admin.security_rules.last_success', 'Last successful check')}</dt>
					<dd>
						{feed.last_success_at
							? coarseTimeAgo(feed.last_success_at)
							: t('admin.security_rules.never', 'Never')}
					</dd>
				</dl>
				<div class="section-card__actions">
					<button
						class="btn"
						data-testid={`security-rules-upload-${feed.name}`}
						onclick={() => openUpload(feed)}
					>
						<Icon name="cloud-upload-alt" />
						{t('admin.security_rules.upload', 'Upload bundle')}
					</button>
				</div>
			</section>
		{/each}

		{#if rules.length === 0}
			<EmptyState
				icon="shield-alt"
				title={t('admin.security_rules.no_rules', 'No rules published.')}
				hint={t(
					'admin.security_rules.no_rules_hint',
					'That is the normal state: nothing this version is known to need.'
				)}
			/>
		{:else}
			{#snippet ruleCell(r: RuleReport)}
				<span class="section-mono">{r.key.feed}/{r.key.id}</span>
				<small class="section-cell__sub">{r.title}</small>
				{#if referenceLabels(r).length}
					<small class="section-cell__sub section-mono">{referenceLabels(r).join(' · ')}</small>
				{/if}
			{/snippet}

			{#snippet affectsCell(r: RuleReport)}
				<span class="section-mono">{r.affects}</span>
				<small class="section-cell__sub">
					{t(
						'admin.security_rules.revision',
						{
							revision: String(r.key.revision)
						},
						'Revision {{revision}}'
					)}
				</small>
			{/snippet}

			{#snippet statusCell(r: RuleReport)}
				<span data-testid={`security-rule-status-${r.key.feed}-${r.key.id}`}>{statusLabel(r)}</span>
				{#if statusDetail(r)}
					<small class="section-cell__sub">{statusDetail(r)}</small>
				{/if}
				{#if overrideFor(r)}
					{@const o = overrideFor(r)}
					<small class="section-cell__sub">
						{t(
							'admin.security_rules.override_by',
							{
								reason: o?.reason ?? '',
								when: coarseTimeAgo(o?.set_at)
							},
							'“{{reason}}” — {{when}}'
						)}
					</small>
				{/if}
			{/snippet}

			{#snippet actionsCell(r: RuleReport)}
				<div class="secrules__row-actions">
					{#if isEnforced(r) && !(r.status === 'active' && r.mode === 'log' && overrideFor(r))}
						<button
							class="btn btn-sm"
							data-testid={`security-rule-log-${r.key.feed}-${r.key.id}`}
							onclick={() => openOverride(r, 'log')}
						>
							<Icon name="eye" />
							{t('admin.security_rules.log_only', 'Log only')}
						</button>
					{/if}
					{#if isEnforced(r)}
						<button
							class="btn btn-sm"
							data-testid={`security-rule-disable-${r.key.feed}-${r.key.id}`}
							onclick={() => openOverride(r, 'disabled')}
						>
							<Icon name="ban" />
							{t('admin.security_rules.disable', 'Disable')}
						</button>
					{/if}
					{#if overrideFor(r)}
						<button
							class="btn btn-sm"
							data-testid={`security-rule-reenable-${r.key.feed}-${r.key.id}`}
							onclick={() => void reEnable(r)}
						>
							<Icon name="undo" />
							{t('admin.security_rules.re_enable', 'Re-enable')}
						</button>
					{/if}
				</div>
			{/snippet}

			<DataTable
				variant="secrules"
				testId="security-rules-table"
				rows={rules}
				rowKey={(r) => `${r.key.feed}/${r.key.id}`}
				rowTestId={(r) => `security-rule-${r.key.feed}-${r.key.id}`}
				columns={[
					{ area: 'rule', label: t('admin.security_rules.col_rule', 'Rule'), cell: ruleCell },
					{
						area: 'affects',
						label: t('admin.security_rules.col_affects', 'Affects'),
						cell: affectsCell
					},
					{
						area: 'status',
						label: t('admin.security_rules.col_status', 'Status'),
						cell: statusCell
					},
					{ area: 'actions', label: '', cell: actionsCell, unlabelled: true }
				]}
			/>
		{/if}
	{/if}
{/if}

<Modal
	open={dialog !== null}
	title={dialog?.state === 'disabled'
		? t('admin.security_rules.disable_title', 'Disable this rule')
		: t('admin.security_rules.log_title', 'Switch this rule to log only')}
	onclose={closeOverride}
>
	{#if dialogError}
		<!-- Inside the dialog on purpose: see `dialogError`. -->
		<p class="secrules__error" role="alert" data-testid="security-rule-dialog-error">
			{dialogError}
		</p>
	{/if}
	{#if dialog}
		<p class="section-mono">{dialog.rule.key.feed}/{dialog.rule.key.id}</p>
		<p>
			{dialog.state === 'disabled'
				? t(
						'admin.security_rules.disable_explain',
						{ revision: String(dialog.rule.key.revision) },
						'Requests this rule matches will reach the vulnerable code again. Only revision {{revision}} is affected: if the feed changes the rule, it is enforced again.'
					)
				: t(
						'admin.security_rules.log_explain',
						{ revision: String(dialog.rule.key.revision) },
						'Matches are logged but no longer blocked. Only revision {{revision}} is affected: if the feed changes the rule, it is enforced again.'
					)}
		</p>
		<label class="secrules__field">
			<span>{t('admin.security_rules.reason', 'Reason')}</span>
			<textarea
				rows="3"
				bind:value={reason}
				data-testid="security-rule-reason"
				placeholder={t(
					'admin.security_rules.reason_placeholder',
					'e.g. blocks our sync client; upgrade scheduled Friday'
				)}></textarea>
		</label>
	{/if}
	{#snippet footer()}
		<button class="btn" onclick={closeOverride}>{t('common.cancel', 'Cancel')}</button>
		<button
			class="btn btn-primary"
			disabled={saving}
			data-testid="security-rule-dialog-confirm"
			onclick={() => void submitOverride()}
		>
			{dialog?.state === 'disabled'
				? t('admin.security_rules.disable', 'Disable')
				: t('admin.security_rules.log_only', 'Log only')}
		</button>
	{/snippet}
</Modal>

<Modal
	open={uploadFeed !== null}
	title={t('admin.security_rules.upload_title', 'Upload a rule bundle')}
	onclose={() => (uploadFeed = null)}
>
	{#if uploadError}
		<p class="secrules__error" role="alert" data-testid="security-rules-upload-error">
			{uploadError}
		</p>
	{/if}
	<p>
		{t(
			'admin.security_rules.upload_explain',
			'For instances that cannot reach the feed. The signature, feed name and serial are checked exactly as when polling.'
		)}
	</p>
	<label class="secrules__field">
		<span>bundle.json</span>
		<input
			type="file"
			accept=".json,application/json"
			data-testid="security-rules-upload-bundle"
			onchange={(e) => (bundleFile = pickFile(e))}
		/>
	</label>
	<label class="secrules__field">
		<span>bundle.json.sig</span>
		<input
			type="file"
			accept=".sig"
			data-testid="security-rules-upload-sig"
			onchange={(e) => (signatureFile = pickFile(e))}
		/>
	</label>
	{#snippet footer()}
		<button class="btn" onclick={() => (uploadFeed = null)}>{t('common.cancel', 'Cancel')}</button>
		<button
			class="btn btn-primary"
			disabled={uploading || !bundleFile || !signatureFile}
			data-testid="security-rules-upload-confirm"
			onclick={() => void submitUpload()}
		>
			{t('admin.security_rules.upload', 'Upload bundle')}
		</button>
	{/snippet}
</Modal>

<style>
	.secrules__facts {
		display: grid;
		grid-template-columns: max-content minmax(0, 1fr);
		gap: var(--space-1) var(--space-3);
		margin: var(--space-3) 0 0;
	}

	.secrules__facts dt {
		color: var(--color-text-muted);
	}

	.secrules__facts dd {
		margin: 0;
		overflow-wrap: anywhere;
	}

	.secrules__row-actions {
		display: flex;
		flex-wrap: wrap;
		gap: var(--space-2);
		justify-content: flex-end;
	}

	/* A label broken over two lines ("Re- / enable") widened the row past
	   the card and scrolled the table sideways. */
	.secrules__row-actions button {
		white-space: nowrap;
	}

	.secrules__field {
		display: flex;
		flex-direction: column;
		gap: var(--space-1);
		margin-top: var(--space-3);
	}

	.secrules__error {
		margin: 0 0 var(--space-3);
		padding: var(--space-2) var(--space-3);
		border-radius: var(--radius-md);
		background: var(--color-error-bg);
		color: var(--color-error-text);
		font-size: var(--text-sm);
	}
</style>
