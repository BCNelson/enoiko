//! The one walk. `record` and `verify` both call `collect`, which is what
//! stops a recorded expectation from describing something the checker no
//! longer looks at.
//!
//! Everything here goes through the public API, deliberately. A blob can be
//! byte-perfect on disk while a migration broke the row pointing at it, so
//! verifying the store directly would pass while the product is broken.

use std::collections::BTreeMap;

use quick_xml::Reader;
use quick_xml::events::Event;
use reqwest::blocking::Client;
use reqwest::{Method, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::model::{
    AuthzCase, BehaviouralFact, CollectionFact, ConsistencyFact, DriveFact, FileFact, FolderFact,
    GrantFact, GroupFact, Keyed, Observation, Postgres, ShareFact,
};

pub type Fallible<T> = Result<T, String>;

/// A booted instance, and the credentials to read it with.
pub struct Instance {
    client: Client,
    base: String,
    token: String,
}

/// How a DAV surface wants to be authenticated.
///
/// The two are NOT interchangeable, which cost a debugging cycle: native
/// `/webdav` takes the ordinary session token (`webdav_etag_cross_check.hurl`
/// drives it with `Authorization: Bearer`), while every NextCloud test uses
/// hurl's `[BasicAuth]`. Getting it wrong yields a refusal that
/// `propfind_etag` reports as "cannot address this path" — indistinguishable
/// from the legitimate shared-drive case, so the check silently passes.
///
/// Named rather than a bool so neither call site can read as the other.
#[derive(Debug, Clone, Copy)]
enum DavAuth<'a> {
    Bearer,
    /// NextCloud wants Basic with an APP PASSWORD — the account password is
    /// refused with a 401 — and a COMPOSITE username, `<user>~<drive-root-id>`.
    /// Both are required: the account password alone, or the bare username,
    /// each yield 401, which `propfind_etag` reports as an unaddressable path.
    Basic {
        user: &'a str,
        pass: &'a str,
    },
}

/// What the DAV surfaces need in order to address a file.
///
/// `None` for a shared drive: `/webdav/<path>` and
/// `/remote.php/dav/files/<user>/<path>` are both rooted at the caller's
/// personal drive, and mounting other drives at the DAV root is deferred.
struct DavContext {
    /// Stripped from the REST path to make it drive-relative.
    drive_name: String,
    /// The composite Basic username NextCloud expects, already assembled.
    nc_user: String,
    nc_pass: String,
}

impl Instance {
    pub fn login(base: &str, user: &str, pass: &str) -> Fallible<Self> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| format!("building http client: {e}"))?;

        let body = serde_json::json!({ "username": user, "password": pass });
        let res = client
            .post(format!("{base}/api/auth/login"))
            .json(&body)
            .send()
            .map_err(|e| format!("login request: {e}"))?;

        let status = res.status();
        let text = res.text().unwrap_or_default();
        if status != StatusCode::OK {
            return Err(format!("login as {user} failed: HTTP {status} — {text}"));
        }
        let parsed: Value =
            serde_json::from_str(&text).map_err(|e| format!("login response not JSON: {e}"))?;
        let token = parsed
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("login response has no access_token: {text}"))?
            .to_string();

        Ok(Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            token,
        })
    }

    fn get_json(&self, path: &str) -> Fallible<Value> {
        let res = self
            .client
            .get(format!("{}{}", self.base, path))
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| format!("GET {path}: {e}"))?;
        let status = res.status();
        let text = res.text().unwrap_or_default();
        if status != StatusCode::OK {
            return Err(format!("GET {path}: HTTP {status} — {text}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("GET {path}: not JSON: {e}"))
    }

    /// Download a file through the REST surface and return its bytes plus the
    /// `ETag` header, which is the value the other two surfaces must match.
    fn download(&self, file_id: &str) -> Fallible<(Vec<u8>, Option<String>)> {
        let res = self
            .client
            .get(format!("{}/api/files/{}", self.base, file_id))
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| format!("download {file_id}: {e}"))?;
        if res.status() != StatusCode::OK {
            return Err(format!("download {file_id}: HTTP {}", res.status()));
        }
        let etag = res
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(unquote);
        let bytes = res
            .bytes()
            .map_err(|e| format!("reading {file_id}: {e}"))?
            .to_vec();
        Ok((bytes, etag))
    }

    /// `d:getetag` from a PROPFIND, or `None` when the surface cannot serve
    /// that path at all.
    ///
    /// `None` is a legitimate answer rather than an error: `/webdav/<path>` is
    /// rooted at the caller's personal drive, so a file living in a SHARED
    /// drive is not addressable there — mounting drives at the DAV root is
    /// deferred (`docs/plan/` records it). Recording the absence keeps that
    /// honest, and a surface that STOPS answering still shows up as a change.
    /// Mint an app password, which is the only credential the NextCloud DAV
    /// surface accepts over Basic.
    ///
    /// This writes a row, and does so on BOTH record and verify so the two
    /// stay symmetric. It is the one deliberate mutation in the walk: it
    /// touches no file, folder, drive or grant, so nothing the inventory
    /// observes can move because of it.
    fn mint_app_password(&self) -> Fallible<(String, String)> {
        self.mint_app_password_scoped("upgrade-check (ephemeral)", None)
    }

    /// The same, with an explicit SCOPE ceiling.
    ///
    /// Scopes are fixed at MINT and cannot be widened afterwards, which is
    /// what makes a restricted credential a usable probe at all: whatever the
    /// account may do, the credential may not exceed what is named here. So
    /// the admin who mints `oxicloud:files:ro` is refused the admin surface
    /// THROUGH IT while remaining an admin everywhere else.
    fn mint_app_password_scoped(
        &self,
        label: &str,
        scopes: Option<&str>,
    ) -> Fallible<(String, String)> {
        let mut body = serde_json::json!({ "label": label });
        if let Some(s) = scopes {
            // Space- or comma-separated, per `CreateAppPasswordRequestDto`.
            // Omitting the field is NOT the same as passing none: omitted
            // means the DEFAULT set (files, calendar and contacts at `:rw`,
            // plus `sharing:ro`), which is why a scope probe must always name
            // its ceiling explicitly.
            body["scopes"] = Value::String(s.to_string());
        }

        let res = self
            .client
            .post(format!("{}/api/auth/app-passwords", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .map_err(|e| format!("minting an app password: {e}"))?;

        let status = res.status();
        let text = res.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("minting an app password: HTTP {status} — {text}"));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("app-password response not JSON: {e}"))?;
        let user = v
            .get("username")
            .and_then(Value::as_str)
            .ok_or("app-password response has no username")?;
        let pass = v
            .get("password")
            .and_then(Value::as_str)
            .ok_or("app-password response has no password — it is shown once")?;
        Ok((user.to_string(), pass.to_string()))
    }

    /// What `GET …/thumbnail/preview` answers for this file: status, ETag and
    /// the sha256 of the bytes.
    ///
    /// Recorded for EVERY file, including the ones that have no thumbnail —
    /// `204` is itself the answer, and "this file type stopped being
    /// thumbnailable" is a regression worth seeing. An absent entry therefore
    /// means the probe did not run, never "no thumbnail".
    ///
    /// One size rather than all three: `icon`, `preview` and `large` share a
    /// pipeline, so a second size mostly re-measures the first at triple the
    /// cost. `preview` is the one the grid actually requests.
    ///
    /// This can GENERATE, which makes it the walk's second deliberate
    /// mutation after minting an app password. It is symmetric — record and
    /// verify both do it — and it creates a derived blob the consistency
    /// sweep then audits, which is a feature rather than a hazard: a
    /// thumbnail written with a broken ref-count would now be caught by the
    /// sweep that runs after this.
    fn thumbnail_identity(&self, file_id: &str) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();

        let Ok(res) = self
            .client
            .get(format!("{}/api/files/{}/thumbnail/preview", self.base, file_id))
            .bearer_auth(&self.token)
            .send()
        else {
            return out;
        };

        out.insert("status".to_string(), res.status().as_u16().to_string());
        if let Some(e) = res
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(unquote)
        {
            out.insert("etag".to_string(), e);
        }
        if let Ok(bytes) = res.bytes() {
            // A 204 carries no body; hashing nothing would record the hash of
            // the empty string for every unthumbnailable file, which reads
            // like a real value. Absent is the honest answer.
            if !bytes.is_empty() {
                out.insert("sha256".to_string(), hex(&Sha256::digest(&bytes)));
            }
        }
        out
    }

    fn propfind_etag(&self, path: &str, auth: DavAuth<'_>) -> Option<String> {
        let body = r#"<?xml version="1.0"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:getetag/></d:prop></d:propfind>"#;

        let req = self
            .client
            .request(
                Method::from_bytes(b"PROPFIND").expect("PROPFIND is a valid method name"),
                format!("{}{}", self.base, path),
            )
            .header("Depth", "0")
            .header(reqwest::header::CONTENT_TYPE, "application/xml")
            .body(body);

        let req = match auth {
            DavAuth::Bearer => req.bearer_auth(&self.token),
            DavAuth::Basic { user, pass } => req.basic_auth(user, Some(pass)),
        };

        let res = req.send().ok()?;

        if !res.status().is_success() {
            return None;
        }
        first_getetag(&res.text().ok()?)
    }

    /// Just the status of a request — for authorization probing, where the
    /// body is irrelevant and the code is the whole answer.
    fn status_of(&self, method: Method, path: &str) -> u16 {
        match self
            .client
            .request(method, format!("{}{}", self.base, path))
            .bearer_auth(&self.token)
            .send()
        {
            Ok(r) => r.status().as_u16(),
            // A transport failure is not a refusal, and must not be recorded
            // as one — 0 is reserved for "the probe itself did not complete"
            // so it can never be mistaken for a policy decision.
            Err(_) => 0,
        }
    }

    /// The product auditing itself. Worth more than every per-file assertion:
    /// `deep=true` re-streams every object and recomputes BLAKE3 against the
    /// hash its row is keyed by, which catches right-bytes-under-the-wrong-name
    /// — something a download's sha256 cannot see.
    fn consistency(&self) -> Fallible<ConsistencyFact> {
        let res = self
            .client
            .post(format!(
                "{}/api/admin/jobs/consistency_batch/trigger?deep=true",
                self.base
            ))
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| format!("consistency trigger: {e}"))?;
        let status = res.status();
        let text = res.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("consistency trigger: HTTP {status} — {text}"));
        }
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| format!("consistency response not JSON: {e}"))?;

        let extra = parsed
            .pointer("/outcome/extra")
            .ok_or_else(|| format!("no outcome.extra in consistency response: {text}"))?;
        let per_check = extra
            .get("per_check")
            .and_then(Value::as_object)
            .ok_or_else(|| "no outcome.extra.per_check".to_string())?;

        let mut findings = BTreeMap::new();
        for (name, body) in per_check {
            // `finding_count`, never `outcome == "ok"`: a detector that records
            // findings still reports ok. `list_consistency` reports a bare
            // `count` instead, so both spellings are read.
            let n = body
                .pointer("/extra/finding_count")
                .and_then(Value::as_i64)
                .or_else(|| body.get("count").and_then(Value::as_i64))
                .unwrap_or(0);
            findings.insert(name.clone(), n);
        }

        Ok(ConsistencyFact {
            detector_count: findings.len(),
            findings,
            deep: extra.get("deep").and_then(Value::as_bool).unwrap_or(false),
            errors: extra.get("err").and_then(Value::as_i64).unwrap_or(0),
        })
    }
}

/// Strip the quotes an `ETag` header carries, so the three surfaces are
/// compared on the same spelling.
fn unquote(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("W/")
        .trim_matches('"')
        .to_string()
}

/// Pull the first `getetag` text out of a PROPFIND multistatus.
///
/// Namespace-agnostic on the local name, because the prefix is the server's
/// choice (`d:getetag`, `D:getetag`, `lp1:getetag` from other servers) and
/// pinning one would make this fragile for no benefit.
fn first_getetag(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut inside = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let local = name.local_name();
                if local.as_ref().eq_ignore_ascii_case(b"getetag") {
                    inside = true;
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                if name.local_name().as_ref().eq_ignore_ascii_case(b"getetag") {
                    inside = false;
                }
            }
            Ok(Event::Text(t)) if inside => {
                let raw = t.decode().ok()?.to_string();
                let cleaned = unquote(&raw);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// Mechanisms that must still work, without pinning their exact output.
///
/// Currently one: a simple search still finds a known file. That is
/// deliberately weaker than the strict tier — ranking, scoring and paging may
/// all change across a release, and pinning them would make the suite cry wolf
/// — but "search stopped finding things" is a real regression and nothing else
/// here would notice it.
///
/// It is also what makes the committed `.search-index/` earn its place. Those
/// bytes are a Tantivy index written by the RECORDING binary; without a query
/// against them, the only thing the fixture proved about search was that an
/// existing index does not prevent boot.
fn collect_behavioural(inst: &Instance, files: &[FileFact]) -> Vec<BehaviouralFact> {
    let mut out = Vec::new();

    // Self-configuring rather than hardcoding this fixture's filenames: take
    // the first file whose stem is a plain word, and look for it by name.
    // Files are sorted by id, so the choice is deterministic across runs.
    let probe_file = files.iter().find(|f| {
        let stem = f.name.split('.').next().unwrap_or("");
        stem.len() >= 4 && stem.chars().all(|ch| ch.is_ascii_alphanumeric())
    });

    if let Some(f) = probe_file {
        let stem = f.name.split('.').next().unwrap_or("").to_string();
        // The response envelope has been spelled both `items` and `files`, so
        // the id is looked for ANYWHERE in the body. The question is "did
        // search find it", not "what shape did the answer arrive in" — that
        // belongs to the API suite.
        let found = inst
            .get_json(&format!("/api/search?query={stem}&limit=100"))
            .map(|v| v.to_string().contains(&f.id))
            .unwrap_or(false);

        out.push(BehaviouralFact {
            check: "search_hit".to_string(),
            detail: format!("query={stem} finds {}", f.name),
            ok: found,
        });
    }

    out.extend(collect_credential_scopes(inst, probe_file));
    out.extend(collect_transfer_behaviour(inst, files));
    out
}

/// Two things about SERVING a file that its bytes cannot tell you.
///
/// Every file is already downloaded and its sha256 compared, so a blob that
/// stopped reassembling is caught. These are the paths that stay broken with
/// the bytes perfectly intact:
///
///   * a CONDITIONAL request. `If-None-Match` must still produce 304. The
///     recorded ETag can be identical while the server's COMPARISON changed —
///     quoting, weak-versus-strong, or the header it reads — and every client
///     silently re-downloads everything forever. Nothing about the ETag's
///     value can see that, and the strict tier compares exactly that value.
///
///   * a RANGE request, deliberately across a chunk boundary. A full read
///     walks the manifest from zero; a ranged read has to find the chunk an
///     offset falls in and skip into it. An upgrade that disturbs that
///     arithmetic breaks video seeking and resumable downloads while every
///     full download stays byte-perfect — and this fixture carries a 2.6 MB
///     six-chunk file precisely so there IS a boundary to cross.
///
/// Both are read-only, so they can run during the walk without disturbing the
/// inventory it just recorded.
fn collect_transfer_behaviour(inst: &Instance, files: &[FileFact]) -> Vec<BehaviouralFact> {
    let mut out = Vec::new();

    // The largest file is the multi-chunk one, by construction: `capture.sh`
    // refuses to record a fixture in which nothing has more than one chunk.
    // Taken by size rather than by name so renaming the fixture file cannot
    // quietly turn this into a single-chunk probe.
    let Some(big) = files.iter().max_by_key(|f| f.size) else {
        return out;
    };

    if let Some(etag) = big.etags.get("rest") {
        let status = inst
            .client
            .get(format!("{}/api/files/{}", inst.base, big.id))
            .bearer_auth(&inst.token)
            // Quoted, as HTTP requires — the recorded value is stored
            // unquoted. Sending it bare is the classic way to "prove" 304 is
            // broken when it is the test that is wrong.
            .header(reqwest::header::IF_NONE_MATCH, format!("\"{etag}\""))
            .send()
            .ok()
            .map(|r| r.status());

        out.push(BehaviouralFact {
            check: "conditional_304".to_string(),
            detail: format!("If-None-Match on {}", big.name),
            ok: status == Some(StatusCode::NOT_MODIFIED),
        });

        // The other half. A server that answers 304 to EVERY conditional
        // request passes the check above and serves stale content forever —
        // the worst outcome of the three, because a client that caches a
        // wrong body never asks again. So a STALE validator must still get a
        // fresh body.
        //
        // The bogus value is shaped like an ETag this product emits
        // (`<hash16>-<epoch>`) rather than being obvious nonsense, so a server
        // that rejects malformed validators outright cannot pass by accident.
        let stale = inst
            .client
            .get(format!("{}/api/files/{}", inst.base, big.id))
            .bearer_auth(&inst.token)
            .header(
                reqwest::header::IF_NONE_MATCH,
                "\"0000000000000000-1000000000\"",
            )
            .send()
            .ok()
            .map(|r| r.status());

        out.push(BehaviouralFact {
            check: "conditional_200_on_stale_etag".to_string(),
            detail: format!("stale If-None-Match on {}", big.name),
            ok: stale == Some(StatusCode::OK),
        });
    }

    // A boundary to cross. FastCDC's ceiling is 1 MB, so 768 KiB sits inside
    // the first chunk of any multi-chunk file and the window reaches past it;
    // for this fixture's 770 KB first chunk that straddles the seam exactly.
    // Clamped so a smaller fixture file still produces a legal range.
    let span = 64 * 1024u64;
    if big.size > 768 * 1024 + span {
        let start = 768 * 1024u64;
        let end = start + span - 1;

        let ranged = inst
            .client
            .get(format!("{}/api/files/{}", inst.base, big.id))
            .bearer_auth(&inst.token)
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
            .send()
            .ok();

        // Correct LENGTH and correct BYTES. A server that ignores `Range` and
        // returns the whole file answers 200 with the right bytes at the
        // wrong offset, so the status is checked too; one that returns 206
        // with the file's FIRST bytes passes a length check alone.
        let ok = match ranged {
            Some(r) if r.status() == StatusCode::PARTIAL_CONTENT => {
                let got = r.bytes().map(|b| b.to_vec()).unwrap_or_default();
                match inst.download(&big.id) {
                    Ok((whole, _)) if (end as usize) < whole.len() => {
                        got.len() as u64 == span && got == whole[start as usize..=end as usize]
                    }
                    _ => false,
                }
            }
            _ => false,
        };

        out.push(BehaviouralFact {
            check: "range_across_chunk_boundary".to_string(),
            detail: format!("bytes={start}-{end} of {}", big.name),
            ok,
        });
    }

    out
}

/// Enumerate public links.
///
/// `GET /api/shares` returns the caller's own, which is all this fixture has —
/// every share in it is the admin's, and the checker records as the admin.
fn collect_shares(inst: &Instance) -> Fallible<Vec<ShareFact>> {
    let Ok(listing) = inst.get_json("/api/shares") else {
        // Absent rather than fatal, as for groups and collections: file
        // sharing is a feature flag (`OXICLOUD_ENABLE_FILE_SHARING`), and a
        // disabled feature is not an instance whose shares were lost.
        return Ok(Vec::new());
    };

    // The envelope has been spelled several ways across this API; take
    // whichever array is there rather than pinning a shape the API suite
    // already owns.
    let items = ["items", "shares", "data"]
        .iter()
        .find_map(|k| listing.get(k).and_then(Value::as_array))
        .cloned()
        .or_else(|| listing.as_array().cloned())
        .unwrap_or_default();

    let mut out = Vec::new();
    for s in items {
        let (Some(item_id), Some(token)) = (
            s.get("item_id").and_then(Value::as_str),
            s.get("token").and_then(Value::as_str),
        ) else {
            continue;
        };
        out.push(ShareFact {
            item_id: item_id.to_string(),
            item_type: s
                .get("item_type")
                .and_then(Value::as_str)
                .unwrap_or("file")
                .to_string(),
            // Absent must not read as "no password": a shape change that
            // dropped the field would otherwise silently reclassify a
            // protected link as open, which is the direction that matters.
            has_password: s
                .get("has_password")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            token: token.to_string(),
        });
    }

    out.sort_by_key(|s| s.key());
    Ok(out)
}

/// Resolve the recorded links, which is the half a listing cannot answer.
///
/// A share row can survive a migration perfectly and still not RESOLVE — the
/// token column intact while the lookup, the expiry comparison or the password
/// verifier no longer agrees with it. Three probes, and the protected link
/// needs both of its halves:
///
///   * an open link resolves without a credential;
///   * a protected link REFUSES without the password — the half that fails
///     open, and the one worth the fixture;
///   * and ACCEPTS with it, because a verifier that rejects everything passes
///     the refusal check on its own.
///
/// The password comes from `fixture.vars` by way of `--share-password`, not
/// from the recording: a secret the fixture already publishes on purpose, and
/// the only way to test verification at all.
fn collect_share_behaviour(
    inst: &Instance,
    shares: &[ShareFact],
    share_password: Option<&str>,
) -> Vec<BehaviouralFact> {
    let mut out = Vec::new();

    for s in shares {
        // Anonymous on purpose: a public link that only works for someone
        // already logged in is not a public link. `Instance`'s own client
        // carries a bearer token, so this uses a bare one.
        let anon = reqwest::blocking::Client::new();
        let status = anon
            .get(format!("{}/api/s/{}", inst.base, s.token))
            .send()
            .ok()
            .map(|r| r.status());

        if !s.has_password {
            out.push(BehaviouralFact {
                check: "share_token_resolves".to_string(),
                detail: format!("GET /api/s/{{token}} for {}", s.item_id),
                ok: status.is_some_and(|c| c.is_success()),
            });
            continue;
        }

        out.push(BehaviouralFact {
            check: "share_password_required".to_string(),
            detail: format!("GET /api/s/{{token}} for {} without password", s.item_id),
            // 401 per the spec, but recorded as a verdict: what must not
            // change is that an unauthenticated read is REFUSED. A protected
            // link answering 200 is the failure this exists for.
            ok: status.is_some_and(|c| !c.is_success()),
        });

        let Some(pw) = share_password else {
            // No password supplied: record the refusal half and say nothing
            // about verification, rather than recording a false failure.
            continue;
        };

        let verified = anon
            .post(format!("{}/api/s/{}/verify", inst.base, s.token))
            .json(&serde_json::json!({ "password": pw }))
            .send()
            .ok()
            .map(|r| r.status());

        out.push(BehaviouralFact {
            check: "share_password_verifies".to_string(),
            detail: format!("POST /api/s/{{token}}/verify for {}", s.item_id),
            ok: verified.is_some_and(|c| c.is_success()),
        });
    }

    out
}

/// A credential's SCOPE ceiling — a different axis from a grant, and one the
/// grant matrix cannot see.
///
/// AGENTS.md keeps the two apart deliberately: a GRANT answers "may this
/// caller act on THIS resource", a SCOPE answers "may this KIND of caller
/// reach this surface at all". An upgrade can therefore preserve every grant
/// in `role_grants` and still widen every credential ever minted — every
/// `AuthzCase` here would stay green while an app password handed to a DAV
/// client silently gained the admin API.
///
/// Probed with an app password because scopes are fixed at MINT: the ceiling
/// rides the credential for life, so an admin can mint one that refuses the
/// admin surface through it while they remain an admin by session. Nothing
/// else in this fixture can express "allowed to the account, denied to the
/// credential".
///
/// The endpoint pair is taken from the published policy rather than guessed —
/// `resources/gen/openapi.json` declares `admin:ro` on `GET /api/admin/users`
/// and `files:ro` on `GET /api/files/{id}`, so a credential minted at
/// `files:ro` must be refused the first and allowed the second. BOTH halves
/// matter: a ceiling that refuses everything passes the refusal check on its
/// own, which is the same trap `tests/api/external_users.hurl` pins against.
///
/// Recorded as a verdict rather than a status on purpose. Anti-enumeration
/// does not apply on this axis — a scope denial names no resource, so
/// 401-versus-403 leaks nothing and pinning it belongs to the API suite. What
/// must not change is WHETHER the ceiling holds.
fn collect_credential_scopes(
    inst: &Instance,
    probe_file: Option<&FileFact>,
) -> Vec<BehaviouralFact> {
    let mut out = Vec::new();

    let Some(f) = probe_file else {
        return out;
    };

    // `files:ro` alone: no admin, and deliberately not the default set.
    let Ok((user, pass)) =
        inst.mint_app_password_scoped("upgrade-check scope probe", Some("oxicloud:files:ro"))
    else {
        // Absent rather than fatal, matching groups and collections: an
        // instance that cannot mint app passwords is a different failure, and
        // the DAV probes in this same walk already report it.
        return out;
    };

    let basic = |path: &str| -> Option<reqwest::StatusCode> {
        inst.client
            .get(format!("{}{}", inst.base, path))
            .basic_auth(&user, Some(&pass))
            .send()
            .ok()
            .map(|r| r.status())
    };

    // The ceiling HOLDS: admin is refused even though the minting account is
    // an admin.
    let admin = basic("/api/admin/users");
    out.push(BehaviouralFact {
        check: "scope_ceiling_refuses_admin".to_string(),
        detail: "app password at files:ro -> GET /api/admin/users".to_string(),
        ok: admin.is_some_and(|s| !s.is_success()),
    });

    // The ceiling is not simply a wall: what it DOES name still works. Without
    // this half, a credential that authenticated against nothing at all would
    // look perfectly correct.
    let files = basic(&format!("/api/files/{}", f.id));
    out.push(BehaviouralFact {
        check: "scope_ceiling_allows_files".to_string(),
        detail: "app password at files:ro -> GET /api/files/{id}".to_string(),
        ok: files.is_some_and(|s| s.is_success()),
    });

    out
}

/// Enumerate subject groups and expand each one's membership.
///
/// `GET /api/groups` then `/{id}/effective-members` per group. The expansion
/// is what matters: `expand_user` walks members transitively and ADDS
/// `INTERNAL_GROUP_ID`, while the SQL path `storage.caller_group_ids` walks
/// the same tree and does NOT — two implementations of one question, and an
/// upgrade can move either.
fn collect_groups(inst: &Instance) -> Fallible<Vec<GroupFact>> {
    let Ok(listing) = inst.get_json("/api/groups") else {
        // Absent rather than fatal, as for collections: a disabled feature is
        // not the same as an instance with no groups.
        return Ok(Vec::new());
    };

    let items = listing
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::new();
    for g in items {
        let (Some(id), Some(name)) = (
            g.get("id").and_then(Value::as_str),
            g.get("name").and_then(Value::as_str),
        ) else {
            continue;
        };

        let mut effective_members: Vec<String> = inst
            .get_json(&format!("/api/groups/{id}/effective-members"))
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|m| m.as_str().map(str::to_string))
            .collect();
        effective_members.sort();

        out.push(GroupFact {
            id: id.to_string(),
            name: name.to_string(),
            effective_members,
        });
    }

    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Enumerate the resources that are not part of the file tree.
///
/// Each has a plain collection endpoint returning an array with `id` and
/// `name`. Listing them is all that was ever needed to bring their grants into
/// scope — `GET /api/grants?resource_type=` already accepts every kind.
///
/// No READ probe for these: there is no `GET /api/calendars/{id}`, so access
/// cannot be probed with one request the way a file or folder can. Their
/// grants are recorded instead, which covers the data side; probing the engine
/// for them needs a per-kind request shape and is left for later.
fn collect_collections(inst: &Instance) -> Fallible<Vec<CollectionFact>> {
    let mut out = Vec::new();

    for (path, kind) in [
        ("/api/calendars", "calendar"),
        ("/api/address-books", "address_book"),
        ("/api/playlists", "playlist"),
    ] {
        // A disabled feature answers 404 rather than an empty list, and that
        // is not the same as "this instance has none" — so a failure here is
        // reported by leaving the kind absent, not by failing the run.
        let Ok(listing) = inst.get_json(path) else {
            continue;
        };
        for item in listing.as_array().cloned().unwrap_or_default() {
            let (Some(id), Some(name)) = (
                item.get("id").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
            ) else {
                continue;
            };
            out.push(CollectionFact {
                id: id.to_string(),
                kind: kind.to_string(),
                name: name.to_string(),
            });
        }
    }

    out.sort_by(|a, b| (&a.kind, &a.id).cmp(&(&b.kind, &b.id)));
    Ok(out)
}

/// Read the grant rows back for every resource in the inventory.
///
/// `GET /api/grants?resource_type=&resource_id=` per resource, as the admin,
/// who can see them all.
///
/// This endpoint accepts ALL SIX resource kinds — `ResourceTypeDto` is
/// folder, file, drive, calendar, address_book, playlist — so grants on a
/// calendar or playlist are reachable here. What is missing is only the
/// ENUMERATION: `collect` walks drives, folders and files, so nothing hands
/// this function a calendar id to ask about. Widening the walk is all it
/// takes, and needs no API change.
///
/// (`ResourceKind` — File/Folder/Drive — constrains something else entirely:
/// `GET /api/grants/incoming/resources`, the "Shared with me" view that
/// hydrates resource CONTENT, at `grant_handler.rs:975-1025`. A shared
/// calendar cannot appear there, which is a UI gap, not a grants gap.)
fn collect_grants(
    inst: &Instance,
    drives: &[DriveFact],
    folders: &[FolderFact],
    files: &[FileFact],
    collections: &[CollectionFact],
) -> Fallible<Vec<GrantFact>> {
    let mut out = Vec::new();

    let mut targets: Vec<(&str, &str)> = Vec::new();
    for d in drives {
        targets.push(("drive", &d.id));
    }
    for f in folders {
        targets.push(("folder", &f.id));
    }
    for f in files {
        targets.push(("file", &f.id));
    }
    for c in collections {
        targets.push((&c.kind, &c.id));
    }

    for (kind, id) in targets {
        // Not every listed resource is a grantable row. `/api/address-books`
        // includes a SYNTHETIC book with `id: "system"`, and `resource_id` is
        // a UUID, so asking about it is a 400 that aborts the whole walk —
        // which is how this was found. A synthetic resource has no
        // `role_grants` row by construction, so it is recorded in
        // `collections` (its disappearance would still be a finding) and
        // simply not asked about here.
        if !looks_like_uuid(id) {
            continue;
        }
        let listing = inst.get_json(&format!(
            "/api/grants?resource_type={kind}&resource_id={id}"
        ))?;
        for g in listing.as_array().cloned().unwrap_or_default() {
            out.push(GrantFact {
                subject: pair(&g, "subject"),
                resource: pair(&g, "resource"),
                role: g
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                granted_by: g
                    .get("granted_by")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                expires_at: g
                    .get("expires_at")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
    }

    // A grant can be reported under more than one resource it was listed for,
    // so dedupe by identity to keep a re-record stable.
    out.sort_by(|a, b| (&a.subject, &a.resource).cmp(&(&b.subject, &b.resource)));
    out.dedup_by(|a, b| a.subject == b.subject && a.resource == b.resource);
    Ok(out)
}

/// Whether an id is shaped like a UUID, so a synthetic resource id can be
/// told apart from a real row's primary key.
///
/// A shape check, not a parse: this crate deliberately carries no uuid
/// dependency, and the question is only "could this be a row id" — the server
/// is the one that validates.
fn looks_like_uuid(id: &str) -> bool {
    id.len() == 36
        && id.as_bytes().iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// `{"type": "user", "id": "..."}` becomes `user:...`, the spelling
/// `AuthzCase` uses, so a grant and a probe about the same pair read alike.
fn pair(v: &Value, field: &str) -> String {
    let o = v.get(field);
    let t = o
        .and_then(|x| x.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let id = o
        .and_then(|x| x.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    format!("{t}:{id}")
}

/// Probe every subject's READ access to every resource in the instance.
///
/// This is the half that matters. A positive-only suite passes if a regression
/// makes everything world-readable, and the inventory above cannot see a
/// dropped grant at all: the files are still there, still hash correctly, and
/// the wrong people can read them.
///
/// Only READ is probed, deliberately. A `delete` probe that is *allowed*
/// actually deletes, and a `write` probe that is allowed rewrites
/// `content_modified_at` — which is half of the file's ETag, so a mutating
/// probe would corrupt the very observation it is part of. Denial-side
/// probing of mutating verbs is safe (a 403 writes nothing) and belongs in a
/// later pass that runs after the inventory is recorded.
///
/// The status is recorded alongside the verdict because 403 and 404 are not
/// interchangeable: under the anti-enumeration rule a caller who cannot read a
/// resource must not be able to tell it exists, so a denial that starts
/// answering 403 where it answered 404 leaks existence even though access is
/// still correctly refused.
fn collect_authz(
    base: &str,
    subjects: &[(String, String)],
    folders: &[FolderFact],
    files: &[FileFact],
    collections: &[CollectionFact],
) -> Fallible<Vec<AuthzCase>> {
    let mut cases = Vec::new();

    for (user, pass) in subjects {
        let inst = Instance::login(base, user, pass)
            .map_err(|e| format!("authz probe could not log in as {user}: {e}"))?;

        for f in files {
            cases.push(probe(&inst, user, Cap::Read, "file", &f.id));
        }
        for d in folders {
            cases.push(probe(&inst, user, Cap::Read, "folder", &d.id));
        }
        // The synthetic `system` address book is listed but is not a
        // `role_grants` row, so there is nothing for a grant to say about it
        // — but it IS readable or not, and that answer is worth recording.
        for c in collections {
            cases.push(probe(&inst, user, Cap::Read, &c.kind, &c.id));
        }

        // Then DELETE, which is what makes the graduated denial visible at
        // all. A read-denial can only ever be a 404, so probing `read` alone
        // records 404 everywhere and the 403-versus-404 distinction — the one
        // AGENTS.md calls load-bearing under the anti-enumeration rule — is
        // untestable by construction.
        //
        // Safe because of what the fixture is, not because DELETE is harmless:
        // `Role::expand` grants Delete to Owner alone, and no probing subject
        // owns anything in the inventory (it holds the ADMIN's drives, which
        // is all `GET /api/drives` returns to the admin). Every one of these
        // is therefore expected to be refused, and `record` treats an `allow`
        // here as a hard error rather than writing it down — a fixture whose
        // own capture deleted something is not a baseline.
        //
        // Ordered after the reads so the inventory is already recorded, and
        // before the consistency sweep so an unexpected deletion still shows
        // up there too.
        for f in files {
            cases.push(probe(&inst, user, Cap::Delete, "file", &f.id));
        }
        for d in folders {
            cases.push(probe(&inst, user, Cap::Delete, "folder", &d.id));
        }
        // Safe for the same reason: `commenter` and `contributor` do not
        // include Delete — only Owner does — and the admin owns all three.
        //
        // Synthetic resources are skipped, as they are for grants: the
        // `system` address book answers DELETE with 405 because it has no
        // DELETE at all, which is a statement about the endpoint and not
        // about the caller. READ is still probed for it — "can this caller
        // see the system book" is a real question with a real answer.
        for c in collections {
            if !looks_like_uuid(&c.id) {
                continue;
            }
            cases.push(probe(&inst, user, Cap::Delete, &c.kind, &c.id));
        }
    }

    // Deterministic, so a re-record is a reviewable diff rather than a
    // reshuffle of the same facts.
    cases.sort_by(|a, b| (&a.subject, &a.op, &a.resource).cmp(&(&b.subject, &b.op, &b.resource)));
    Ok(cases)
}

/// A capability, named rather than stringly-typed at the callsite, and mapped
/// to the HTTP verb that exercises it.
///
/// Capabilities rather than role names on purpose: a `GrantRole`/`DriveRole`
/// rename is legitimate and must not break a fixture.
#[derive(Debug, Clone, Copy)]
enum Cap {
    Read,
    Delete,
}

impl Cap {
    fn label(self) -> &'static str {
        match self {
            Cap::Read => "read",
            Cap::Delete => "delete",
        }
    }

    fn method(self) -> Method {
        match self {
            Cap::Read => Method::GET,
            Cap::Delete => Method::DELETE,
        }
    }
}

fn probe(inst: &Instance, user: &str, cap: Cap, kind: &str, id: &str) -> AuthzCase {
    // The URL depends on BOTH the capability and the kind, which is not
    // incidental.
    //
    // READ: the three kinds outside the file tree have no
    // `GET /api/<kind>/{id}`, so each reads the sub-resource its grant
    // actually governs — a calendar's events, an address book's contacts.
    // Those are the reads a `commenter` or `contributor` grant exists to
    // permit.
    //
    // DELETE: must target the RESOURCE, never that sub-collection. Reusing
    // the read URL asked `DELETE /api/calendars/{id}/events`, an endpoint
    // with no DELETE at all, and the 405 came back and was recorded as a
    // refusal — a probe that asserted nothing while looking like it did.
    let url = match (cap, kind) {
        (_, "file") => format!("/api/files/{id}"),
        (_, "folder") => format!("/api/folders/{id}"),
        (_, "playlist") => format!("/api/playlists/{id}"),

        (Cap::Read, "calendar") => format!("/api/calendars/{id}/events"),
        (Cap::Delete, "calendar") => format!("/api/calendars/{id}"),

        (Cap::Read, "address_book") => format!("/api/address-books/{id}/contacts"),
        (Cap::Delete, "address_book") => format!("/api/address-books/{id}"),

        (_, other) => unreachable!("no probe URL for resource kind '{other}'"),
    };
    let status = inst.status_of(cap.method(), &url);
    // Anything 2xx is access; everything else is a refusal, recorded with the
    // code so its SHAPE is pinned and not just its direction.
    let allowed = (200..300).contains(&status);
    AuthzCase {
        subject: format!("user:{user}"),
        op: cap.label().to_string(),
        resource: format!("{kind}:{id}"),
        expect: if allowed { "allow" } else { "deny" }.to_string(),
        status: if allowed { None } else { Some(status) },
    }
}

/// Header facts the caller supplies, because this crate speaks HTTP and
/// nothing else: it has no database handle and no `git describe`.
pub struct Provenance {
    pub fixture: String,
    pub recorded_at: String,
    pub product_version: String,
    pub migration_head: String,
    pub postgres: Postgres,
    /// `username:password` pairs whose READ access is probed against every
    /// resource. The fixture seeds these accounts; without them the grants in
    /// it are rows nothing checks.
    pub subjects: Vec<(String, String)>,
    /// The password on the fixture's protected link, from `fixture.vars`.
    ///
    /// `None` records the refusal half only. That is a real degradation rather
    /// than a failure — an older fixture has no protected share to verify —
    /// but it must not be mistaken for the verifier working: a missing check
    /// is recorded as absent, never as green.
    pub share_password: Option<String>,
}

/// Walk the instance: every drive, every folder beneath it, every file in
/// those folders, who can read what, and finally the product's own audit.
pub fn collect(inst: &Instance, prov: Provenance) -> Fallible<Observation> {
    let mut drives = Vec::new();
    let mut folders = Vec::new();
    let mut files = Vec::new();

    let drive_list = inst.get_json("/api/drives")?;
    // One app password for the whole walk. NextCloud's Basic auth accepts
    // nothing else, so without this the `nextcloud` surface is absent from
    // every file — which looks exactly like a surface that is legitimately
    // unreachable. `.ok()` rather than `?` so a build where app passwords are
    // disabled still records the other two surfaces instead of failing.
    let nc_creds = inst.mint_app_password().ok();
    if nc_creds.is_none() {
        eprintln!("  \x1b[1;33m⚠ no app password — the NextCloud surface will be absent\x1b[0m");
    }

    let drive_arr = drive_list
        .as_array()
        .ok_or_else(|| "/api/drives did not return an array".to_string())?;

    for d in drive_arr {
        let id = str_field(d, "id")?;
        let root = str_field(d, "root_folder_id")?;
        let name = str_field(d, "name")?;
        let kind = str_field(d, "kind")?;

        // Which drive, if any, is reachable over DAV.
        //
        // `/webdav/<path>` and `/remote.php/dav/files/<user>/<path>` are both
        // rooted at the caller's PERSONAL drive, so a path has to be made
        // relative to that drive — REST reports `/Personal/docs/a.txt` and the
        // DAV surfaces serve it at `docs/a.txt`. Passing the REST path through
        // unchanged asks for `/webdav/Personal/docs/a.txt`, which does not
        // exist, and every surface silently reads as absent.
        //
        // A SHARED drive has no DAV path at all — mounting drives at the DAV
        // root is deferred — so those files are REST-only by construction.
        let dav = if kind == "personal" {
            // The composite Basic username is `<user>~<drive-root-folder-id>`.
            // Assembled once here, where the root id is in hand.
            nc_creds.as_ref().map(|(nc_user, nc_pass)| DavContext {
                drive_name: name.clone(),
                nc_user: format!("{nc_user}~{root}"),
                nc_pass: nc_pass.clone(),
            })
        } else {
            None
        };

        drives.push(DriveFact {
            id: id.clone(),
            name,
            kind,
            root_folder_id: root.clone(),
        });
        walk_folder(inst, &root, dav.as_ref(), &mut folders, &mut files)?;
    }

    // Deterministic order, so a re-record produces a reviewable diff rather
    // than a reshuffle. The API's order is not promised to be stable.
    drives.sort_by(|a, b| a.id.cmp(&b.id));
    folders.sort_by(|a, b| a.id.cmp(&b.id));
    files.sort_by(|a, b| a.id.cmp(&b.id));

    // After the inventory, so the probes see the same resource set that was
    // just recorded, and before the consistency sweep, which is the last word.
    let groups = collect_groups(inst)?;
    let collections = collect_collections(inst)?;
    let grants = collect_grants(inst, &drives, &folders, &files, &collections)?;
    let authz = collect_authz(&inst.base, &prov.subjects, &folders, &files, &collections)?;

    // Shares before the behavioural probes, which resolve the tokens recorded
    // here. Resolving a token increments `access_count`, which is exactly why
    // that column is not among the recorded fields.
    let shares = collect_shares(inst)?;

    let mut behavioural = collect_behavioural(inst, &files);
    behavioural.extend(collect_share_behaviour(
        inst,
        &shares,
        prov.share_password.as_deref(),
    ));

    let consistency = inst.consistency()?;

    Ok(Observation {
        fixture: prov.fixture,
        recorded_at: prov.recorded_at,
        product_version: prov.product_version,
        migration_head: prov.migration_head,
        postgres: prov.postgres,
        drives,
        folders,
        files,
        consistency,
        groups,
        collections,
        grants,
        shares,
        authz,
        behavioural,
        informational: Vec::new(),
    })
}

fn walk_folder(
    inst: &Instance,
    folder_id: &str,
    dav: Option<&DavContext>,
    folders: &mut Vec<FolderFact>,
    files: &mut Vec<FileFact>,
) -> Fallible<()> {
    // The folder's OWN etag comes from here, not from the parent's listing:
    // `/resources` emits a bare UUID for folder rows, while this carries the
    // `id[..16]-tree_modified_at` form the DAV surfaces serve.
    let folder = inst.get_json(&format!("/api/folders/{folder_id}"))?;
    let path = str_field(&folder, "path").unwrap_or_default();

    let listing = inst.get_json(&format!("/api/folders/{folder_id}/resources?limit=1000"))?;
    let items = listing
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut children = Vec::new();
    let mut subfolders = Vec::new();
    for item in &items {
        let kind = item
            .get("resource_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let res = item.get("resource").cloned().unwrap_or(Value::Null);
        let name = res.get("name").and_then(Value::as_str).unwrap_or_default();
        children.push(name.to_string());
        if kind == "folder"
            && let Some(id) = res.get("id").and_then(Value::as_str)
        {
            subfolders.push(id.to_string());
        }
    }
    children.sort();

    folders.push(FolderFact {
        id: folder_id.to_string(),
        path: path.clone(),
        parent_id: folder
            .get("parent_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        etag: folder
            .get("etag")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        children,
    });

    // Files come from the file listing rather than `/resources`, because the
    // FileDto there carries size, mime and path in one call per folder instead
    // of one per file.
    let in_folder = inst.get_json(&format!("/api/files?folder_id={folder_id}"))?;
    for f in in_folder.as_array().cloned().unwrap_or_default() {
        files.push(collect_file(inst, &f, dav)?);
    }

    for sub in subfolders {
        walk_folder(inst, &sub, dav, folders, files)?;
    }
    Ok(())
}

fn collect_file(inst: &Instance, dto: &Value, dav: Option<&DavContext>) -> Fallible<FileFact> {
    let id = str_field(dto, "id")?;
    let name = str_field(dto, "name")?;
    let path = dto
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let (bytes, rest_etag) = inst.download(&id)?;
    let sha256 = {
        let mut h = Sha256::new();
        h.update(&bytes);
        hex(&h.finalize())
    };

    let mut etags = BTreeMap::new();
    if let Some(e) = rest_etag {
        etags.insert("rest".to_string(), e);
    }
    // All three surfaces read `FileDto::etag`, so they must agree with each
    // other as well as with the recorded value. An absent one means the
    // surface cannot address this path — see `propfind_etag` and `dav_drive`.
    if let Some(rel) = dav_relative(&path, dav.map(|d| d.drive_name.as_str())) {
        // Native WebDAV takes the session token; NextCloud takes Basic. See
        // `DavAuth` — they are not interchangeable, and the wrong one reads as
        // an unreachable surface rather than as an auth failure.
        if let Some(e) = inst.propfind_etag(&format!("/webdav/{rel}"), DavAuth::Bearer) {
            etags.insert("webdav".to_string(), e);
        }
        if let Some(d) = dav
            && let Some(e) = inst.propfind_etag(
                &format!("/remote.php/dav/files/{}/{}", d.nc_user, rel),
                DavAuth::Basic {
                    user: &d.nc_user,
                    pass: &d.nc_pass,
                },
            )
        {
            etags.insert("nextcloud".to_string(), e);
        }
    }

    let thumbnails = inst.thumbnail_identity(&id);

    Ok(FileFact {
        id,
        path,
        name,
        size: dto.get("size").and_then(Value::as_u64).unwrap_or(0),
        mime: dto
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        sha256,
        etags,
        thumbnails,
    })
}

/// A REST path turned into one the DAV surfaces can address, or `None` when
/// they cannot address it at all.
///
/// REST reports `/Personal/docs/a.txt`; both DAV surfaces are rooted at the
/// caller's personal drive and serve it at `docs/a.txt`. Only that drive is
/// reachable, so a shared drive's files yield `None`.
fn dav_relative(path: &str, dav_drive: Option<&str>) -> Option<String> {
    let drive = dav_drive?;
    path.strip_prefix(&format!("/{drive}/"))
        .filter(|rest| !rest.is_empty())
        .map(str::to_string)
}

fn str_field(v: &Value, field: &str) -> Fallible<String> {
    v.get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing string field '{field}' in {v}"))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_and_weak_markers_are_stripped_so_surfaces_compare_equal() {
        assert_eq!(unquote("\"abc-1\""), "abc-1");
        assert_eq!(unquote("W/\"abc-1\""), "abc-1");
        assert_eq!(unquote("  \"abc-1\" "), "abc-1");
        assert_eq!(unquote("abc-1"), "abc-1");
    }

    /// The prefix is the server's choice, so matching on the local name is
    /// what keeps this working across `d:`, `D:` and anything else.
    #[test]
    fn getetag_is_found_whatever_the_namespace_prefix() {
        let native = r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response>
            <d:href>/webdav/a.txt</d:href><d:propstat><d:prop>
            <d:getetag>"0331184a13fc0ac9-1783489231"</d:getetag>
            </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#;
        assert_eq!(
            first_getetag(native).as_deref(),
            Some("0331184a13fc0ac9-1783489231")
        );

        // Spelled out rather than derived by string surgery: replacing "d:"
        // in the document above leaves `xmlns:d=` untouched and produces XML
        // with an UNDECLARED prefix, which would pass this test for the wrong
        // reason. (clippy's no_effect_replace caught that when it was.)
        let upper = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:"><D:response>
            <D:href>/webdav/a.txt</D:href><D:propstat><D:prop>
            <D:getetag>"0331184a13fc0ac9-1783489231"</D:getetag>
            </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#;
        assert_eq!(
            first_getetag(upper).as_deref(),
            Some("0331184a13fc0ac9-1783489231")
        );

        // A server using an entirely different prefix, which is the case the
        // local-name match actually exists for.
        let other = r#"<?xml version="1.0"?><ns0:multistatus xmlns:ns0="DAV:"><ns0:response>
            <ns0:propstat><ns0:prop>
            <ns0:getetag>"0331184a13fc0ac9-1783489231"</ns0:getetag>
            </ns0:prop></ns0:propstat></ns0:response></ns0:multistatus>"#;
        assert_eq!(
            first_getetag(other).as_deref(),
            Some("0331184a13fc0ac9-1783489231")
        );
    }

    /// A 207 that carries no etag must read as "this surface did not answer",
    /// not as an empty etag that then compares unequal to everything.
    #[test]
    fn a_multistatus_without_an_etag_yields_none() {
        let xml = r#"<d:multistatus xmlns:d="DAV:"><d:response>
            <d:href>/webdav/a.txt</d:href><d:propstat><d:prop/>
            <d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response></d:multistatus>"#;
        assert_eq!(first_getetag(xml), None);
        assert_eq!(first_getetag(""), None);
        assert_eq!(first_getetag("not xml at all <<<"), None);
    }

    /// The regression this pins: passing the REST path straight through asked
    /// for `/webdav/Personal/up-home-docs/hello.txt`, which does not exist, so
    /// every file recorded `rest` alone and the cross-surface ETag check —
    /// the whole reason the `etags` map has three keys — silently verified
    /// nothing. It looked exactly like "DAV is correctly unreachable".
    #[test]
    fn a_dav_path_is_relative_to_the_personal_drive_root() {
        assert_eq!(
            dav_relative("/Personal/up-home-docs/hello.txt", Some("Personal")).as_deref(),
            Some("up-home-docs/hello.txt")
        );
        assert_eq!(
            dav_relative("/Personal/a.txt", Some("Personal")).as_deref(),
            Some("a.txt")
        );
    }

    /// A shared drive has no DAV path at all, so `None` here is the correct
    /// answer rather than a failure — and must stay distinguishable from the
    /// bug above, where everything looked like this.
    #[test]
    fn a_shared_drive_file_has_no_dav_path() {
        assert_eq!(dav_relative("/up-team-drive/docs/a.txt", None), None);
        // Nor does the drive root itself, which is a collection, not a file.
        assert_eq!(dav_relative("/Personal/", Some("Personal")), None);
        // A path under a DIFFERENT drive than the DAV-reachable one.
        assert_eq!(dav_relative("/up-team-drive/a.txt", Some("Personal")), None);
    }

    /// `/api/address-books` lists a synthetic book with `id: "system"`, and
    /// `resource_id` is a UUID — asking about it is a 400 that aborted the
    /// whole walk until this guard existed.
    #[test]
    fn a_synthetic_resource_id_is_told_apart_from_a_row_id() {
        assert!(looks_like_uuid("719bde88-f9a1-4ff4-bf2a-f2977a6c6a5b"));
        assert!(!looks_like_uuid("system"));
        assert!(!looks_like_uuid(""));
        // Right length, wrong shape.
        assert!(!looks_like_uuid("719bde88f9a14ff4bf2af2977a6c6a5bxxxx"));
        // Right shape, non-hex payload.
        assert!(!looks_like_uuid("zzzzzzzz-f9a1-4ff4-bf2a-f2977a6c6a5b"));
    }

    #[test]
    fn hex_is_lowercase_and_zero_padded() {
        assert_eq!(hex(&[0x00, 0x0f, 0xff]), "000fff");
    }
}
