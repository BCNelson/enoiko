//! Plugin settings (docs/plan/plugin-actions-and-permissions.md § Settings).
//!
//! A manifest's `[settings]` is a **schema**, never markup: the admin UI
//! renders a form from it, because plugin-supplied HTML or JS inside the
//! admin pages would be an XSS hole. Values are stored in Postgres, checked
//! against the schema on every write, and handed to each run as JSON
//! through the `settings` host call.
//!
//! An upgrade may change a field. A stored value the new schema refuses is
//! not deleted: it is reported (`stored_invalid`) and the default is used
//! until the admin sets a new one.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::application::ports::plugin_ports::SettingInfo;

/// Longest `string` value, in characters.
pub const MAX_STRING_CHARS: usize = 4096;
/// Most fields one manifest may declare.
pub const MAX_FIELDS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    String,
    Integer,
    Boolean,
    Choice,
    /// A user's id. Checked to exist when saved.
    User,
    /// A group's id. Checked to exist when saved.
    Group,
}

impl SettingKind {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "string" => SettingKind::String,
            "integer" => SettingKind::Integer,
            "boolean" => SettingKind::Boolean,
            "choice" => SettingKind::Choice,
            "user" => SettingKind::User,
            "group" => SettingKind::Group,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            SettingKind::String => "string",
            SettingKind::Integer => "integer",
            SettingKind::Boolean => "boolean",
            SettingKind::Choice => "choice",
            SettingKind::User => "user",
            SettingKind::Group => "group",
        }
    }
}

/// One validated field.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingSpec {
    pub kind: SettingKind,
    pub label: String,
    pub options: Vec<String>,
    pub default: Option<Value>,
}

/// A field as written in the manifest.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSetting {
    #[serde(rename = "type")]
    kind: String,
    label: String,
    #[serde(default)]
    options: Vec<String>,
    default: Option<toml::Value>,
}

/// The schema: field key → spec, in key order.
pub type SettingsSchema = BTreeMap<String, SettingSpec>;

fn valid_key(k: &str) -> bool {
    let mut chars = k.chars();
    matches!(chars.next(), Some('a'..='z'))
        && k.len() <= 64
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
}

/// Parse and check a manifest's `[settings]`. `Err((key, why))`.
pub fn parse_schema(
    raw: BTreeMap<String, toml::Value>,
) -> Result<SettingsSchema, (String, String)> {
    if raw.len() > MAX_FIELDS {
        return Err((String::new(), format!("at most {MAX_FIELDS} settings")));
    }
    let mut out = SettingsSchema::new();
    for (key, value) in raw {
        let bad = |why: &str| (key.clone(), why.to_string());
        if !valid_key(&key) {
            return Err(bad(
                "keys are lower-case letters, digits and _, starting with a letter",
            ));
        }
        let r: RawSetting = value
            .try_into()
            .map_err(|_| bad("must be { type, label, options?, default? }"))?;
        let kind = SettingKind::parse(&r.kind).ok_or_else(|| bad("unknown type"))?;
        if r.label.trim().is_empty() {
            return Err(bad("needs a label"));
        }
        match kind {
            SettingKind::Choice => {
                if r.options.is_empty() {
                    return Err(bad("a choice needs options"));
                }
                let mut seen = std::collections::HashSet::new();
                if !r.options.iter().all(|o| seen.insert(o)) {
                    return Err(bad("options repeat"));
                }
            }
            _ if !r.options.is_empty() => return Err(bad("only a choice has options")),
            _ => {}
        }
        // A user or group id means nothing on another instance.
        if matches!(kind, SettingKind::User | SettingKind::Group) && r.default.is_some() {
            return Err(bad("a user or group setting cannot have a default"));
        }
        let default = match r.default {
            Some(d) => {
                let v = serde_json::to_value(d).map_err(|_| bad("bad default"))?;
                let spec = SettingSpec {
                    kind,
                    label: r.label.clone(),
                    options: r.options.clone(),
                    default: None,
                };
                check_value(&spec, &v).map_err(|why| bad(&format!("default: {why}")))?;
                Some(v)
            }
            None => None,
        };
        out.insert(
            key,
            SettingSpec {
                kind,
                label: r.label,
                options: r.options,
                default,
            },
        );
    }
    Ok(out)
}

/// Whether `value` fits `spec`. Ids are checked for shape here; that they
/// exist is checked by the caller, which has the database.
pub fn check_value(spec: &SettingSpec, value: &Value) -> Result<(), String> {
    match (spec.kind, value) {
        (SettingKind::String, Value::String(s)) if s.chars().count() <= MAX_STRING_CHARS => Ok(()),
        (SettingKind::String, Value::String(_)) => {
            Err(format!("at most {MAX_STRING_CHARS} characters"))
        }
        (SettingKind::Integer, Value::Number(n)) if n.is_i64() => Ok(()),
        (SettingKind::Boolean, Value::Bool(_)) => Ok(()),
        (SettingKind::Choice, Value::String(s)) if spec.options.contains(s) => Ok(()),
        (SettingKind::Choice, _) => Err(format!("one of {}", spec.options.join(", "))),
        (SettingKind::User | SettingKind::Group, Value::String(s))
            if uuid::Uuid::parse_str(s).is_ok() =>
        {
            Ok(())
        }
        (kind, _) => Err(format!("expected a {}", kind.name())),
    }
}

/// The values a run reads, and the admin view, from the schema and what is
/// stored. A stored value the schema refuses falls back to the default.
pub fn resolve(
    schema: &SettingsSchema,
    stored: &Map<String, Value>,
) -> (Map<String, Value>, Vec<SettingInfo>) {
    let mut values = Map::new();
    let mut infos = Vec::with_capacity(schema.len());
    for (key, spec) in schema {
        let stored_v = stored.get(key);
        let valid = stored_v.filter(|v| check_value(spec, v).is_ok());
        let value = valid
            .cloned()
            .or_else(|| spec.default.clone())
            .unwrap_or(Value::Null);
        values.insert(key.clone(), value.clone());
        infos.push(SettingInfo {
            key: key.clone(),
            kind: spec.kind.name().to_string(),
            label: spec.label.clone(),
            options: spec.options.clone(),
            default: spec.default.clone(),
            value,
            is_set: valid.is_some(),
            stored_invalid: stored_v.is_some() && valid.is_none(),
        });
    }
    (values, infos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema(toml_src: &str) -> Result<SettingsSchema, (String, String)> {
        let raw: BTreeMap<String, toml::Value> = toml::from_str(toml_src).unwrap();
        parse_schema(raw)
    }

    #[test]
    fn parses_each_kind() {
        let s = schema(
            r#"
links    = { type = "choice", label = "Links", options = ["disable", "keep"], default = "disable" }
fallback = { type = "user", label = "Fallback owner" }
days     = { type = "integer", label = "Grace days", default = 30 }
notify   = { type = "boolean", label = "Notify" }
note     = { type = "string", label = "Note" }
team     = { type = "group", label = "Team" }
"#,
        )
        .unwrap();
        assert_eq!(s["links"].kind, SettingKind::Choice);
        assert_eq!(s["days"].default, Some(json!(30)));
        assert_eq!(s.len(), 6);
    }

    #[test]
    fn refuses_bad_fields() {
        for src in [
            r#"x = { type = "colour", label = "X" }"#,
            r#"x = { type = "string", label = " " }"#,
            r#"x = { type = "choice", label = "X" }"#,
            r#"x = { type = "string", label = "X", options = ["a"] }"#,
            r#"x = { type = "choice", label = "X", options = ["a"], default = "b" }"#,
            r#"x = { type = "integer", label = "X", default = "3" }"#,
            r#"x = { type = "user", label = "X", default = "00000000-0000-0000-0000-000000000000" }"#,
            r#"X = { type = "string", label = "X" }"#,
            r#"x = { type = "string", label = "X", html = "<b>" }"#,
        ] {
            assert!(schema(src).is_err(), "{src}");
        }
    }

    #[test]
    fn values_are_checked_against_their_field() {
        let s = schema(
            r#"links = { type = "choice", label = "L", options = ["disable", "keep"] }
who = { type = "user", label = "W" }"#,
        )
        .unwrap();
        assert!(check_value(&s["links"], &json!("keep")).is_ok());
        assert!(check_value(&s["links"], &json!("delete")).is_err());
        assert!(check_value(&s["who"], &json!("not-a-uuid")).is_err());
        assert!(check_value(&s["who"], &json!(uuid::Uuid::nil().to_string())).is_ok());
    }

    #[test]
    fn a_stored_value_the_schema_no_longer_accepts_falls_back_to_the_default() {
        // An upgrade narrowed `links`: the old value is kept in storage but
        // never handed to the plugin, and the admin is told.
        let s = schema(
            r#"links = { type = "choice", label = "L", options = ["disable"], default = "disable" }"#,
        )
        .unwrap();
        let stored: Map<String, Value> =
            [("links".to_string(), json!("keep"))].into_iter().collect();
        let (values, infos) = resolve(&s, &stored);
        assert_eq!(values["links"], json!("disable"));
        assert!(infos[0].stored_invalid);
        assert!(!infos[0].is_set);
    }

    #[test]
    fn unset_without_default_is_null() {
        let s = schema(r#"who = { type = "user", label = "W" }"#).unwrap();
        let (values, _) = resolve(&s, &Map::new());
        assert_eq!(values["who"], Value::Null);
    }
}
