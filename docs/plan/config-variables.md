# How `OXICLOUD_*` variables are handled

Three rules over the same registry, each closing a case where the server
accepts a configuration and then does not behave the way the operator who
wrote it expects:

| rule | today | after |
|---|---|---|
| **`_FILE` is a reserved operator-side suffix** | 7 variables accept a file, 201 do not | every variable does |
| **an unrecognised `OXICLOUD_` variable is reported** | silently ignored | named in a warning |
| **`--pedantic` / `--compat` select a phase** | one fixed tolerance | the operator picks where on the release timeline they are |

They share a mechanism, which is why they share a plan: `config_file.rs`'s
table is the only list of what this server declares, and all three are checks
over it. The first two are about secrets and typos respectively; the third is
how an operator chooses when a complaint becomes fatal — `--pedantic` refusing
today what the next release will refuse, `--compat` accepting for one more
release what this one has stopped accepting.

## The secret-by-reference problem

Seven variables accept their value from a file today, through `env_or_file`:
`OXICLOUD_JWT_SECRET_FILE`, `..._OIDC_CLIENT_SECRET_FILE`, `..._WOPI_SECRET_FILE`,
`..._DB_CONNECTION_STRING_FILE`, `..._SMTP_PASS_FILE`,
`..._STORAGE_ENCRYPTION_KEY_FILE`, `..._S3_SECRET_KEY_FILE`.

Two hundred and one others do not, because each one costs a call site. That is
the whole problem: a convention that has to be opted into per variable is
absent wherever nobody remembered, and a reader cannot tell which is which
without grepping.

## The rule, in two halves

The halves are easy to confuse, so state them separately:

* **Implementors may not DECLARE a variable ending in `_FILE`.** The suffix is
  reserved. A declaration that uses it is rejected, not documented against.
* **Operators may USE `X_FILE` for any declared `X`.** The engine reads the
  file and supplies its contents as `X`. Nothing in the code knows or cares
  which form was used.

So `_FILE` is an input form, never a setting. There is no
`OXICLOUD_JWT_SECRET_FILE` setting — there is a setting called
`OXICLOUD_JWT_SECRET` that an operator may provide by file.

## Why it is safe here

The naming conventions already keep the namespace clear: a variable whose
value IS a path ends in `_PATH` — `OXICLOUD_BASE_PATH`,
`OXICLOUD_FFMPEG_PATH`, `OXICLOUD_GEOIP_DATABASE_PATH`. Every variable ending
in exactly `_FILE` is a secret twin, with no exceptions to carve out.

That is a fact about today, which is why the first half of the rule exists: the
test makes it a fact about tomorrow as well, instead of something to re-check.

## Where it lands

`config_file.rs`'s table is the registry. Its own comment already states the
invariant this builds on — *"this table must cover every variable the code
reads, not only the current names"* — and it lists the deprecated
`OXICLOUD_STARTUP_JOBS` to honour it. The table declares base names only:
`OXICLOUD_JWT_SECRET` is in it, `OXICLOUD_JWT_SECRET_FILE` is not, which is the
rule above already being followed by accident.

| half of the rule | where | shape |
|---|---|---|
| implementors may not declare `_FILE` | a test beside `sections_and_table_agree` | one assertion over the table |
| operators may use `X_FILE` | a pre-pass before any config is read | one function, driven by the table |

Driving the pre-pass from the **table** rather than by scanning the environment
is what makes it an invariant rather than a heuristic: `OXICLOUD_FOO_FILE` where
no `OXICLOUD_FOO` is declared is rejected, exactly as `unknown_keys_are_rejected`
already rejects an unknown TOML key — rather than quietly setting a variable
nobody declared.

## The rules operators read live in `docs/config/env.md`

That page is where an operator learns this, and it already carries the
behaviour as a table — value used, file used, **both set is fatal**, unreadable
file is fatal, neither set falls back to the default — with the reasoning that
both failures stop the server because *"a secret silently read as empty is worse
than a server that refuses to start — it looks configured and authenticates
nobody."*

Two things there change when this lands, and the change is the point rather
than a side effect:

* its opening sentence reads **"Every secret listed below can be supplied as
  `<NAME>_FILE`"**. It becomes *every variable*, with no list — the list exists
  only because the convention is currently opt-in.
* the enumerated set of ten disappears. A table of which variables support the
  form is exactly the thing an operator should not have to consult.

The halves stay distinguished there too: that page tells operators what they
**may use**, while the prohibition on **declaring** a `_FILE` name is an
implementor's rule and belongs in `AGENTS.md` beside the other
naming conventions. An operator never needs to know the suffix is reserved;
they need to know it always works.

### `example.env` is a deliverable, not an afterthought

Both operator-facing files move with the code, in the same change:

| file | what it must gain |
|---|---|
| `docs/config/env.md` | the universal `_FILE` form; the two new flags and what each phase accepts |
| `example.env` | `--pedantic` / `--compat` in its header; the `_FILE` form shown once rather than per secret |

Measured against the registry before writing this, and two of the three numbers
are not what a reader would assume:

- **All 195 variables in `example.env` are declared.** Nothing in it is a typo
  or a removed setting, so the unknown-variable check would pass it clean today.
- **27 declared variables are absent from `example.env`**, and **59 from
  `env.md`** — including the whole app-password cleanup group,
  `OXICLOUD_AUTHZ_ENGINE` and the backup destinations. The drift is one-way:
  the files do not invent settings, they lag behind new ones.
- **`example.env` ships two DEPRECATED names** — `OXICLOUD_STARTUP_JOBS` and
  `DATABASE_URL` — so **our own example file would be refused by
  `--pedantic`.** That is not an argument against the flag; it is the first
  thing the flag finds, and it is in the file we hand new operators as the
  starting point. Fix it in this work rather than discovering it when someone
  copies the example and then cannot boot strictly.

The one-way drift is also the argument for a check rather than a convention: a
test asserting every declared variable appears in `example.env` would have
caught all 27, and it is the same registry the other two rules key on. Whether
that check belongs here or is simply a rule in `AGENTS.md` is open — 59 missing
from `env.md` is a prose file, not a list, so it may not be mechanisable in the
same way.

**`<NAME>` and `<NAME>_FILE` set together is refused, always.** It is already
the behaviour and already documented, and it stays a hard rule rather than a
precedence order: whichever way a precedence fell, an operator who set both has
one of them wrong and will not find out until the wrong secret is in use.

## Four details the current helper already gets right

Carry them over rather than rediscovering them:

* **Both set is fatal** — `"FATAL: both {name} and {name}_FILE are set; set only
  one."` A silent precedence would make a stale file win over an explicit value,
  or the reverse, depending on which was written first.
* **A missing or unreadable file is fatal.** A typo must not leave the variable
  unset and fall through to a default; that is how a deployment silently runs
  without the secret it was configured with.
* **Strip one trailing newline**, `\n`, `\r\n` or a lone `\r`. A secret written
  with `echo` or on Windows has to work.
* **Cap the size.** Reading an arbitrary path into an environment variable turns
  a mistyped path at a disk image into an OOM.

## Warn on an unrecognised `OXICLOUD_` variable

The registry makes a second check possible, and it is the one an operator feels
most often: a variable spelled `OXICLOUD_*` that nothing declares is almost
always a typo or a renamed setting, and today it is silently ignored. The
server starts, reports nothing, and runs on the default the operator believed
they had overridden. That failure is indistinguishable from the setting having
no effect, which is where the hours go.

**It warns, it does not refuse.** Refusing would be the better signal — an
unknown variable means the deployment is not configured the way its author
thinks — but it turns any stale entry in an existing `.env`, compose file or
Helm chart into a server that will not boot, including variables removed in an
earlier release that someone never cleaned up. That is too much to impose on an
upgrade, so this is a warning now and a candidate for refusing at a major.

**The message names the variable.** That is the whole value of it — an operator
scanning a boot log needs to read the string they typed, not a count:

```
WARN  OXICLOUD_NON_EXISTING_VARIABLE is set but not recognised; it has no effect
```

and, where a declared name is close, the one it resembles, since a typo is the
common case and the operator is reading a log they did not expect to read.

### `enoiko --pedantic` refuses instead of warning

The warning is the default because refusing cannot be; `--pedantic` gives the
stricter behaviour to anyone who wants it, without waiting for a major. In that
mode a config warning stops the boot with a non-zero exit instead of being
printed and passed over.

It is a **flag, not a variable**, and that is the load-bearing part: the
environment is the thing being validated, so a misspelled `OXICLOUD_PEDANTIC`
would itself be unrecognised and — in the lenient mode it was meant to leave —
silently ignored. A switch must not be subject to the failure it exists to
catch. `main.rs` matches `--version`, `--config` and `--help` by hand, so this
is one more arm.

Two things follow from having it:

* **It covers every config warning, not only unknown variables.** A
  deployment that wants "any complaint about my configuration is an error"
  gets one switch rather than a list, and each future advisory — the
  `AUTH_METHODS`-vs-OIDC mismatch, the OPAQUE banner — becomes strict for free
  rather than needing its own opt-in. **A deprecated name is one of those
  complaints**, so in pedantic mode it stops the boot like any other.
* **Our own suites run with it.** That is the strongest argument for building
  it: it makes the project dogfood its registry instead of trusting a comment
  to be obeyed. `OXICLOUD_THUMBNAIL_DECODE_CONCURRENCY` is undeclared today and
  nothing noticed, which is precisely what a pedantic CI boot would have
  refused to let through.

It also gives the major a migration rather than a cliff: pedantic becomes the
default once deployments have had a release to clean up their stale entries,
and the flag inverts to opt OUT.

#### Rolling phases: `--pedantic` forward, `--compat` back

The two flags are the same switch pointed in opposite directions along the
release timeline, which is what makes a deprecation a **schedule** rather than a
judgement call made again at every major:

| | what it means | who uses it |
|---|---|---|
| `--compat` | accept what the PREVIOUS release accepted | an operator mid-upgrade, buying a release of grace |
| *(default)* | warn on what the NEXT release will refuse | everyone |
| `--pedantic` | refuse it now | an operator preparing for the next release, and our CI |

So one deprecation is seen three ways over its life, and an operator picks which
phase they are in rather than discovering it:

1. **Introduced** — warns by default; `--pedantic` already refuses it, so a
   deployment can verify it is clean before the release that enforces it.
2. **Enforced** — the default refuses it; `--compat` still accepts it, so an
   upgrade that trips over a stale `.env` is a flag away from booting rather
   than a rollback.
3. **Removed** — gone from the registry; `--compat` no longer helps, which is
   the signal that the grace period really has ended.

This is what `AGENTS.md`'s recurring "warn now, panic next major" has been
missing. It appears against the `AUTH_METHODS`-vs-OIDC mismatch, against
`OXICLOUD_STARTUP_JOBS` ("deprecated and will be removed"), against
`DATABASE_URL` and against the legacy storage names — four independent promises
to tighten later, each relying on someone remembering. A phase the operator can
select turns each into a step with a mechanism behind it.

**Both flags at once is refused**, like `<NAME>` and `<NAME>_FILE`: they are
contradictory requests and silently preferring one would leave the operator
believing the other.

**The version is a real anchor, not a notion.** `--version` reads
`env!("OXICLOUD_VERSION")`, set at build time, so the binary knows which release
it is and can name the phase in its own messages — *"`DATABASE_URL` is accepted
in 0.11 and refused in 0.12; `--compat` keeps it working"* beats a bare
deprecation notice. Note `Cargo.toml` carries `0.0.0` and the real number comes
from that build-time variable, so anything reading the release must use the same
source rather than the crate version.

What this does **not** buy, stated so it is not assumed: `--compat` is one
release of tolerance, not a compatibility mode for arbitrary history. Keeping
every removed spelling working forever is the thing deprecation exists to end,
and a flag that promised it would simply relocate the debt.

#### Deprecated names stop the boot too

A deprecated spelling is still read, so the server works — and that is the
problem a pedantic deployment is buying its way out of: the configuration says
one thing, the current contract says another, and the gap is invisible until
the alias is finally removed and the boot fails on an upgrade nobody connected
to it. Refusing at init moves that failure to a moment the operator chose.

**Nothing new has to be detected.** Four are already found and already warn,
through two audit events that exist today:

| deprecated | current spelling | reported as |
|---|---|---|
| `OXICLOUD_STARTUP_JOBS` | `OXICLOUD_JOBS_STARTUP` | `config.deprecated_env_var` |
| `DATABASE_URL` | `OXICLOUD_DB_CONNECTION_STRING` | `config.deprecated_env_var` |
| `OXICLOUD_MAGIC_LINK_OPEN_TO_PASSWORD_USERS` | its replacement alias | WARN at parse |
| the legacy flat storage vars | `OXICLOUD_STORAGE_<NAME>_*` under `OXICLOUD_STORAGE_ENTRIES` | `storage.legacy_flat_vars_deprecated` |

So pedantic routes the warnings it already emits to a refusal rather than
growing its own list of deprecations to track — which also means a deprecation
added later is strict without anyone remembering to register it. The
registry-driven unknown-variable check and this one are complementary and not
the same: a deprecated name IS declared, so the unknown check passes it, while
`DATABASE_URL` is not even `OXICLOUD_`-prefixed and a prefix scan never sees it
at all. Keying pedantic on the warnings rather than on the prefix is what
catches both.

One consequence to accept deliberately: our own suites running pedantic means a
deprecation we introduce breaks our CI the moment any fixture still uses the old
name. That is the intended pressure — it is the same signal we are asking
operators to act on — but the fixtures have to be migrated in the commit that
deprecates, not after.

### `X_FILE` counts as recognised when `X` is declared

The two rules interlock: a naive check would flag every `OXICLOUD_*_FILE` an
operator sets, because no such name is declared — that is the entire point of
the first rule. The check resolves the suffix against the registry first, so
`OXICLOUD_JWT_SECRET_FILE` is recognised exactly because `OXICLOUD_JWT_SECRET`
is declared, while `OXICLOUD_NON_EXISTING_VARIABLE_FILE` is reported the same
way the unsuffixed name would be.

### Four names would be flagged today, and one is a real finding

The registry covers what `config.rs` reads; four `OXICLOUD_*` names are read
elsewhere in `src/`:

| name | what it is |
|---|---|
| `OXICLOUD_VERSION`, `OXICLOUD_TAG` | build and image metadata, not settings |
| `OXICLOUD_S3_SECRET_KEY_FILE` | a `_FILE` twin, recognised once the suffix rule above lands |
| **`OXICLOUD_THUMBNAIL_DECODE_CONCURRENCY`** | **a real setting that is not declared anywhere** |

The last is the drift the table's own comment exists to prevent — *"this table
must cover every variable the code reads"* — and it is undeclared, so it cannot
be set from a TOML config either. Declare it in the same change; it is the first
thing the check would have caught, which is the argument for the check.

The build metadata needs an exemption, and the exemption must be a short
explicit list rather than a prefix rule, so that adding to it is a visible
decision.

## Consequences

* **All 208 declared variables gain the form**, not seven.
* **The NixOS module needs no new options.** It currently reads four secrets with
  `builtins.readFile` at evaluation — which copies them into the world-readable
  Nix store — and omits six credentials entirely because each would be another
  option. With this, it passes `X_FILE` paths for anything, and the store never
  sees a secret. See `Enoiko/enoiko#131`'s sibling work and
  `AtalayaLabs/oxicloud#1017`.
* **The TOML gap closes by construction.** A TOML config sets environment
  variables, so once the twin is resolved generically a config file can carry a
  secret's PATH. Today it can only carry the secret itself, which means moving
  from `.env` to TOML loses secret-by-reference — the same hole as the nix one,
  in the format we steer operators toward.
* **`env_or_file` becomes removable.** Once the pre-pass runs before anything
  reads config, each call site can read the base name directly. Removing it in
  the same change avoids two mechanisms that can disagree. Note
  `env_or_file_is_set()` is load-bearing for precedence decisions until then.

## Rejected

* **A `file:/path` value prefix**, as Postfix and some JDBC drivers use. One
  variable instead of two, but it needs escaping rules and makes a legitimate
  value beginning `file:` ambiguous. The `NAME_FILE` twin is what Docker
  official images, Kubernetes `secretKeyRef` projections and systemd
  `LoadCredential=` all produce — a path, not a value.
* **Adding the ten `_FILE` names to the TOML table.** It closes the TOML half
  and leaves the other two hundred variables without the form, which is the
  per-variable cost this plan exists to remove.
* **Scanning the environment for `*_FILE`** rather than driving from the table.
  Cheaper, and it accepts typos as new variables.
