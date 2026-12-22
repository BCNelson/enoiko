import { describe, it, expect, vi, beforeEach } from 'vitest';

// Keep the real `ApiError` + `apiErrorFromResponse` — admin wrappers now
// throw `ApiError` via `apiErrorFromResponse`, and the assertions below
// pin the server-message surfacing (via `ApiError.message = body.message`)
// which only works when the real helper is wired in.
vi.mock('$lib/api/client', async () => {
	const actual = await vi.importActual<typeof import('$lib/api/client')>('$lib/api/client');
	return {
		...actual,
		apiFetch: vi.fn(),
		apiJson: vi.fn(),
		withBase: (p: string) => p
	};
});
vi.mock('$lib/api/csrf', () => ({ getCsrfHeaders: () => ({ 'x-csrf-token': 't' }) }));

import { apiFetch, apiJson } from '$lib/api/client';
import * as admin from './admin';

const okRes = (body: unknown = {}) =>
	({ ok: true, status: 200, json: async () => body }) as unknown as Response;
// `apiErrorFromResponse` reads the body via `res.clone().json()`, so the
// error mock must offer a `clone()` returning something with the same
// `json()`. Minimum fidelity to make the real helper work.
const errRes = (status = 400, body: unknown = { message: 'nope' }) => {
	const base = { ok: false, status, statusText: '', url: '/mock', json: async () => body };
	return { ...base, clone: () => base } as unknown as Response;
};

const fetchMock = apiFetch as unknown as ReturnType<typeof vi.fn>;
const jsonMock = apiJson as unknown as ReturnType<typeof vi.fn>;

beforeEach(() => {
	vi.clearAllMocks();
	fetchMock.mockResolvedValue(okRes());
	jsonMock.mockResolvedValue({});
});

describe('admin mutate-based endpoints', () => {
	it('resolve on success and call the expected URL/method', async () => {
		await admin.createUser({
			username: 'u',
			password: 'p',
			email: null,
			role: 'user',
			quota_bytes: 0
		});
		expect(fetchMock).toHaveBeenCalledWith(
			'/api/admin/users',
			expect.objectContaining({ method: 'POST' })
		);
		await admin.setUserRole('1', 'admin');
		await admin.setUserActive('1', false);
		await admin.setUserQuota('1', 100);
		await admin.resetUserPassword('1', 'newpw');
		await admin.deleteUser('1');
		await admin.setRegistrationEnabled(true);
		await admin.saveOidc({ enabled: true });
		await admin.saveStorage({ backend: 'local' });
		await admin.savePluginRetention('id', { retention_days: 30, max_bytes: 100 });
		await admin.clearPluginLogs('id');
		await admin.setPluginEnabled('id', true);
		await admin.deletePlugin('id');
		await admin.migrationAction('start');
		await admin.migrationAction('pause');
		expect(fetchMock).toHaveBeenCalled();
	});

	it('throw the server message on failure', async () => {
		// Post-sweep the wrappers throw `ApiError` via `apiErrorFromResponse`,
		// which pulls `message` (or `error`) out of the normalized
		// `ApiErrorBody` and uses it as the thrown `.message`. So the
		// `rejects.toThrow('conflict')` assertion still holds — just that
		// the thrown value is now an `ApiError` carrying `errorType`,
		// `status`, and `resource` fields the toast layer can use.
		fetchMock.mockResolvedValue(errRes(409, { message: 'conflict', error_type: 'Conflict' }));
		await expect(admin.deleteUser('1')).rejects.toMatchObject({
			name: 'ApiError',
			status: 409,
			errorType: 'Conflict',
			message: 'conflict'
		});
	});

	it('throw a generic ApiError when the error body has none', async () => {
		// Shape-tolerance guard: an empty JSON body (`{}`) still throws
		// an `ApiError` whose `.message` falls through to the constructor's
		// default `API ${status} ${statusText} for ${resource}` format.
		// Pre-sweep the thrown Error read `${method} ${url} failed: ${status}`;
		// post-sweep the ApiError default follows the shared format.
		fetchMock.mockResolvedValue(errRes(500, {}));
		await expect(admin.setUserActive('1', true)).rejects.toMatchObject({
			name: 'ApiError',
			status: 500,
			errorType: undefined
		});
	});
});

describe('admin read endpoints', () => {
	it('call apiJson for the listing/settings reads', async () => {
		await admin.listUsers(25, 0);
		expect(jsonMock).toHaveBeenCalledWith('/api/admin/users?limit=25&offset=0', expect.anything());
		await admin.getDashboard();
		await admin.getSmtpInfo();
		await admin.getOidcSettings();
		await admin.getStorageSettings();
		await admin.getMigration();
		await admin.listPlugins();
		await admin.getPluginLogs('id', { limit: 50, offset: 0 });
		expect(jsonMock).toHaveBeenCalled();
	});

	it('getPluginRetention returns null when the request is not ok', async () => {
		fetchMock.mockResolvedValueOnce(errRes(404, {}));
		await expect(admin.getPluginRetention('id')).resolves.toBeNull();
		fetchMock.mockResolvedValueOnce(okRes({ max_age_days: 7, max_entries: 50 }));
		await expect(admin.getPluginRetention('id')).resolves.toMatchObject({ max_age_days: 7 });
	});
});

describe('admin test/probe endpoints', () => {
	it('sendSmtpTest maps 503 to an unconfigured message', async () => {
		fetchMock.mockResolvedValue({ status: 503, json: async () => ({}) } as unknown as Response);
		await expect(admin.sendSmtpTest('to@x.test')).resolves.toMatchObject({ success: false });
	});

	it('sendSmtpTest returns the parsed result otherwise', async () => {
		fetchMock.mockResolvedValue(okRes({ success: true }));
		await expect(admin.sendSmtpTest('to@x.test')).resolves.toMatchObject({ success: true });
	});

	it('testOidc / testStorage return parsed results', async () => {
		fetchMock.mockResolvedValue(okRes({ success: true }));
		await expect(admin.testOidc('https://idp')).resolves.toBeTruthy();
		fetchMock.mockResolvedValue(okRes({ connected: true }));
		await expect(admin.testStorage({ backend: 's3' })).resolves.toMatchObject({ connected: true });
	});

	// verifyMigration retired in slice 7 of docs/plan/storage-multi-entry.md.
	// Superseded by `POST /api/admin/jobs/blobs_consistency/trigger?storage=<name>`.

	it('installPlugin posts a FormData bundle', async () => {
		fetchMock.mockResolvedValue(okRes({ id: 'com.example.hello' }));
		const file = new File([new Uint8Array([1, 2, 3])], 'p.zip', { type: 'application/zip' });
		await admin.installPlugin(file);
		expect(fetchMock).toHaveBeenCalledWith(
			'/api/admin/plugins',
			expect.objectContaining({ method: 'POST' })
		);
	});
});

describe('plugin permission endpoints', () => {
	function lastCall(): [string, RequestInit] {
		const calls = fetchMock.mock.calls;
		return calls[calls.length - 1] as [string, RequestInit];
	}

	it('grants one permission by name, in the path', async () => {
		fetchMock.mockResolvedValueOnce(okRes({ id: 'p' }));
		await admin.setPluginPermission('com.x/y', 'test.echo', true);
		const [url, init] = lastCall();
		expect(url).toBe('/api/admin/plugins/com.x%2Fy/permissions/test.echo');
		expect(init.method).toBe('PUT');
		expect(JSON.parse(String(init.body))).toEqual({ granted: true });
	});

	it('approves with exactly the chosen grants, and an empty list grants nothing', async () => {
		// The server denies every new permission not in `grant`; sending the
		// wrong key, or omitting it, must never read as "grant all".
		fetchMock.mockResolvedValueOnce(okRes({ id: 'p' }));
		await admin.approvePluginUpgrade('p', []);
		const [url, init] = lastCall();
		expect(url).toBe('/api/admin/plugins/p/upgrade/approve');
		expect(init.method).toBe('POST');
		expect(JSON.parse(String(init.body))).toEqual({ grant: [] });
	});

	it('clears the upgrade mode with an explicit null', async () => {
		fetchMock.mockResolvedValueOnce(okRes({ id: 'p' }));
		await admin.setPluginUpgradeMode('p', null);
		const [url, init] = lastCall();
		expect(url).toBe('/api/admin/plugins/p/upgrade-mode');
		expect(JSON.parse(String(init.body))).toEqual({ mode: null });
	});

	it('rejects a held upgrade with no body', async () => {
		fetchMock.mockResolvedValueOnce(okRes({ id: 'p' }));
		await admin.rejectPluginUpgrade('p');
		const [url, init] = lastCall();
		expect(url).toBe('/api/admin/plugins/p/upgrade/reject');
		expect(init.body).toBeUndefined();
	});

	// Step 5: `null` is how an override is dropped (and a setting returned to
	// its default). A wrapper that filtered nulls out, or sent `undefined`
	// (which JSON.stringify drops), would make "reset" a silent no-op.
	it('sends a dropped limit override as an explicit null', async () => {
		fetchMock.mockResolvedValueOnce(okRes({ id: 'p' }));
		await admin.setPluginLimits('p', { run_fuel: 5, max_inflight: null });
		const [url, init] = lastCall();
		expect(url).toBe('/api/admin/plugins/p/limits');
		expect(init.method).toBe('PUT');
		expect(JSON.parse(String(init.body))).toEqual({
			limits: { run_fuel: 5, max_inflight: null }
		});
	});

	it('sends settings under `settings`, nulls included', async () => {
		fetchMock.mockResolvedValueOnce(okRes({ id: 'p' }));
		await admin.setPluginSettings('p', { links: 'keep', who: null });
		const [url, init] = lastCall();
		expect(url).toBe('/api/admin/plugins/p/settings');
		expect(JSON.parse(String(init.body))).toEqual({ settings: { links: 'keep', who: null } });
	});
});
