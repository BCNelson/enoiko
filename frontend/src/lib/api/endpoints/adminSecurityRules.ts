/**
 * Emergency security rules — `/api/admin/security-rules*`. Powers the
 * "Security rules" admin tab.
 *
 * Rules arrive signed from feeds (see
 * `src/infrastructure/services/security_rules/`). The admin can only
 * read their state, override one rule for its current revision, and
 * upload a bundle by hand for an air-gapped install. Authoring a rule is
 * not an admin action: it happens in the feed's own repo, under review.
 */
import { apiErrorFromResponse, apiFetch, apiJson } from '$lib/api/client';
import { getCsrfHeaders } from '$lib/api/csrf';
import type {
	OverrideStateDto,
	SecurityRulesStatus,
	UploadBundleResponse
} from '$lib/api/generated/openapi/types.gen';

const JSON_HEADERS = { 'Content-Type': 'application/json' };

function overridePath(feed: string, ruleId: string): string {
	return `/api/admin/security-rules/${encodeURIComponent(feed)}/rules/${encodeURIComponent(ruleId)}/override`;
}

/** `GET /api/admin/security-rules` — feeds, every rule's status, overrides. */
export function getSecurityRules(): Promise<SecurityRulesStatus> {
	return apiJson<SecurityRulesStatus>('/api/admin/security-rules', {
		credentials: 'same-origin'
	});
}

/**
 * `PUT …/override` — turn one rule off, or down to log-only, for the
 * revision it has now. A later revision is enforced again until reviewed.
 * The reason is required server-side and lands in the audit log.
 */
export async function setRuleOverride(
	feed: string,
	ruleId: string,
	state: OverrideStateDto,
	reason: string
): Promise<void> {
	const res = await apiFetch(overridePath(feed, ruleId), {
		method: 'PUT',
		credentials: 'same-origin',
		headers: { ...JSON_HEADERS, ...getCsrfHeaders() },
		body: JSON.stringify({ state, reason })
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
}

/** `DELETE …/override` — back to the rule's own mode. Idempotent. */
export async function clearRuleOverride(feed: string, ruleId: string): Promise<void> {
	const res = await apiFetch(overridePath(feed, ruleId), {
		method: 'DELETE',
		credentials: 'same-origin',
		headers: getCsrfHeaders()
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
}

/** Base64 of the file's EXACT bytes — the signature covers them, so the
 *  file must never be decoded and re-encoded as text on the way. */
export async function fileToBase64(file: Blob): Promise<string> {
	const bytes = new Uint8Array(await file.arrayBuffer());
	let binary = '';
	// Chunked: spreading a multi-megabyte array into one call overflows
	// the argument limit.
	for (let i = 0; i < bytes.length; i += 0x8000) {
		binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
	}
	return btoa(binary);
}

/**
 * `POST …/{feed}/upload` — the air-gapped path: `bundle.json` and
 * `bundle.json.sig` as files. Same signature, feed-name and serial checks
 * as polling; a refusal is a 400 naming the reason.
 */
export async function uploadBundle(
	feed: string,
	bundle: Blob,
	signature: Blob
): Promise<UploadBundleResponse> {
	const res = await apiFetch(`/api/admin/security-rules/${encodeURIComponent(feed)}/upload`, {
		method: 'POST',
		credentials: 'same-origin',
		headers: { ...JSON_HEADERS, ...getCsrfHeaders() },
		body: JSON.stringify({
			bundle: await fileToBase64(bundle),
			signature: await fileToBase64(signature)
		})
	});
	if (!res.ok) throw await apiErrorFromResponse(res);
	return (await res.json()) as UploadBundleResponse;
}
