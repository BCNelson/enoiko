<script lang="ts">
	/**
	 * One plugin's queue, in its admin modal: the backlog and fuel bucket now,
	 * its alerts, the last six hours per minute, and the deliveries with retry
	 * and cancel.
	 *
	 * docs/plan/plugin-actions-and-permissions.md § Admin UI, § Queue metrics
	 * and fuel alerts. A fuel alert's suggestion is applied only by the admin's
	 * click (as a refill override), labelled a partial fix when capped, and
	 * when the ideal rate is above the instance ceiling it says so with both
	 * numbers (`fuelAdvice`).
	 *
	 * Two charts, not one: queue depth and fuel-blocked time have different
	 * units, and a dual axis would invite reading one against the other.
	 */
	import { t } from '$lib/i18n/index.svelte';
	import Icon from '$lib/icons/Icon.svelte';
	import DataTable from './DataTable.svelte';
	import { errorMessage } from '$lib/utils/errors';
	import { formatFuel, fuelAdvice } from '$lib/utils/pluginAlerts';
	import {
		cancelPluginDelivery,
		getPluginQueue,
		getPluginRollups,
		listPluginAlerts,
		listPluginDeliveries,
		retryPluginDelivery,
		setPluginLimits,
		type PluginAlert,
		type PluginInfo,
		type PluginDelivery,
		type PluginDeliveryState,
		type PluginQueueRollup,
		type PluginQueueStatus
	} from '$lib/api/endpoints/admin';

	interface Props {
		pluginId: string;
		/** Called with the server's view after a suggestion is applied. */
		onchange?: (info: PluginInfo) => void;
	}
	let { pluginId, onchange }: Props = $props();

	let status = $state<PluginQueueStatus | null>(null);
	let alerts = $state<PluginAlert[]>([]);
	let rollups = $state<PluginQueueRollup[]>([]);
	let deliveries = $state<PluginDelivery[]>([]);
	let stateFilter = $state<PluginDeliveryState | ''>('');
	let error = $state<string | null>(null);
	let busy = $state<string | null>(null);

	const STATES: PluginDeliveryState[] = [
		'queued',
		'running',
		'retrying',
		'stuck',
		'done',
		'cancelled'
	];

	/** Set the refill override the alert suggests (capped at the ceiling). */
	async function applySuggested(suggested: number) {
		busy = 'apply-fuel';
		error = null;
		try {
			const info = await setPluginLimits(pluginId, { fuel_refill_per_s: suggested });
			onchange?.(info);
			await load();
		} catch (e) {
			error = errorMessage(e);
		} finally {
			busy = null;
		}
	}

	async function load() {
		error = null;
		try {
			[status, alerts, rollups, deliveries] = await Promise.all([
				getPluginQueue(pluginId),
				listPluginAlerts(pluginId),
				getPluginRollups(pluginId, 360),
				listPluginDeliveries(pluginId, { state: stateFilter || undefined, limit: 50 })
			]);
		} catch (e) {
			error = errorMessage(e);
		}
	}

	$effect(() => {
		void pluginId;
		void load();
	});

	async function act(d: PluginDelivery, what: 'retry' | 'cancel') {
		busy = d.id;
		error = null;
		try {
			if (what === 'retry') await retryPluginDelivery(pluginId, d.id);
			else await cancelPluginDelivery(pluginId, d.id);
			await load();
		} catch (e) {
			error = errorMessage(e);
		} finally {
			busy = null;
		}
	}

	function formatWait(s: number): string {
		if (s < 1) return '—';
		if (s < 120) return `${Math.round(s)} s`;
		if (s < 7200) return `${Math.round(s / 60)} min`;
		return `${Math.round(s / 3600)} h`;
	}

	function when(iso: string): string {
		try {
			return new Date(iso).toLocaleString();
		} catch {
			return iso;
		}
	}

	const fuelPct = $derived(
		status
			? Math.min(100, Math.round((status.fuel_level / Math.max(1, status.fuel_capacity)) * 100))
			: 0
	);

	// ── Charts ────────────────────────────────────────────────────────────────
	const W = 360;
	const H = 64;
	interface Bar {
		x: number;
		w: number;
		h: number;
		label: string;
	}
	function bars(values: number[], labels: string[]): { bars: Bar[]; max: number } {
		const max = Math.max(1, ...values);
		const n = Math.max(1, values.length);
		const slot = W / n;
		// A 2px surface gap between bars, never thinner than 1px a bar.
		const w = Math.max(1, slot - 2);
		return {
			max,
			bars: values.map((v, i) => ({
				x: i * slot,
				w,
				h: v > 0 ? Math.max(2, (v / max) * (H - 4)) : 0,
				label: labels[i]
			}))
		};
	}
	const minuteLabels = $derived(rollups.map((r) => new Date(r.minute).toLocaleTimeString()));
	const depthChart = $derived(
		bars(
			rollups.map((r) => r.max_depth),
			minuteLabels.map((m, i) => `${m}: ${rollups[i].max_depth}`)
		)
	);
	const fuelChart = $derived(
		bars(
			rollups.map((r) => r.fuel_blocked_ms / 1000),
			minuteLabels.map((m, i) => `${m}: ${Math.round(rollups[i].fuel_blocked_ms / 1000)} s`)
		)
	);
	let hover = $state<string | null>(null);
</script>

{#snippet eventCell(d: PluginDelivery)}
	<code>{d.event}</code>
	<span class="muted">· {t('admin.plugin_queue.priority', 'priority')} {d.priority}</span>
{/snippet}
{#snippet stateCell(d: PluginDelivery)}
	<span class="section-chip section-chip--{d.state === 'stuck' ? 'inactive' : 'active'}">
		{d.state}
	</span>
	{#if d.last_reason}<span class="muted" title={d.last_error ?? ''}>{d.last_reason}</span>{/if}
{/snippet}
{#snippet attemptsCell(d: PluginDelivery)}
	{d.attempts}/{d.max_attempts}
{/snippet}
{#snippet createdCell(d: PluginDelivery)}
	{when(d.created_at)}
{/snippet}
{#snippet minuteCell(r: PluginQueueRollup)}
	{new Date(r.minute).toLocaleTimeString()}
{/snippet}
{#snippet depthCell(r: PluginQueueRollup)}
	{r.max_depth}
{/snippet}
{#snippet fuelBlockedCell(r: PluginQueueRollup)}
	{Math.round(r.fuel_blocked_ms / 1000)}
{/snippet}
{#snippet waitCell(r: PluginQueueRollup)}
	{r.wait_p95_ms ?? '—'}
{/snippet}
{#snippet runsCell(r: PluginQueueRollup)}
	{r.runs}
{/snippet}
{#snippet actionsCell(d: PluginDelivery)}
	{#if d.state === 'stuck' || d.state === 'retrying'}
		<button
			class="btn btn-secondary btn-sm"
			data-testid="plugin-delivery-retry-{d.id}"
			disabled={busy === d.id}
			onclick={() => act(d, 'retry')}
		>
			{t('admin.plugin_queue.retry', 'Retry')}
		</button>
	{/if}
	{#if d.state === 'queued' || d.state === 'retrying' || d.state === 'stuck'}
		<button
			class="btn btn-secondary btn-sm"
			data-testid="plugin-delivery-cancel-{d.id}"
			disabled={busy === d.id}
			onclick={() => act(d, 'cancel')}
		>
			{t('admin.plugin_queue.cancel', 'Cancel')}
		</button>
	{/if}
{/snippet}

<section class="plugin-queue" data-testid="plugin-queue-panel">
	<h3>{t('admin.plugin_queue.title', 'Queue')}</h3>
	{#if error}<p class="plugin-queue__error" role="alert">{error}</p>{/if}

	{#each alerts as a (a.id)}
		{@const advice = fuelAdvice(a)}
		<div class="plugin-queue__alert" data-testid="plugin-alert-{a.kind}">
			<Icon name="exclamation-triangle" />
			<div>
				{#if a.kind === 'delivery_stuck'}
					<strong>{t('admin.plugin_queue.alert_stuck', 'A delivery is stuck')}</strong>
					<p>
						{t(
							'admin.plugin_queue.alert_stuck_body',
							'It failed every attempt. Retry or cancel it below.'
						)}
					</p>
				{:else}
					<strong>{t('admin.plugin_queue.alert_fuel', 'Short of fuel')}</strong>
					{#if advice}
						{#if advice.partial}
							<p data-testid="plugin-alert-fuel-partial">
								{t(
									'admin.plugin_queue.alert_fuel_capped',
									{
										ideal: formatFuel(advice.ideal),
										ceiling: formatFuel(advice.ceiling),
										coverage: advice.coverage,
										setting: advice.ceilingSetting
									},
									`Ideal: ${formatFuel(advice.ideal)} fuel/s. Instance maximum: ${formatFuel(advice.ceiling)} fuel/s. The maximum covers about ${advice.coverage} % of the load, so the queue will keep growing. Raising ${advice.ceilingSetting} is the only complete fix.`
								)}
							</p>
						{:else}
							<p>
								{t(
									'admin.plugin_queue.alert_fuel_body',
									{ ideal: formatFuel(advice.ideal) },
									`Its queue waits for fuel. A refill rate of ${formatFuel(advice.ideal)} fuel/s would keep up.`
								)}
							</p>
						{/if}
						<button
							class="btn btn-secondary btn-sm"
							data-testid="plugin-alert-fuel-apply"
							disabled={busy !== null}
							onclick={() => applySuggested(advice.suggested)}
						>
							{advice.partial
								? t(
										'admin.plugin_queue.apply_partial',
										{ rate: formatFuel(advice.suggested) },
										`Set ${formatFuel(advice.suggested)}/s (the maximum, a partial fix)`
									)
								: t(
										'admin.plugin_queue.apply',
										{ rate: formatFuel(advice.suggested) },
										`Set refill to ${formatFuel(advice.suggested)}/s`
									)}
						</button>
					{:else}
						<p>{t('admin.plugin_queue.alert_fuel_nodata', 'Its queue waits for fuel.')}</p>
					{/if}
				{/if}
			</div>
		</div>
	{/each}

	{#if status}
		<dl class="kv plugin-queue__status">
			<dt>{t('admin.plugin_queue.waiting', 'Waiting')}</dt>
			<dd data-testid="plugin-queue-depth">{status.depth}</dd>
			<dt>{t('admin.plugin_queue.running', 'Running')}</dt>
			<dd>{status.running}</dd>
			<dt>{t('admin.plugin_queue.stuck', 'Stuck')}</dt>
			<dd>{status.stuck}</dd>
			<dt>{t('admin.plugin_queue.oldest', 'Oldest wait')}</dt>
			<dd>{formatWait(status.oldest_ready_wait_s)}</dd>
			<dt>{t('admin.plugin_queue.fuel', 'Fuel')}</dt>
			<dd>
				<span class="plugin-queue__meter" aria-hidden="true">
					<span style:width="{fuelPct}%"></span>
				</span>
				{formatFuel(status.fuel_level)} / {formatFuel(status.fuel_capacity)}
				<span class="muted">
					· {t('admin.plugin_queue.refill', 'refill')}
					{formatFuel(status.fuel_refill_per_s)}/s
				</span>
			</dd>
			{#if status.blocked}
				<dt>{t('admin.plugin_queue.blocked', 'Held back by')}</dt>
				<dd data-testid="plugin-queue-blocked">{status.blocked}</dd>
			{/if}
		</dl>
	{/if}

	{#if rollups.length > 0}
		<div class="plugin-queue__charts">
			{#each [{ key: 'depth', title: t('admin.plugin_queue.chart_depth', 'Queue depth, max per minute'), chart: depthChart, unit: '' }, { key: 'fuel', title: t('admin.plugin_queue.chart_fuel', 'Seconds held back by fuel, per minute'), chart: fuelChart, unit: 's' }] as c (c.key)}
				<figure>
					<figcaption>
						{c.title}
						<span class="muted">
							· {t('admin.plugin_queue.max', 'max')}
							{Math.round(c.chart.max)}{c.unit}
						</span>
					</figcaption>
					<svg
						viewBox="0 0 {W} {H}"
						role="img"
						aria-label={c.title}
						onmouseleave={() => (hover = null)}
					>
						<line class="plugin-queue__baseline" x1="0" x2={W} y1={H - 1} y2={H - 1} />
						{#each c.chart.bars as b, i (i)}
							<!-- A hit target the full height of the slot, bigger than the mark. -->
							<rect
								class="plugin-queue__hit"
								x={b.x}
								y="0"
								width={b.w + 2}
								height={H}
								role="presentation"
								onmouseenter={() => (hover = b.label)}
							/>
							{#if b.h > 0}
								<rect
									class="plugin-queue__bar"
									x={b.x}
									y={H - 1 - b.h}
									width={b.w}
									height={b.h}
									rx={Math.min(2, b.w / 2)}
								/>
							{/if}
						{/each}
					</svg>
				</figure>
			{/each}
			<p class="muted plugin-queue__hover" aria-live="polite">{hover ?? ' '}</p>
			<details>
				<summary>{t('admin.plugin_queue.table', 'Show as table')}</summary>
				<DataTable
					variant="plugin-rollups"
					testId="plugin-rollups-table"
					rows={rollups}
					rowKey={(r) => r.minute}
					columns={[
						{ area: 'minute', label: t('admin.plugin_queue.minute', 'Minute'), cell: minuteCell },
						{ area: 'depth', label: t('admin.plugin_queue.depth', 'Depth'), cell: depthCell },
						{
							area: 'fuel',
							label: t('admin.plugin_queue.fuel_blocked', 'Fuel-blocked (s)'),
							cell: fuelBlockedCell
						},
						{
							area: 'wait',
							label: t('admin.plugin_queue.wait_p95', 'Wait p95 (ms)'),
							cell: waitCell
						},
						{ area: 'runs', label: t('admin.plugin_queue.runs', 'Runs'), cell: runsCell }
					]}
				/>
			</details>
		</div>
	{/if}

	<div class="plugin-queue__toolbar">
		<h4>{t('admin.plugin_queue.deliveries', 'Deliveries')}</h4>
		<select bind:value={stateFilter} onchange={load} data-testid="plugin-deliveries-state-select">
			<option value="">{t('admin.plugin_queue.all_states', 'All states')}</option>
			{#each STATES as s (s)}<option value={s}>{s}</option>{/each}
		</select>
	</div>
	{#if deliveries.length === 0}
		<p class="muted">{t('admin.plugin_queue.no_deliveries', 'No deliveries.')}</p>
	{:else}
		<DataTable
			variant="plugin-deliveries"
			testId="plugin-deliveries-table"
			rows={deliveries}
			rowKey={(d) => d.id}
			rowTestId={(d) => `plugin-delivery-${d.id}`}
			columns={[
				{ area: 'event', label: t('admin.plugin_queue.col_event', 'Event'), cell: eventCell },
				{ area: 'state', label: t('admin.plugin_queue.col_state', 'State'), cell: stateCell },
				{
					area: 'attempts',
					label: t('admin.plugin_queue.col_attempts', 'Attempts'),
					cell: attemptsCell
				},
				{
					area: 'created',
					label: t('admin.plugin_queue.col_created', 'Queued'),
					cell: createdCell
				},
				{
					area: 'actions',
					label: t('common.actions', 'Actions'),
					cell: actionsCell,
					unlabelled: true
				}
			]}
		/>
	{/if}
</section>

<style>
	.plugin-queue {
		display: grid;
		gap: 0.75rem;
		margin-block: 1rem;
	}

	.plugin-queue__error {
		color: var(--color-error-text);
	}

	.plugin-queue__alert {
		display: flex;
		gap: 0.5rem;
		padding: 0.5rem 0.75rem;
		border: 1px solid var(--color-warning-border);
		background: var(--color-warning-bg);
		color: var(--color-warning-text);
		border-radius: 0.375rem;
	}

	.plugin-queue__alert p {
		margin: 0.25rem 0 0;
	}

	.plugin-queue__meter {
		display: inline-block;
		width: 6rem;
		height: 0.5rem;
		border-radius: 0.25rem;
		background: var(--color-bg-muted);
		vertical-align: middle;
		overflow: hidden;
	}

	.plugin-queue__meter span {
		display: block;
		height: 100%;
		background: var(--color-accent);
	}

	.plugin-queue__charts figure {
		margin: 0;
	}

	.plugin-queue__charts figcaption {
		font-size: var(--text-sm);
		color: var(--color-text-secondary);
	}

	.plugin-queue__charts svg {
		width: 100%;
		height: 4rem;
		display: block;
	}

	.plugin-queue__bar {
		fill: var(--color-accent);
	}

	.plugin-queue__hit {
		fill: transparent;
	}

	.plugin-queue__hit:hover + .plugin-queue__bar {
		opacity: 0.8;
	}

	.plugin-queue__baseline {
		stroke: var(--color-border);
		stroke-width: 1;
	}

	.plugin-queue__hover {
		min-height: 1.25em;
		margin: 0;
		font-size: var(--text-sm);
	}

	.plugin-queue__toolbar {
		display: flex;
		gap: 0.5rem;
		align-items: center;
		justify-content: space-between;
	}

	.plugin-queue__toolbar h4 {
		margin: 0;
	}
</style>
