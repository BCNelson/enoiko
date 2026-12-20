//! `upgrade-check` — does a new binary still serve the data an old one wrote?
//!
//! Two modes over one walk:
//!
//! ```text
//! upgrade-check record --base-url … --fixture fixture1-plain --out expected.json
//! upgrade-check verify --base-url … --expect expected.json
//! ```
//!
//! `record` runs against a freshly seeded instance and writes what it sees.
//! `verify` runs against an instance booted from a committed fixture by a
//! NEWER binary, collects the same way, and reports every difference.
//!
//! Hurl cannot do this: it has no loops, so "for each of N files assert its
//! hash" and "nothing appeared or disappeared" are inexpressible. Hurl still
//! seeds the scenario, which is sequential and per-case and exactly its
//! strength.
//!
//! See `docs/plan/upgrade-safety.md`.

mod collect;
mod model;

use std::collections::BTreeMap;
use std::process::ExitCode;

use collect::{Instance, Provenance};
use model::{Observation, Postgres};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }

    let mode = args[0].clone();
    let opts = match parse(&args[1..]) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("upgrade-check: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let result = match mode.as_str() {
        "record" => run_record(&opts),
        "verify" => run_verify(&opts),
        other => Err(format!(
            "unknown mode '{other}' — expected record or verify"
        )),
    };

    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("\x1b[1;31mupgrade-check failed:\x1b[0m {e}");
            // 2, not 1: a checker that could not run is a different outcome
            // from a checker that ran and found a difference, and a harness
            // must be able to tell them apart.
            ExitCode::from(2)
        }
    }
}

const USAGE: &str = "\
usage:
  upgrade-check record --base-url URL --user U --password P --fixture NAME
                       --out FILE [provenance flags]
  upgrade-check verify --base-url URL --user U --password P --expect FILE
                       [--report FILE] [--postgres-major N]

  --subject user:password    repeatable; probes this account's READ access to
                             every resource. Without it the grants a fixture
                             seeds are rows that nothing checks.

provenance flags (supplied by the caller — this program speaks only HTTP):
  --recorded-at RFC3339      when the fixture was captured
  --product-version V        `git describe` of the recording binary
  --migration-head H         schema version applied at capture
  --postgres-version-num N   server_version_num of the dump's Postgres
  --postgres-major N         its major version; a mismatch at verify is refused";

#[derive(Debug, Default)]
struct Opts {
    base_url: String,
    user: String,
    password: String,
    fixture: String,
    out: String,
    expect: String,
    report: Option<String>,
    recorded_at: String,
    product_version: String,
    migration_head: String,
    postgres_version_num: Option<i64>,
    postgres_major: Option<i64>,
    /// `user:password`, repeatable — the subjects whose read access is probed
    /// against every resource.
    subjects: Vec<(String, String)>,
    /// The password on the fixture's protected link. Absent records the
    /// refusal half only, never a green verification.
    share_password: Option<String>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut value = || -> Result<String, String> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--base-url" => o.base_url = value()?,
            "--user" => o.user = value()?,
            "--password" => o.password = value()?,
            "--fixture" => o.fixture = value()?,
            "--out" => o.out = value()?,
            "--expect" => o.expect = value()?,
            "--report" => o.report = Some(value()?),
            "--recorded-at" => o.recorded_at = value()?,
            "--product-version" => o.product_version = value()?,
            "--migration-head" => o.migration_head = value()?,
            "--postgres-version-num" => {
                o.postgres_version_num = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("--postgres-version-num: {e}"))?,
                )
            }
            "--subject" => {
                let raw = value()?;
                // `user:password`. Split at the FIRST colon so a password may
                // contain one; a missing colon is an error rather than a
                // subject with an empty password that then fails to log in
                // and reads as "this account lost access".
                let (u, p) = raw
                    .split_once(':')
                    .ok_or_else(|| format!("--subject '{raw}' is not user:password"))?;
                if u.is_empty() || p.is_empty() {
                    return Err(format!("--subject '{raw}' has an empty half"));
                }
                o.subjects.push((u.to_string(), p.to_string()));
            }
            "--share-password" => o.share_password = Some(value()?),
            "--postgres-major" => {
                o.postgres_major = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("--postgres-major: {e}"))?,
                )
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
        i += 1;
    }
    if o.base_url.is_empty() {
        return Err("--base-url is required".into());
    }
    if o.user.is_empty() || o.password.is_empty() {
        return Err("--user and --password are required".into());
    }
    Ok(o)
}

fn provenance(o: &Opts) -> Provenance {
    Provenance {
        fixture: o.fixture.clone(),
        recorded_at: o.recorded_at.clone(),
        product_version: o.product_version.clone(),
        migration_head: o.migration_head.clone(),
        postgres: Postgres {
            server_version_num: o.postgres_version_num,
            major: o.postgres_major,
        },
        subjects: o.subjects.clone(),
        share_password: o.share_password.clone(),
    }
}

fn run_record(o: &Opts) -> Result<ExitCode, String> {
    if o.out.is_empty() {
        return Err("--out is required for record".into());
    }
    let inst = Instance::login(&o.base_url, &o.user, &o.password)?;
    let obs = collect::collect(&inst, provenance(o))?;

    // A fixture is a BASELINE, and a baseline with findings is not one. If the
    // instance being recorded already fails its own audit, every later replay
    // inherits that failure and someone spends a day deciding whether the
    // upgrade caused it. Refuse here, where the answer is still obvious.
    let findings: i64 = obs.consistency.findings.values().sum();
    if findings != 0 {
        let detail: Vec<String> = obs
            .consistency
            .findings
            .iter()
            .filter(|(_, n)| **n != 0)
            .map(|(k, n)| format!("{k}={n}"))
            .collect();
        return Err(format!(
            "refusing to record a fixture whose own consistency sweep reports \
             {findings} finding(s): {}.\n  \
             The instance is not quiescent, or something is genuinely wrong with \
             it. A derived artifact still being written is the usual cause — wait \
             and record again.",
            detail.join(", ")
        ));
    }
    // A DELETE probe that was ALLOWED means the capture just destroyed part
    // of its own subject. The inventory above was recorded before the probes
    // ran, so `expected.json` would describe a resource the dump no longer
    // has, and every later replay would report it as "disappeared" — blaming
    // the upgrade for what the capture did.
    let allowed_deletes: Vec<&str> = obs
        .authz
        .iter()
        .filter(|c| c.op == "delete" && c.expect == "allow")
        .map(|c| c.resource.as_str())
        .collect();
    if !allowed_deletes.is_empty() {
        return Err(format!(
            "refusing to record: {} delete probe(s) were ALLOWED, so this capture \
             deleted part of its own fixture — {}.\n  \
             Only the Owner role grants Delete, so a probing subject should own \
             nothing in the inventory. Check the fixture's grants.",
            allowed_deletes.len(),
            allowed_deletes.join(", ")
        ));
    }

    // A probe whose status is neither access nor a refusal asked a question
    // the endpoint cannot answer — 405 from a path with no such method, 400
    // from a malformed id, 0 from a transport failure. Recording it as `deny`
    // bakes in an assertion about nothing, and it would stay green for ever
    // because the endpoint answers the same way every time.
    let unanswerable: Vec<String> = obs
        .authz
        .iter()
        .filter(|c| !matches!(c.status, None | Some(403) | Some(404)))
        .map(|c| format!("{} {} {} → {:?}", c.subject, c.op, c.resource, c.status))
        .collect();
    if !unanswerable.is_empty() {
        return Err(format!(
            "refusing to record {} probe(s) the endpoint cannot answer with \
             access or a refusal:\n  {}\n  \
             A 405 means the URL has no such method, not that the caller was \
             denied — fix the probe's URL rather than recording the status.",
            unanswerable.len(),
            unanswerable.join("\n  ")
        ));
    }

    // Likewise a fixture with no files: it would satisfy every assertion about
    // its contents for ever.
    if obs.files.is_empty() {
        return Err(
            "refusing to record a fixture with zero files — it would pass vacuously".into(),
        );
    }

    let json = serde_json::to_string_pretty(&obs)
        .map_err(|e| format!("serialising the observation: {e}"))?;
    std::fs::write(&o.out, format!("{json}\n")).map_err(|e| format!("writing {}: {e}", o.out))?;

    summarise(&obs);
    println!("\n\x1b[1;32mrecorded\x1b[0m → {}", o.out);
    Ok(ExitCode::SUCCESS)
}

fn run_verify(o: &Opts) -> Result<ExitCode, String> {
    if o.expect.is_empty() {
        return Err("--expect is required for verify".into());
    }
    let raw =
        std::fs::read_to_string(&o.expect).map_err(|e| format!("reading {}: {e}", o.expect))?;
    let expected: Observation =
        serde_json::from_str(&raw).map_err(|e| format!("parsing {}: {e}", o.expect))?;

    let inst = Instance::login(&o.base_url, &o.user, &o.password)?;
    let mut prov = provenance(o);
    // The fixture names itself; the caller need not repeat it on verify.
    prov.fixture = expected.fixture.clone();
    let actual = collect::collect(&inst, prov)?;

    let differences = model::diff(&expected, &actual);

    println!("\x1b[1m══ upgrade-check: {} ══\x1b[0m", expected.fixture);
    println!(
        "  recorded {} by {} (schema {})",
        expected.recorded_at, expected.product_version, expected.migration_head
    );
    println!(
        "  now      {} (schema {})",
        actual.product_version, actual.migration_head
    );
    summarise(&actual);
    println!();

    if differences.is_empty() {
        println!("\x1b[1;32m✅ nothing changed\x1b[0m");
        return Ok(ExitCode::SUCCESS);
    }

    // Grouped by tier so the reader sees "9 authz answers moved" as one fact
    // rather than as nine unrelated lines.
    let mut by_tier: BTreeMap<&'static str, Vec<&model::Difference>> = BTreeMap::new();
    for d in &differences {
        by_tier.entry(d.tier.label()).or_default().push(d);
    }
    for (tier, items) in &by_tier {
        println!("\x1b[1m── {tier} ({}) ──\x1b[0m", items.len());
        for d in items {
            println!("  {}", d.render());
        }
        println!();
    }

    if let Some(path) = &o.report {
        write_report(path, &differences)?;
        println!("  report → {path}");
    }

    let fatal = differences.iter().filter(|d| d.tier.fails()).count();
    if fatal == 0 {
        println!("\x1b[1;33m⚠ only informational differences\x1b[0m");
        return Ok(ExitCode::SUCCESS);
    }
    println!("\x1b[1;31m❌ {fatal} difference(s) that must not happen\x1b[0m");
    Ok(ExitCode::FAILURE)
}

/// JSON for the shell to assert over, the `rt-hurl-helper` idiom.
fn write_report(path: &str, differences: &[model::Difference]) -> Result<(), String> {
    let rows: Vec<serde_json::Value> = differences
        .iter()
        .map(|d| {
            let (kind, field, before, after) = match &d.kind {
                model::Kind::Appeared => ("appeared", None, None, None),
                model::Kind::Disappeared => ("disappeared", None, None, None),
                model::Kind::Changed {
                    field,
                    before,
                    after,
                } => (
                    "changed",
                    Some(field.clone()),
                    Some(before.clone()),
                    Some(after.clone()),
                ),
            };
            serde_json::json!({
                "tier": d.tier.label(),
                "fails": d.tier.fails(),
                "kind": kind,
                "subject": d.subject,
                "field": field,
                "before": before,
                "after": after,
            })
        })
        .collect();

    let body = serde_json::json!({
        "difference_count": rows.len(),
        "fatal_count": differences.iter().filter(|d| d.tier.fails()).count(),
        "differences": rows,
    });
    std::fs::write(
        path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&body).map_err(|e| e.to_string())?
        ),
    )
    .map_err(|e| format!("writing {path}: {e}"))
}

fn summarise(o: &Observation) {
    println!(
        "  {} drive(s), {} folder(s), {} file(s), {} detector(s)",
        o.drives.len(),
        o.folders.len(),
        o.files.len(),
        o.consistency.detector_count
    );
    // Said out loud because a fixture with no files would otherwise "pass"
    // every assertion about its files — the vacuous-green shape.
    if o.files.is_empty() {
        println!("  \x1b[1;33m⚠ no files were observed — is this the right instance?\x1b[0m");
    }
    let findings: i64 = o.consistency.findings.values().sum();
    if findings != 0 {
        println!("  \x1b[1;31m⚠ {findings} consistency finding(s)\x1b[0m");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::Tier;

    #[test]
    fn parse_requires_a_base_url_and_credentials() {
        let args: Vec<String> = vec!["--user".into(), "a".into(), "--password".into(), "b".into()];
        assert!(parse(&args).is_err(), "no --base-url should be refused");

        let args: Vec<String> = vec!["--base-url".into(), "http://x".into()];
        assert!(parse(&args).is_err(), "no credentials should be refused");
    }

    #[test]
    fn parse_refuses_an_unknown_flag_rather_than_ignoring_it() {
        let args: Vec<String> = vec![
            "--base-url".into(),
            "http://x".into(),
            "--user".into(),
            "a".into(),
            "--password".into(),
            "b".into(),
            "--storage".into(),
            "oops".into(),
        ];
        let err = parse(&args).unwrap_err();
        assert!(err.contains("--storage"), "got {err}");
    }

    /// A flag whose value is missing must not silently consume the next flag.
    #[test]
    fn a_flag_without_a_value_is_an_error() {
        let args: Vec<String> = vec![
            "--base-url".into(),
            "http://x".into(),
            "--user".into(),
            "a".into(),
            "--password".into(),
            "b".into(),
            "--fixture".into(),
        ];
        assert!(parse(&args).is_err());
    }

    #[test]
    fn postgres_version_flags_are_parsed_as_numbers() {
        let args: Vec<String> = vec![
            "--base-url".into(),
            "http://x".into(),
            "--user".into(),
            "a".into(),
            "--password".into(),
            "b".into(),
            "--postgres-major".into(),
            "16".into(),
            "--postgres-version-num".into(),
            "160004".into(),
        ];
        let o = parse(&args).unwrap();
        assert_eq!(o.postgres_major, Some(16));
        assert_eq!(o.postgres_version_num, Some(160004));

        let bad: Vec<String> = vec![
            "--base-url".into(),
            "http://x".into(),
            "--user".into(),
            "a".into(),
            "--password".into(),
            "b".into(),
            "--postgres-major".into(),
            "sixteen".into(),
        ];
        assert!(parse(&bad).is_err());
    }

    /// Informational-only differences must not fail a run, or the tier is
    /// pointless; anything else must.
    #[test]
    fn only_failing_tiers_are_counted_as_fatal() {
        let d = |tier: Tier| model::Difference {
            tier,
            kind: model::Kind::Appeared,
            subject: "x".into(),
        };
        let all = [
            d(Tier::Informational),
            d(Tier::Strict),
            d(Tier::Authz),
            d(Tier::Behavioural),
        ];
        assert_eq!(all.iter().filter(|x| x.tier.fails()).count(), 3);
    }
}
