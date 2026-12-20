//! What an instance looks like, and how two looks differ.
//!
//! One `Observation` is everything the checker can see through the API.
//! `record` serialises it; `verify` collects a fresh one and diffs it against
//! the recorded one. Both go through the same `collect()`, so the two halves
//! cannot drift apart — which is the failure this crate exists to prevent, and
//! the one that produced several bugs in the backup suite when expectations
//! were hand-written.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Everything observable about one instance, at one moment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    /// Which fixture this describes, e.g. `fixture1-plain`.
    pub fixture: String,
    /// RFC 3339, supplied by the caller — the shell already knows the date and
    /// this crate would need a date library to agree with it.
    pub recorded_at: String,
    /// `git describe` of the binary that recorded it, for provenance.
    pub product_version: String,
    /// The schema version the recording instance had applied.
    pub migration_head: String,
    pub postgres: Postgres,

    pub drives: Vec<DriveFact>,
    pub folders: Vec<FolderFact>,
    pub files: Vec<FileFact>,
    pub consistency: ConsistencyFact,

    /// Subject groups and their expanded membership. Empty in a fixture
    /// recorded before this field existed — "not verifiable", never "no
    /// groups".
    #[serde(default)]
    pub groups: Vec<GroupFact>,

    /// Calendars, address books and playlists. Empty in a fixture recorded
    /// before this field existed, which must read as "not verifiable".
    #[serde(default)]
    pub collections: Vec<CollectionFact>,

    /// The grant rows themselves. Empty in a fixture recorded before this
    /// field existed, which must read as "not verifiable", never "no grants".
    #[serde(default)]
    pub grants: Vec<GrantFact>,

    /// Public links. Empty in a fixture recorded before this field existed —
    /// "not verifiable", never "no shares".
    #[serde(default)]
    pub shares: Vec<ShareFact>,

    /// Phases 2 and 4. Present and empty rather than absent, so a fixture
    /// recorded today parses against a checker that has grown them.
    #[serde(default)]
    pub authz: Vec<AuthzCase>,
    #[serde(default)]
    pub behavioural: Vec<BehaviouralFact>,
    #[serde(default)]
    pub informational: Vec<serde_json::Value>,
}

/// The Postgres a dump came from.
///
/// Supplied by the caller, because this crate deliberately has no database
/// dependency — it speaks HTTP and nothing else. `Option` because absent must
/// mean *not verifiable*, never *broken*: a fixture recorded before this field
/// existed still has to replay.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Postgres {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_version_num: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub major: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveFact {
    pub id: String,
    pub name: String,
    pub kind: String,
    /// Not an owner: `storage.drives` has no owner column, since drive
    /// ownership is a `role_grants` row with `resource_type = 'drive'`. The
    /// root folder is the stable structural fact, and a drive whose root moved
    /// has had something drastic happen to it.
    pub root_folder_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderFact {
    pub id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The DAV-shaped ETag — `id[..16]-tree_modified_at`. Pinned, but only
    /// because capture waits for `storage.tree_etag_dirty` to drain; the first
    /// flush after a boot would otherwise bump it for no reason.
    pub etag: String,
    /// Names, sorted. A child that appears or vanishes is the finding.
    pub children: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileFact {
    pub id: String,
    pub path: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    /// Of the DOWNLOADED bytes, not the stored `blob_hash`. They should agree;
    /// the point is to exercise the serving path, since a blob can be
    /// byte-perfect on disk while a migration broke the row pointing at it.
    pub sha256: String,
    /// Keyed by surface: `rest`, `webdav`, `nextcloud`. All three read
    /// `FileDto::etag`, so they must agree with each other as well as with the
    /// recorded value — a divergence between surfaces is its own regression.
    pub etags: BTreeMap<String, String>,

    /// What `GET …/thumbnail/{size}` answers: its status, its ETag and the
    /// sha256 of the bytes it served.
    ///
    /// A derived artefact needs no fixture of its own to be checkable — the
    /// question is whether the SAME source still yields the SAME thumbnail.
    /// The ETag is `ThumbnailService::thumbnail_content_id`, which is an
    /// uploaded preview's own hash, else a derived thumbnail's own hash, else
    /// a source-keyed form, so a change in it means either the derivation or
    /// the pipeline's output moved. The body hash catches the case the ETag
    /// cannot: identical identity, different bytes.
    ///
    /// Empty in a fixture recorded before this field existed — "not
    /// verifiable", never "no thumbnails".
    #[serde(default)]
    pub thumbnails: BTreeMap<String, String>,
}

/// The product's own audit of itself: `consistency_batch?deep=true`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsistencyFact {
    /// Detector name → findings. Every one must be zero.
    pub findings: BTreeMap<String, i64>,
    /// How many detectors ran. A forcing function: adding one must fail the
    /// suite until someone decides what it should say about an upgrade.
    pub detector_count: usize,
    pub deep: bool,
    pub errors: i64,
}

/// A mechanism that must still work, whose exact output may legitimately
/// move.
///
/// The difference from the strict tier is the point: `search_hit` asserts that
/// a known query still finds a known file, NOT that the result set is
/// identical. Ranking, scoring and paging are all free to change across a
/// release; "search stopped finding things" is not.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BehaviouralFact {
    /// `search_hit`, and more to come.
    pub check: String,
    /// What was asked, in a form a human can re-run.
    pub detail: String,
    pub ok: bool,
}

/// A subject group, with its membership already expanded.
///
/// `effective_members` is the EXPANSION, not the direct member list, which is
/// the only form that can catch nesting quietly ceasing to resolve: a group
/// whose own members are intact while the transitive walk stops returning
/// them looks perfectly healthy from the membership table.
///
/// Recorded as data alongside the probe that tests the same thing through the
/// engine. A grant to a group that stopped expanding denies access exactly as
/// a correctly-refused user does, so the probe alone cannot tell the two
/// apart; this names which group lost whom.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupFact {
    pub id: String,
    pub name: String,
    /// User ids, sorted.
    pub effective_members: Vec<String>,
}

/// A calendar, address book or playlist — a resource OUTSIDE the file tree.
///
/// These have no drive and no ltree cascade: `check_inner` resolves them by a
/// direct `role_grants` lookup rather than through `drive_of`, and their Owner
/// is an explicitly seeded grant. Recorded so that one vanishing, or being
/// renamed, is a finding — and so `collect_grants` has an id to ask about,
/// which is the only thing that was ever missing for their grants.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionFact {
    pub id: String,
    /// `calendar`, `address_book` or `playlist` — the `ResourceTypeDto`
    /// spelling, so it matches what a grant reports.
    pub kind: String,
    pub name: String,
}

/// A public link, as `GET /api/shares` reports it.
///
/// Until now the seed created one "so `storage.shares` is populated" and
/// NOTHING read it back, so a migration could have dropped every share row
/// with the suite still green. A public link is also the one grant-like thing
/// that survives independently of `role_grants`: it is a token, not a subject,
/// so none of the `AuthzCase` probes reach it.
///
/// `token` is compared as a FIELD rather than used as the key, deliberately. A
/// migration that regenerates tokens breaks every link an operator has ever
/// pasted into an email, while leaving the share rows perfectly intact — keyed
/// by token that reads as "one share vanished, another appeared", which is
/// exactly the wrong story. Keyed by what the share is ABOUT, it reads as
/// "this share's token changed".
///
/// `access_count` and `download_count` are deliberately NOT recorded. The
/// checker resolves these tokens as part of its own behavioural probes, so
/// pinning either would make the fixture invalidate itself on every run — the
/// counter would differ from the recording simply because the check ran.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareFact {
    /// What is shared. Stable across an upgrade, so it keys the row.
    pub item_id: String,
    pub item_type: String,
    /// Whether a password is required. Part of the key: the fixture holds one
    /// protected and one open link on purpose, and they must not be confused
    /// for each other if one of them disappears.
    pub has_password: bool,
    /// The token itself, so a replay can resolve the link without guessing,
    /// and so a regenerated token is visible as a change.
    pub token: String,
}

/// A grant row, as the API reports it.
///
/// Complementary to `AuthzCase`, not a substitute: a probe tests the ENGINE
/// (a change to `Role::expand`, the ltree cascade or group expansion moves an
/// answer with every row untouched), while this tests the DATA (a migration
/// that drops or mangles rows) and names the grant rather than its
/// consequence. A listing also reaches grants a probe cannot, since the probes
/// only enumerate files and folders.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrantFact {
    /// `user:<uuid>`, `group:<uuid>`, `token:<uuid>`.
    pub subject: String,
    /// `folder:<uuid>`, `file:<uuid>`, `drive:<uuid>`.
    pub resource: String,
    pub role: String,
    /// The sharer, not the authorized party.
    pub granted_by: String,
    /// Recorded even though every grant in the fixture is permanent: a grant
    /// that ACQUIRES an expiry is a real finding, and `None` cannot go stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthzCase {
    /// `user:pb-bob`, `visitor`, `token:<share>` — a subject, not a credential.
    pub subject: String,
    /// A capability, never a role name: `read`, `write`, `share`, `delete`,
    /// `manage`. A `GrantRole`/`DriveRole` rename is legitimate and must not
    /// break a fixture.
    pub op: String,
    /// `file:<id>`, `folder:<id>`, `drive:<id>`.
    pub resource: String,
    /// `allow` or `deny`.
    pub expect: String,
    /// The status that denial must produce. 403 versus 404 is load-bearing
    /// under the anti-enumeration rule, so a denial that starts answering 403
    /// where it answered 404 leaks existence even though access is still
    /// correctly refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

// ─────────────────────────── differences ───────────────────────────

/// `Behavioural` and `Informational` are constructed only by the tests until
/// phase 4 builds those tiers (`docs/plan/upgrade-safety.md` § Phases). They
/// are declared now rather than added later because `fails()` is a total match
/// over the tier set, and a tier added after the fact is a tier someone has to
/// remember to classify — the same reason the repo's feature-gated test
/// modules carry this attribute.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Byte-equal or it is a failure.
    Strict,
    /// An authorization answer changed.
    Authz,
    /// A mechanism stopped working, though its value may legitimately move.
    Behavioural,
    /// Reported, never failed.
    Informational,
}

impl Tier {
    /// Whether a difference in this tier fails the run. Informational exists
    /// precisely so that "this number moved" can be reported without teaching
    /// everyone to ignore a red suite.
    pub fn fails(self) -> bool {
        !matches!(self, Tier::Informational)
    }

    pub fn label(self) -> &'static str {
        match self {
            Tier::Strict => "strict",
            Tier::Authz => "authz",
            Tier::Behavioural => "behavioural",
            Tier::Informational => "informational",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// In the instance, not in the fixture.
    Appeared,
    /// In the fixture, not in the instance. The direction that means data
    /// loss, and the one a positive-only suite cannot see.
    Disappeared,
    Changed {
        field: String,
        before: String,
        after: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    pub tier: Tier,
    pub kind: Kind,
    /// What it is about, e.g. `file /Documents/report.pdf`.
    pub subject: String,
}

impl Difference {
    pub fn render(&self) -> String {
        match &self.kind {
            Kind::Appeared => format!("APPEARED    {}", self.subject),
            Kind::Disappeared => format!("DISAPPEARED {}", self.subject),
            Kind::Changed {
                field,
                before,
                after,
            } => format!(
                "CHANGED     {} · {}\n                 was: {}\n                 now: {}",
                self.subject, field, before, after
            ),
        }
    }
}

/// A fact that can be compared to another of its kind.
///
/// One implementation per fact type, one diff for all of them: the set
/// comparison that produces APPEARED and DISAPPEARED is identical whether the
/// rows are files, folders or drives, and writing it three times is how the
/// three slowly stop agreeing.
pub trait Keyed {
    /// Stable across a dump and restore. Ids are, which is why a rename and an
    /// id change are different findings rather than one confusing one.
    fn key(&self) -> String;
    /// How to describe it in a message.
    fn subject(&self) -> String;
    /// Field name → value, compared pairwise when the key matches.
    fn fields(&self) -> Vec<(&'static str, String)>;
}

impl Keyed for DriveFact {
    fn key(&self) -> String {
        self.id.clone()
    }
    fn subject(&self) -> String {
        format!("drive {} ({})", self.name, self.id)
    }
    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("name", self.name.clone()),
            ("kind", self.kind.clone()),
            ("root_folder_id", self.root_folder_id.clone()),
        ]
    }
}

impl Keyed for BehaviouralFact {
    fn key(&self) -> String {
        format!("{}|{}", self.check, self.detail)
    }
    fn subject(&self) -> String {
        format!("{} ({})", self.check, self.detail)
    }
    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![("ok", self.ok.to_string())]
    }
}

impl Keyed for GroupFact {
    fn key(&self) -> String {
        self.id.clone()
    }
    fn subject(&self) -> String {
        format!("group {} ({})", self.name, self.id)
    }
    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("name", self.name.clone()),
            // Joined rather than compared element-wise so the report shows
            // WHO was lost, not merely that the count moved.
            ("effective_members", self.effective_members.join(", ")),
        ]
    }
}

impl Keyed for CollectionFact {
    fn key(&self) -> String {
        self.id.clone()
    }
    fn subject(&self) -> String {
        format!("{} {} ({})", self.kind, self.name, self.id)
    }
    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![("kind", self.kind.clone()), ("name", self.name.clone())]
    }
}

impl Keyed for ShareFact {
    fn key(&self) -> String {
        // Not the token — see the type's doc. A regenerated token must read as
        // a changed field on a surviving share, not as a swap of two.
        format!(
            "{}:{}|{}",
            self.item_type,
            self.item_id,
            if self.has_password { "pw" } else { "open" }
        )
    }
    fn subject(&self) -> String {
        format!(
            "{} share of {} ({})",
            if self.has_password {
                "password-protected"
            } else {
                "public"
            },
            self.item_id,
            self.item_type
        )
    }
    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![("token", self.token.clone())]
    }
}

impl Keyed for GrantFact {
    /// Exactly the row's identity: `storage.role_grants` is UNIQUE on
    /// (subject_type, subject_id, resource_type, resource_id), so one grant
    /// per (subject, resource) and the role is what may have changed.
    fn key(&self) -> String {
        format!("{}|{}", self.subject, self.resource)
    }
    fn subject(&self) -> String {
        format!("grant {} on {}", self.subject, self.resource)
    }
    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("role", self.role.clone()),
            ("granted_by", self.granted_by.clone()),
            (
                "expires_at",
                self.expires_at.clone().unwrap_or_else(|| "none".into()),
            ),
        ]
    }
}

impl Keyed for FolderFact {
    fn key(&self) -> String {
        self.id.clone()
    }
    fn subject(&self) -> String {
        format!("folder {} ({})", self.path, self.id)
    }
    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("path", self.path.clone()),
            ("etag", self.etag.clone()),
            ("children", self.children.join(", ")),
        ]
    }
}

impl Keyed for FileFact {
    fn key(&self) -> String {
        self.id.clone()
    }
    fn subject(&self) -> String {
        format!("file {} ({})", self.path, self.id)
    }
    fn fields(&self) -> Vec<(&'static str, String)> {
        let mut out = vec![
            ("path", self.path.clone()),
            ("name", self.name.clone()),
            ("size", self.size.to_string()),
            ("mime", self.mime.clone()),
            ("sha256", self.sha256.clone()),
        ];
        // Each surface named individually, so a report says WHICH one moved.
        // A single joined string would report "etags changed" and leave the
        // reader to diff three values by eye.
        for surface in ["rest", "webdav", "nextcloud"] {
            let v = self
                .etags
                .get(surface)
                .cloned()
                .unwrap_or_else(|| "<absent>".into());
            out.push((
                match surface {
                    "rest" => "etag:rest",
                    "webdav" => "etag:webdav",
                    _ => "etag:nextcloud",
                },
                v,
            ));
        }
        // Same reasoning, per aspect: "thumbnails changed" would leave the
        // reader to work out whether the identity moved, the bytes moved, or
        // the endpoint stopped answering — three quite different faults.
        for (aspect, field) in [
            ("status", "thumb:status"),
            ("etag", "thumb:etag"),
            ("sha256", "thumb:sha256"),
        ] {
            let v = self
                .thumbnails
                .get(aspect)
                .cloned()
                .unwrap_or_else(|| "<absent>".into());
            out.push((field, v));
        }
        out
    }
}

/// Compare two keyed sets: what vanished, what turned up, what changed.
pub fn diff_keyed<T: Keyed>(before: &[T], after: &[T], tier: Tier) -> Vec<Difference> {
    let mut out = Vec::new();

    let by_key_after: BTreeMap<String, &T> = after.iter().map(|t| (t.key(), t)).collect();
    let by_key_before: BTreeMap<String, &T> = before.iter().map(|t| (t.key(), t)).collect();

    for (key, b) in &by_key_before {
        match by_key_after.get(key) {
            None => out.push(Difference {
                tier,
                kind: Kind::Disappeared,
                subject: b.subject(),
            }),
            Some(a) => {
                for ((name, was), (_, now)) in b.fields().into_iter().zip(a.fields()) {
                    if was != now {
                        out.push(Difference {
                            tier,
                            kind: Kind::Changed {
                                field: name.to_string(),
                                before: was,
                                after: now,
                            },
                            subject: b.subject(),
                        });
                    }
                }
            }
        }
    }

    for (key, a) in &by_key_after {
        if !by_key_before.contains_key(key) {
            out.push(Difference {
                tier,
                kind: Kind::Appeared,
                subject: a.subject(),
            });
        }
    }

    out
}

/// Every difference between a recorded instance and a live one.
pub fn diff(before: &Observation, after: &Observation) -> Vec<Difference> {
    let mut out = Vec::new();
    out.extend(diff_keyed(&before.drives, &after.drives, Tier::Strict));
    out.extend(diff_keyed(&before.folders, &after.folders, Tier::Strict));
    out.extend(diff_keyed(&before.files, &after.files, Tier::Strict));
    // Authz tier: a group that stopped expanding IS an access change.
    out.extend(diff_keyed(&before.groups, &after.groups, Tier::Authz));
    out.extend(diff_keyed(
        &before.collections,
        &after.collections,
        Tier::Strict,
    ));
    out.extend(diff_keyed(&before.grants, &after.grants, Tier::Authz));
    // Authz tier, not Strict: a public link IS an access path, and a token
    // that changed is a link an operator already sent that now 404s.
    out.extend(diff_keyed(&before.shares, &after.shares, Tier::Authz));
    out.extend(diff_keyed(
        &before.behavioural,
        &after.behavioural,
        Tier::Behavioural,
    ));
    out.extend(diff_authz(&before.authz, &after.authz));
    out.extend(diff_consistency(&before.consistency, &after.consistency));
    out.extend(diff_postgres(before, after));
    out.extend(diff_provenance(before, after));
    out
}

/// The three fields that were recorded and never read.
///
/// `fixture`, `migration_head` and `product_version` were written into every
/// expectation and compared by nothing — data shaped like coverage. Two of
/// them deserve a check and the third deserves to be REPORTED, which is what
/// `Tier::Informational` was built for and had never once been used for: no
/// difference anywhere was constructed with it.
///
/// What each one means:
///
///   * `fixture` — the identity of the pair. The scripts match expectation to
///     data by directory, so a mismatch takes a hand-written command, but
///     when it happens every other difference is noise about the wrong
///     subject. STRICT, and worth stopping on.
///
///   * `migration_head` — must never go BACKWARD. Equality is the wrong test:
///     an upgrade applies migrations, so the head advancing is the normal
///     case and comparing for equality would fail every real upgrade. Moving
///     backward is different — the binary predates the fixture, so this is a
///     downgrade, and a suite that cannot validate one should refuse rather
///     than report a hundred differences whose cause is that.
///
///   * `product_version` — changing is the entire point, so it can only ever
///     be informational. Reported because a verify report that does not say
///     which binary it ran is hard to use six months later.
fn diff_provenance(before: &Observation, after: &Observation) -> Vec<Difference> {
    let mut out = Vec::new();

    if !before.fixture.is_empty()
        && !after.fixture.is_empty()
        && before.fixture != after.fixture
    {
        out.push(Difference {
            tier: Tier::Strict,
            kind: Kind::Changed {
                field: "fixture".into(),
                before: before.fixture.clone(),
                after: after.fixture.clone(),
            },
            subject: "the expectation and the data are not a pair".into(),
        });
    }

    // sqlx versions are `YYYYMMDDHHMMSS`, so they order numerically. A
    // non-numeric head (or an absent one) is not comparable and is left alone
    // rather than guessed at.
    match (
        before.migration_head.parse::<u64>(),
        after.migration_head.parse::<u64>(),
    ) {
        (Ok(was), Ok(now)) if now < was => out.push(Difference {
            tier: Tier::Strict,
            kind: Kind::Changed {
                field: "migration head moved BACKWARD".into(),
                before: was.to_string(),
                after: now.to_string(),
            },
            subject: "this binary predates the fixture — a downgrade, not an upgrade".into(),
        }),
        (Ok(was), Ok(now)) if now > was => out.push(Difference {
            tier: Tier::Informational,
            kind: Kind::Changed {
                field: "migration head".into(),
                before: was.to_string(),
                after: now.to_string(),
            },
            subject: "schema advanced".into(),
        }),
        _ => {}
    }

    if before.product_version != after.product_version {
        out.push(Difference {
            tier: Tier::Informational,
            kind: Kind::Changed {
                field: "product version".into(),
                before: before.product_version.clone(),
                after: after.product_version.clone(),
            },
            subject: "binary under test".into(),
        });
    }

    out
}

/// An authorization answer is compared by (subject, op, resource); the verdict
/// and the status are what may have moved.
fn diff_authz(before: &[AuthzCase], after: &[AuthzCase]) -> Vec<Difference> {
    let mut out = Vec::new();
    let key = |c: &AuthzCase| format!("{}|{}|{}", c.subject, c.op, c.resource);
    let after_by: BTreeMap<String, &AuthzCase> = after.iter().map(|c| (key(c), c)).collect();

    for b in before {
        let subject = format!("authz {} {} {}", b.subject, b.op, b.resource);
        match after_by.get(&key(b)) {
            None => out.push(Difference {
                tier: Tier::Authz,
                kind: Kind::Disappeared,
                subject,
            }),
            Some(a) => {
                if a.expect != b.expect {
                    out.push(Difference {
                        tier: Tier::Authz,
                        kind: Kind::Changed {
                            field: "verdict".into(),
                            before: b.expect.clone(),
                            after: a.expect.clone(),
                        },
                        subject: subject.clone(),
                    });
                }
                // A denial that changes shape leaks existence even while still
                // refusing, so the status is pinned as tightly as the verdict.
                if a.status != b.status {
                    out.push(Difference {
                        tier: Tier::Authz,
                        kind: Kind::Changed {
                            field: "status".into(),
                            before: b.status.map(|s| s.to_string()).unwrap_or_default(),
                            after: a.status.map(|s| s.to_string()).unwrap_or_default(),
                        },
                        subject,
                    });
                }
            }
        }
    }
    out
}

/// The product's self-audit is absolute: any finding at all is a failure, and
/// is read from the live instance rather than compared to a recorded number —
/// "it had two findings yesterday too" is not a defence.
fn diff_consistency(before: &ConsistencyFact, now: &ConsistencyFact) -> Vec<Difference> {
    let mut out = Vec::new();

    // Which detectors RAN, compared as a set.
    //
    // A detector that vanished is coverage silently dropping, and is
    // indistinguishable from one that never existed unless the recorded set is
    // compared. One that appeared is not a fault, but it must not land
    // unnoticed either: someone has to decide what it should say about an
    // upgraded instance, which is the whole point of a forcing function.
    //
    // The set, not the count: swapping one detector for another keeps the
    // count identical. An empty recorded set means a fixture predating this
    // field — not verifiable, never broken.
    if !before.findings.is_empty() {
        let was: std::collections::BTreeSet<&String> = before.findings.keys().collect();
        let is: std::collections::BTreeSet<&String> = now.findings.keys().collect();

        for gone in was.difference(&is) {
            out.push(Difference {
                tier: Tier::Strict,
                kind: Kind::Disappeared,
                subject: format!("consistency detector {gone}"),
            });
        }
        for added in is.difference(&was) {
            out.push(Difference {
                tier: Tier::Strict,
                kind: Kind::Appeared,
                subject: format!("consistency detector {added}"),
            });
        }
    }

    for (detector, count) in &now.findings {
        if *count != 0 {
            out.push(Difference {
                tier: Tier::Strict,
                kind: Kind::Changed {
                    field: "finding_count".into(),
                    before: "0".into(),
                    after: count.to_string(),
                },
                subject: format!("consistency {detector}"),
            });
        }
    }
    if now.errors != 0 {
        out.push(Difference {
            tier: Tier::Strict,
            kind: Kind::Changed {
                field: "errors".into(),
                before: "0".into(),
                after: now.errors.to_string(),
            },
            subject: "consistency batch".into(),
        });
    }
    if !now.deep {
        out.push(Difference {
            tier: Tier::Strict,
            kind: Kind::Changed {
                field: "deep".into(),
                before: "true".into(),
                after: "false".into(),
            },
            subject: "consistency batch".into(),
        });
    }
    out
}

/// A major-version mismatch is refused rather than reported, because a
/// cross-version load is a legitimate thing to test but must be CHOSEN.
/// Absent on either side means not verifiable, never broken.
fn diff_postgres(before: &Observation, after: &Observation) -> Vec<Difference> {
    match (before.postgres.major, after.postgres.major) {
        (Some(was), Some(now)) if was != now => vec![Difference {
            tier: Tier::Strict,
            kind: Kind::Changed {
                field: "postgres major".into(),
                before: was.to_string(),
                after: now.to_string(),
            },
            subject: "instance".into(),
        }],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: &str, path: &str, sha: &str) -> FileFact {
        let mut etags = BTreeMap::new();
        etags.insert("rest".to_string(), "aaaa-1".to_string());
        etags.insert("webdav".to_string(), "aaaa-1".to_string());
        etags.insert("nextcloud".to_string(), "aaaa-1".to_string());
        FileFact {
            id: id.into(),
            path: path.into(),
            name: path.rsplit('/').next().unwrap_or(path).into(),
            size: 10,
            mime: "text/plain".into(),
            sha256: sha.into(),
            etags,
            thumbnails: BTreeMap::new(),
        }
    }

    #[test]
    fn an_identical_pair_differs_in_nothing() {
        let a = vec![file("1", "/a.txt", "ff")];
        let b = vec![file("1", "/a.txt", "ff")];
        assert!(diff_keyed(&a, &b, Tier::Strict).is_empty());
    }

    fn share(item: &str, pw: bool, token: &str) -> ShareFact {
        ShareFact {
            item_id: item.to_string(),
            item_type: "file".to_string(),
            has_password: pw,
            token: token.to_string(),
        }
    }

    /// A regenerated token must read as a CHANGED SHARE, not as one share
    /// vanishing and a different one appearing.
    ///
    /// This is why `ShareFact` is keyed by what it shares rather than by its
    /// token. A migration that rebuilds the token column breaks every link an
    /// operator has ever pasted into an email while leaving the rows intact —
    /// and keyed by token, that story arrives as "a share disappeared" next to
    /// "an unrelated share appeared", which reads like two faults and points
    /// at neither.
    #[test]
    fn a_regenerated_token_is_a_changed_share() {
        let before = vec![share("f1", false, "tok-original")];
        let after = vec![share("f1", false, "tok-rebuilt")];
        let d = diff_keyed(&before, &after, Tier::Authz);
        assert_eq!(d.len(), 1, "expected exactly one difference: {d:?}");
        match &d[0].kind {
            Kind::Changed {
                field,
                before,
                after,
            } => {
                assert_eq!(field, "token");
                assert_eq!(before, "tok-original");
                assert_eq!(after, "tok-rebuilt");
            }
            other => panic!("expected the token to read as CHANGED, got {other:?}"),
        }
    }

    /// A protected link losing its password is a share that still EXISTS and
    /// has quietly become public — the direction that leaks.
    ///
    /// `has_password` is part of the key, so this surfaces as a disappearance
    /// plus an appearance rather than a field change. That is the right shape
    /// here and the wrong one for the token: an open link and a protected link
    /// over the same file are genuinely different access paths, not one path
    /// with a changed attribute.
    #[test]
    fn a_protected_share_becoming_open_is_not_silent() {
        let before = vec![share("f1", true, "tok")];
        let after = vec![share("f1", false, "tok")];
        let d = diff_keyed(&before, &after, Tier::Authz);
        assert_eq!(
            d.len(),
            2,
            "expected a disappearance and an appearance: {d:?}"
        );
        assert!(
            d.iter()
                .any(|x| x.kind == Kind::Disappeared && x.subject.contains("password-protected"))
        );
        assert!(
            d.iter()
                .any(|x| x.kind == Kind::Appeared && x.subject.contains("public"))
        );
    }

    /// The direction that means data loss. A positive-only suite — one that
    /// only checks the files it knows about — cannot see this at all.
    #[test]
    fn a_missing_file_is_disappeared() {
        let before = vec![file("1", "/a.txt", "ff"), file("2", "/b.txt", "ee")];
        let after = vec![file("1", "/a.txt", "ff")];
        let d = diff_keyed(&before, &after, Tier::Strict);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, Kind::Disappeared);
        assert!(d[0].subject.contains("/b.txt"));
    }

    /// The other direction, which no per-file assertion can catch: a migration
    /// that resurrects trashed rows adds files nobody asked for.
    #[test]
    fn an_extra_file_is_appeared() {
        let before = vec![file("1", "/a.txt", "ff")];
        let after = vec![file("1", "/a.txt", "ff"), file("9", "/ghost.txt", "dd")];
        let d = diff_keyed(&before, &after, Tier::Strict);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, Kind::Appeared);
        assert!(d[0].subject.contains("/ghost.txt"));
    }

    #[test]
    fn changed_content_names_the_field_and_both_values() {
        let before = vec![file("1", "/a.txt", "ff")];
        let after = vec![file("1", "/a.txt", "00")];
        let d = diff_keyed(&before, &after, Tier::Strict);
        assert_eq!(d.len(), 1);
        match &d[0].kind {
            Kind::Changed {
                field,
                before,
                after,
            } => {
                assert_eq!(field, "sha256");
                assert_eq!(before, "ff");
                assert_eq!(after, "00");
            }
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    /// A rename keeps the id, so it must read as a changed path rather than as
    /// one file vanishing and another appearing — that distinction is the
    /// whole reason the key is the id and the path is a field.
    #[test]
    fn a_rename_is_a_changed_path_not_a_disappearance() {
        let before = vec![file("1", "/a.txt", "ff")];
        let after = vec![file("1", "/renamed.txt", "ff")];
        let d = diff_keyed(&before, &after, Tier::Strict);
        let fields: Vec<_> = d
            .iter()
            .filter_map(|x| match &x.kind {
                Kind::Changed { field, .. } => Some(field.as_str()),
                _ => None,
            })
            .collect();
        assert!(fields.contains(&"path"), "got {fields:?}");
        assert!(!d.iter().any(|x| x.kind == Kind::Disappeared));
    }

    /// Each surface is reported separately. A single joined "etags" field
    /// would say only that something moved, leaving the reader to eyeball
    /// three strings — and WebDAV diverging from REST is its own regression.
    #[test]
    fn a_divergent_webdav_etag_names_that_surface() {
        let before = vec![file("1", "/a.txt", "ff")];
        let mut changed = file("1", "/a.txt", "ff");
        changed.etags.insert("webdav".into(), "bbbb-2".into());
        let d = diff_keyed(&before, &[changed], Tier::Strict);
        assert_eq!(d.len(), 1);
        match &d[0].kind {
            Kind::Changed { field, .. } => assert_eq!(field, "etag:webdav"),
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    /// The failure this field exists for: the group is still there, still
    /// named the same, still has its direct members — and the transitive walk
    /// has quietly stopped returning the nested ones.
    ///
    /// Through the engine that is indistinguishable from a correct refusal:
    /// bob simply loses access, exactly as a user who was never granted
    /// anything would be denied. Only the recorded expansion names WHOM the
    /// group lost.
    #[test]
    fn a_group_that_stopped_expanding_names_who_it_lost() {
        let group = |members: Vec<&str>| GroupFact {
            id: "g1".into(),
            name: "up-team-outer".into(),
            effective_members: members.into_iter().map(str::to_string).collect(),
        };
        let d = diff_keyed(
            &[group(vec!["user:bob", "user:dave"])],
            &[group(vec!["user:dave"])],
            Tier::Authz,
        );
        assert_eq!(d.len(), 1);
        match &d[0].kind {
            Kind::Changed {
                field,
                before,
                after,
            } => {
                assert_eq!(field, "effective_members");
                assert!(before.contains("user:bob"), "got {before}");
                assert!(!after.contains("user:bob"), "got {after}");
            }
            other => panic!("expected Changed, got {other:?}"),
        }
        assert_eq!(d[0].tier, Tier::Authz);
        assert!(d[0].subject.contains("up-team-outer"));
    }

    fn grant(subject: &str, resource: &str, role: &str) -> GrantFact {
        GrantFact {
            subject: subject.into(),
            resource: resource.into(),
            role: role.into(),
            granted_by: "user:admin".into(),
            expires_at: None,
        }
    }

    /// The case Ed asked for directly: read the grants back and compare them.
    /// A dropped row is named as the grant it was, rather than inferred from
    /// whatever access it happened to confer.
    #[test]
    fn a_dropped_grant_is_disappeared_and_named() {
        let before = vec![
            grant("user:bob", "drive:1", "editor"),
            grant("user:carol", "folder:2", "viewer"),
        ];
        let after = vec![grant("user:bob", "drive:1", "editor")];
        let d = diff_keyed(&before, &after, Tier::Authz);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, Kind::Disappeared);
        assert!(d[0].subject.contains("user:carol"), "got {}", d[0].subject);
        assert_eq!(d[0].tier, Tier::Authz);
    }

    /// Silent widening: the row survives, the role does not. A probe would see
    /// this only if some capability's answer happened to move with it.
    #[test]
    fn a_role_quietly_widened_is_reported_as_a_changed_role() {
        let before = vec![grant("user:carol", "folder:2", "viewer")];
        let after = vec![grant("user:carol", "folder:2", "owner")];
        let d = diff_keyed(&before, &after, Tier::Authz);
        assert_eq!(d.len(), 1);
        match &d[0].kind {
            Kind::Changed {
                field,
                before,
                after,
            } => {
                assert_eq!(field, "role");
                assert_eq!(before, "viewer");
                assert_eq!(after, "owner");
            }
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    /// A grant that ACQUIRES an expiry is a finding — the fixture's own grants
    /// are all permanent, so `None` here cannot go stale with the fixture.
    #[test]
    fn a_grant_acquiring_an_expiry_is_reported() {
        let before = vec![grant("user:bob", "drive:1", "editor")];
        let mut dated = grant("user:bob", "drive:1", "editor");
        dated.expires_at = Some("2027-01-01T00:00:00Z".into());
        let d = diff_keyed(&before, &[dated], Tier::Authz);
        assert_eq!(d.len(), 1);
        match &d[0].kind {
            Kind::Changed { field, before, .. } => {
                assert_eq!(field, "expires_at");
                assert_eq!(before, "none");
            }
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    #[test]
    fn an_authz_allow_that_became_a_deny_is_reported() {
        let c = |expect: &str, status: Option<u16>| AuthzCase {
            subject: "user:bob".into(),
            op: "read".into(),
            resource: "file:1".into(),
            expect: expect.into(),
            status,
        };
        let d = diff_authz(&[c("allow", None)], &[c("deny", Some(404))]);
        assert!(d.iter().any(|x| matches!(
            &x.kind,
            Kind::Changed { field, .. } if field == "verdict"
        )));
        assert!(d.iter().all(|x| x.tier == Tier::Authz));
    }

    /// 403 where 404 was returned still refuses access, but tells an attacker
    /// the resource exists. Pinned as tightly as the verdict itself.
    #[test]
    fn a_denial_changing_from_404_to_403_is_reported() {
        let c = |status: u16| AuthzCase {
            subject: "user:carol".into(),
            op: "read".into(),
            resource: "folder:7".into(),
            expect: "deny".into(),
            status: Some(status),
        };
        let d = diff_authz(&[c(404)], &[c(403)]);
        assert_eq!(d.len(), 1);
        match &d[0].kind {
            Kind::Changed {
                field,
                before,
                after,
            } => {
                assert_eq!(field, "status");
                assert_eq!(before, "404");
                assert_eq!(after, "403");
            }
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    /// A recorded side with no detectors — "not verifiable", which is how a
    /// fixture predating the set comparison must read.
    fn empty_consistency() -> ConsistencyFact {
        ConsistencyFact {
            findings: BTreeMap::new(),
            detector_count: 0,
            deep: true,
            errors: 0,
        }
    }

    /// Coverage dropping silently is the case this exists for: nine detectors
    /// become eight, every remaining one reports zero findings, and without
    /// comparing the SET that is indistinguishable from a clean run.
    #[test]
    fn a_detector_that_vanished_is_reported() {
        let with = |names: &[&str]| ConsistencyFact {
            findings: names.iter().map(|n| ((*n).to_string(), 0)).collect(),
            detector_count: names.len(),
            deep: true,
            errors: 0,
        };
        let d = diff_consistency(&with(&["blobs", "backend"]), &with(&["blobs"]));
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, Kind::Disappeared);
        assert!(d[0].subject.contains("backend"), "got {}", d[0].subject);
    }

    /// A new detector is not a fault, but it must not land unnoticed —
    /// somebody has to decide what it should say about an upgraded instance.
    #[test]
    fn a_detector_that_appeared_is_reported_too() {
        let with = |names: &[&str]| ConsistencyFact {
            findings: names.iter().map(|n| ((*n).to_string(), 0)).collect(),
            detector_count: names.len(),
            deep: true,
            errors: 0,
        };
        let d = diff_consistency(&with(&["blobs"]), &with(&["blobs", "encryption"]));
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, Kind::Appeared);
        assert!(d[0].subject.contains("encryption"), "got {}", d[0].subject);
    }

    /// A SWAP keeps the count identical, which is why the set is compared
    /// rather than the number.
    #[test]
    fn a_swapped_detector_is_caught_although_the_count_is_unchanged() {
        let with = |names: &[&str]| ConsistencyFact {
            findings: names.iter().map(|n| ((*n).to_string(), 0)).collect(),
            detector_count: names.len(),
            deep: true,
            errors: 0,
        };
        let d = diff_consistency(&with(&["old_name"]), &with(&["new_name"]));
        assert_eq!(d.len(), 2, "one gone, one arrived: {d:?}");
    }

    #[test]
    fn an_empty_recorded_set_is_not_verifiable_rather_than_broken() {
        let now = ConsistencyFact {
            findings: [("blobs".to_string(), 0)].into_iter().collect(),
            detector_count: 1,
            deep: true,
            errors: 0,
        };
        assert!(diff_consistency(&empty_consistency(), &now).is_empty());
    }

    #[test]
    fn any_consistency_finding_at_all_fails() {
        let mut findings = BTreeMap::new();
        findings.insert("blobs_consistency".to_string(), 0);
        findings.insert("manifests_consistency".to_string(), 3);
        let d = diff_consistency(
            &empty_consistency(),
            &ConsistencyFact {
                findings,
                detector_count: 9,
                deep: true,
                errors: 0,
            },
        );
        assert_eq!(d.len(), 1);
        assert!(d[0].subject.contains("manifests_consistency"));
        assert!(d[0].tier.fails());
    }

    /// `deep=false` means every object was NOT re-hashed, so a green run would
    /// be claiming more than it checked.
    #[test]
    fn a_shallow_sweep_is_itself_a_finding() {
        let d = diff_consistency(
            &empty_consistency(),
            &ConsistencyFact {
                findings: BTreeMap::new(),
                detector_count: 9,
                deep: false,
                errors: 0,
            },
        );
        assert!(d.iter().any(|x| matches!(
            &x.kind,
            Kind::Changed { field, .. } if field == "deep"
        )));
    }

    #[test]
    fn only_informational_differences_are_survivable() {
        assert!(Tier::Strict.fails());
        assert!(Tier::Authz.fails());
        assert!(Tier::Behavioural.fails());
        assert!(!Tier::Informational.fails());
    }

    /// Absent must mean "not verifiable", never "broken" — the same rule the
    /// backup manifest's `blob_hash_sum` follows for bundles recorded before
    /// the field existed.
    /// An Observation carrying nothing but provenance, for the four
    /// `diff_provenance` branches.
    fn prov(fixture: &str, head: &str, version: &str) -> Observation {
        Observation {
            fixture: fixture.into(),
            recorded_at: "now".into(),
            product_version: version.into(),
            migration_head: head.into(),
            postgres: Postgres {
                server_version_num: None,
                major: None,
            },
            drives: vec![],
            folders: vec![],
            files: vec![],
            consistency: ConsistencyFact {
                findings: BTreeMap::new(),
                detector_count: 10,
                deep: true,
                errors: 0,
            },
            groups: vec![],
            collections: vec![],
            grants: vec![],
            shares: vec![],
            authz: vec![],
            behavioural: vec![],
            informational: vec![],
        }
    }

    /// A newer schema is the NORMAL case and must not fail — comparing
    /// migration heads for equality would reject every genuine upgrade, which
    /// is why this field went unchecked for so long.
    #[test]
    fn an_advancing_migration_head_is_informational() {
        let d = diff_provenance(
            &prov("f1", "20261215120000", "v1"),
            &prov("f1", "20261220090000", "v1"),
        );
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].tier, Tier::Informational);
        assert!(!d[0].tier.fails());
    }

    /// Backward is a DOWNGRADE: the binary predates the fixture, so the suite
    /// cannot validate it and should say that rather than emit a hundred
    /// differences whose single cause is this.
    #[test]
    fn a_retreating_migration_head_is_fatal() {
        let d = diff_provenance(
            &prov("f1", "20261220090000", "v1"),
            &prov("f1", "20261215120000", "v1"),
        );
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].tier, Tier::Strict);
        assert!(d[0].tier.fails());
        assert!(d[0].subject.contains("downgrade"));
    }

    /// Replaying one fixture's expectations against another's data makes every
    /// other difference noise about the wrong subject.
    #[test]
    fn a_mismatched_fixture_pair_is_fatal() {
        let d = diff_provenance(
            &prov("fixture1-plain", "20261215120000", "v1"),
            &prov("fixture2-encrypted", "20261215120000", "v1"),
        );
        assert!(d.iter().any(|x| x.tier == Tier::Strict), "{d:?}");
    }

    /// A new binary is the entire point, so it can only ever be reported.
    #[test]
    fn a_changed_product_version_never_fails() {
        let d = diff_provenance(
            &prov("f1", "20261215120000", "v0.10.1"),
            &prov("f1", "20261215120000", "v0.10.2"),
        );
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].tier, Tier::Informational);
        assert!(!d[0].tier.fails());
    }

    #[test]
    fn an_absent_postgres_version_is_not_a_finding() {
        let obs = |major: Option<i64>| Observation {
            fixture: "f".into(),
            recorded_at: "now".into(),
            product_version: "v".into(),
            migration_head: "m".into(),
            postgres: Postgres {
                server_version_num: None,
                major,
            },
            drives: vec![],
            folders: vec![],
            files: vec![],
            consistency: ConsistencyFact {
                findings: BTreeMap::new(),
                detector_count: 9,
                deep: true,
                errors: 0,
            },
            groups: vec![],
            collections: vec![],
            grants: vec![],
            shares: vec![],
            authz: vec![],
            behavioural: vec![],
            informational: vec![],
        };
        assert!(diff_postgres(&obs(None), &obs(Some(16))).is_empty());
        assert!(diff_postgres(&obs(Some(16)), &obs(None)).is_empty());
        assert_eq!(diff_postgres(&obs(Some(13)), &obs(Some(16))).len(), 1);
    }
}
