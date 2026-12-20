import { it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import type { RuleReport, SecurityRulesStatus } from '$lib/api/generated/openapi/types.gen';

const { ui, setSecurityRules } = vi.hoisted(() => ({
	ui: { notify: vi.fn() },
	setSecurityRules: vi.fn()
}));
vi.mock('$lib/stores/ui.svelte', () => ({ ui }));
vi.mock('$lib/stores/adminAdvisories.svelte', () => ({ setSecurityRules }));
vi.mock('$lib/api/endpoints/adminSecurityRules', () => ({
	getSecurityRules: vi.fn(),
	setRuleOverride: vi.fn(),
	clearRuleOverride: vi.fn(),
	uploadBundle: vi.fn()
}));

import {
	clearRuleOverride,
	getSecurityRules,
	setRuleOverride
} from '$lib/api/endpoints/adminSecurityRules';
import AdminSecurityRulesPanel from './AdminSecurityRulesPanel.svelte';

const m = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

function rule(id: string, status: Partial<RuleReport> = {}): RuleReport {
	return {
		key: { feed: 'acme', id, revision: 2 },
		title: `title ${id}`,
		affects: '>=0.1.0, <1.5.0',
		references: [{ cve: 'CVE-2026-1' }],
		declared_mode: 'block',
		status: 'active',
		mode: 'block',
		...status
	} as RuleReport;
}

function statusWith(rules: RuleReport[], overrides: SecurityRulesStatus['overrides'] = []) {
	return {
		instance_version: '1.0.0',
		upstream_disabled_by_operator: false,
		upstream_has_no_key: true,
		active_rule_count: rules.filter((r) => r.status === 'active').length,
		upgrade_to: '1.5.0',
		overrides,
		feeds: [
			{
				name: 'acme',
				url: 'https://acme.example/bundle.json',
				key_fingerprints: ['sha256:abc'],
				serial: 3,
				stale: false,
				last_success_at: new Date().toISOString(),
				rules
			}
		]
	} satisfies SecurityRulesStatus;
}

beforeEach(() => {
	vi.clearAllMocks();
});

// The emergency banner reads its count from the dashboard, which this tab
// does not reload. Without the panel pushing its own count into the store,
// disabling the last active rule would leave a "1 rule active" banner up
// until the next navigation.
it('mirrors the active count and upgrade target into the banner store', async () => {
	m(getSecurityRules).mockResolvedValue(statusWith([rule('R1')]));
	render(AdminSecurityRulesPanel);
	await screen.findByTestId('security-rules-table');
	expect(setSecurityRules).toHaveBeenCalledWith(1, '1.5.0');
});

// Re-enable deletes an override, so it must exist only where there is one;
// Disable / Log only act on a rule that runs, and must not be offered on
// one that is already disabled or that never loaded.
it('offers each action only where it means something', async () => {
	m(getSecurityRules).mockResolvedValue(
		statusWith(
			[rule('ON'), rule('OFF', { status: 'disabled' }), rule('NA', { status: 'not_affected' })],
			[
				{
					feed: 'acme',
					rule_id: 'OFF',
					revision: 2,
					state: 'disabled',
					reason: 'breaks sync',
					set_by: 'u1',
					set_at: new Date().toISOString()
				}
			]
		)
	);
	render(AdminSecurityRulesPanel);
	await screen.findByTestId('security-rules-table');

	expect(screen.getByTestId('security-rule-disable-acme-ON')).toBeTruthy();
	expect(screen.getByTestId('security-rule-log-acme-ON')).toBeTruthy();
	expect(screen.queryByTestId('security-rule-reenable-acme-ON')).toBeNull();

	expect(screen.queryByTestId('security-rule-disable-acme-OFF')).toBeNull();
	expect(screen.getByTestId('security-rule-reenable-acme-OFF')).toBeTruthy();

	expect(screen.queryByTestId('security-rule-disable-acme-NA')).toBeNull();
	expect(screen.queryByTestId('security-rule-reenable-acme-NA')).toBeNull();
});

// The server refuses an override without a reason (it is the audit trail).
// Checking first keeps the dialog open with the text the admin typed,
// rather than spending a round trip to learn the same thing.
it('requires a reason before sending an override', async () => {
	m(getSecurityRules).mockResolvedValue(statusWith([rule('R1')]));
	render(AdminSecurityRulesPanel);
	await fireEvent.click(await screen.findByTestId('security-rule-disable-acme-R1'));
	await fireEvent.click(screen.getByTestId('security-rule-dialog-confirm'));
	expect(await screen.findByTestId('security-rule-dialog-error')).toBeTruthy();
	expect(setRuleOverride).not.toHaveBeenCalled();
});

// ui-conventions: a dialog's errors stay in the dialog. A regression that
// moved this to `ui.notify` would fire the toast behind the backdrop.
it('reports a failed override inside the dialog, not as a toast', async () => {
	m(getSecurityRules).mockResolvedValue(statusWith([rule('R1')]));
	m(setRuleOverride).mockRejectedValue(new Error('rule "R1" is not in the current bundle'));
	render(AdminSecurityRulesPanel);
	await fireEvent.click(await screen.findByTestId('security-rule-log-acme-R1'));
	await fireEvent.input(screen.getByTestId('security-rule-reason'), {
		target: { value: 'false positive on sync' }
	});
	await fireEvent.click(screen.getByTestId('security-rule-dialog-confirm'));

	await waitFor(() =>
		expect(setRuleOverride).toHaveBeenCalledWith('acme', 'R1', 'log', 'false positive on sync')
	);
	const err = await screen.findByTestId('security-rule-dialog-error');
	expect(err.textContent).toContain('not in the current bundle');
	expect(ui.notify).not.toHaveBeenCalled();
});

it('re-enabling clears the override and reloads', async () => {
	m(getSecurityRules).mockResolvedValue(
		statusWith(
			[rule('OFF', { status: 'disabled' })],
			[
				{
					feed: 'acme',
					rule_id: 'OFF',
					revision: 2,
					state: 'disabled',
					reason: 'x',
					set_by: 'u1',
					set_at: new Date().toISOString()
				}
			]
		)
	);
	m(clearRuleOverride).mockResolvedValue(undefined);
	render(AdminSecurityRulesPanel);
	await fireEvent.click(await screen.findByTestId('security-rule-reenable-acme-OFF'));
	await waitFor(() => expect(clearRuleOverride).toHaveBeenCalledWith('acme', 'OFF'));
	await waitFor(() => expect(getSecurityRules).toHaveBeenCalledTimes(2));
});
