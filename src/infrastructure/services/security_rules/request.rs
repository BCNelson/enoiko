//! The normalised request view rules evaluate against.
//!
//! Attackers get past rules by encoding their payloads, so every piece of
//! normalisation is done once here, in Rust, and rule authors never deal
//! with encodings by hand:
//!
//! - `path` is percent-decoded once, dot segments are resolved and
//!   duplicate slashes collapsed — `%2e%2e`, `//` and `/./` fold away;
//! - `raw_path` keeps the bytes as received, for rules that target the
//!   encoding itself;
//! - header names are lowercased and every value is kept, so a duplicate
//!   header can't hide a value behind the first one.
//!
//! Only the inputs some active rule declared are materialised; the rest
//! stay empty and are never bound into the CEL context.

use std::collections::BTreeMap;

use axum::http::{self, HeaderMap, Method, Uri};

use super::bundle::RuleInput;

/// Which inputs to materialise and bind. The union across active rules is
/// computed once at load time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputSet {
    pub method: bool,
    pub path: bool,
    pub query: bool,
    pub headers: bool,
    pub client_ip: bool,
}

impl InputSet {
    pub fn insert(&mut self, input: RuleInput) {
        match input {
            RuleInput::Method => self.method = true,
            RuleInput::Path => self.path = true,
            RuleInput::Query => self.query = true,
            RuleInput::Headers => self.headers = true,
            RuleInput::ClientIp => self.client_ip = true,
            // Not evaluated by this build; the engine refuses such rules
            // before they reach an InputSet.
            RuleInput::Body | RuleInput::Caller => {}
        }
    }

    pub fn union(self, other: InputSet) -> InputSet {
        InputSet {
            method: self.method || other.method,
            path: self.path || other.path,
            query: self.query || other.query,
            headers: self.headers || other.headers,
            client_ip: self.client_ip || other.client_ip,
        }
    }
}

#[derive(Debug, Default)]
pub struct RequestView {
    pub method: String,
    pub path: String,
    pub raw_path: String,
    pub query: BTreeMap<String, Vec<String>>,
    pub headers: BTreeMap<String, Vec<String>>,
    pub client_ip: String,
    /// `Content-Length` if present and valid, else -1.
    pub body_size: i64,
}

impl RequestView {
    pub fn build(
        inputs: InputSet,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        client_ip: impl FnOnce() -> String,
    ) -> Self {
        let mut view = RequestView {
            body_size: -1,
            ..Default::default()
        };
        if inputs.method {
            view.method = method.as_str().to_ascii_uppercase();
        }
        if inputs.path {
            view.raw_path = uri.path().to_string();
            view.path = normalize_path(uri.path());
        }
        if inputs.query {
            view.query = parse_query(uri.query().unwrap_or(""));
        }
        if inputs.headers {
            for (name, value) in headers {
                view.headers
                    .entry(name.as_str().to_ascii_lowercase())
                    .or_default()
                    .push(String::from_utf8_lossy(value.as_bytes()).into_owned());
            }
            view.body_size = headers
                .get(http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|n| *n >= 0)
                .unwrap_or(-1);
        }
        if inputs.client_ip {
            view.client_ip = client_ip();
        }
        view
    }

    /// First value of a header, or `""`. Case-insensitive.
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(&name.to_ascii_lowercase())
            .and_then(|v| v.first())
            .map(String::as_str)
            .unwrap_or("")
    }

    /// First value of a query parameter, or `""`.
    pub fn query_param(&self, name: &str) -> &str {
        self.query
            .get(name)
            .and_then(|v| v.first())
            .map(String::as_str)
            .unwrap_or("")
    }

    /// The WebDAV `Destination` header, reduced to its path and normalised
    /// the same way as `path`. It is usually an absolute URI.
    pub fn dav_destination(&self) -> String {
        let raw = self.header("destination");
        if raw.is_empty() {
            return String::new();
        }
        let path = match raw.parse::<Uri>() {
            Ok(uri) if uri.scheme().is_some() => uri.path().to_string(),
            _ => raw.split(['?', '#']).next().unwrap_or("").to_string(),
        };
        normalize_path(&path)
    }
}

/// One round of percent-decoding, invalid UTF-8 replaced.
pub fn urldecode(s: &str) -> String {
    percent_encoding::percent_decode_str(s)
        .decode_utf8_lossy()
        .into_owned()
}

/// Decode once, then resolve `.`/`..` and collapse empty segments. Always
/// absolute; keeps a trailing slash when the decoded input had one so
/// collection paths (`/webdav/dir/`) stay distinguishable.
pub fn normalize_path(raw: &str) -> String {
    let decoded = urldecode(raw);
    // Backslash is a separator on some clients and in some traversal
    // payloads; treat it as one so `..\..\` folds too.
    let decoded = decoded.replace('\\', "/");
    let mut out: Vec<&str> = Vec::new();
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    let mut path = String::with_capacity(decoded.len() + 1);
    path.push('/');
    path.push_str(&out.join("/"));
    let ends_dir = decoded.ends_with('/') || decoded.ends_with("/.") || decoded.ends_with("/..");
    if ends_dir && !out.is_empty() {
        path.push('/');
    }
    path
}

fn parse_query(q: &str) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pair in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let decode = |s: &str| urldecode(&s.replace('+', " "));
        map.entry(decode(k)).or_default().push(decode(v));
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_normalisation_folds_encoding_tricks() {
        assert_eq!(
            normalize_path("/webdav/a/%2e%2e/%2e%2e/etc/passwd"),
            "/etc/passwd"
        );
        assert_eq!(normalize_path("//webdav///a/./b"), "/webdav/a/b");
        assert_eq!(normalize_path("/a/b/../../../../x"), "/x");
        assert_eq!(normalize_path("/a/..%5c..%5cx"), "/x");
        assert_eq!(normalize_path("/webdav/dir/"), "/webdav/dir/");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path(""), "/");
        // Decoded exactly once: a double-encoded dot stays encoded so a
        // rule can catch it with `urldecode(request.path)`.
        assert_eq!(normalize_path("/a/%252e%252e/b"), "/a/%2e%2e/b");
    }

    #[test]
    fn headers_keep_all_values_lowercased() {
        let mut h = HeaderMap::new();
        h.append("X-Thing", "first".parse().unwrap());
        h.append("x-thing", "second".parse().unwrap());
        h.insert("content-length", "42".parse().unwrap());
        let inputs = InputSet {
            headers: true,
            ..Default::default()
        };
        let v = RequestView::build(inputs, &Method::GET, &"/".parse().unwrap(), &h, String::new);
        assert_eq!(v.headers["x-thing"], vec!["first", "second"]);
        assert_eq!(v.header("X-THING"), "first");
        assert_eq!(v.body_size, 42);
    }

    #[test]
    fn only_declared_inputs_are_materialised() {
        let uri: Uri = "/p?a=1".parse().unwrap();
        let mut called = false;
        let v = RequestView::build(
            InputSet::default(),
            &Method::POST,
            &uri,
            &HeaderMap::new(),
            || {
                called = true;
                "1.2.3.4".into()
            },
        );
        assert!(!called, "client_ip resolved without being declared");
        assert!(v.method.is_empty() && v.path.is_empty() && v.query.is_empty());
    }

    #[test]
    fn query_is_parsed_and_decoded() {
        let q = parse_query("a=1&a=2&b%20c=d+e&flag");
        assert_eq!(q["a"], vec!["1", "2"]);
        assert_eq!(q["b c"], vec!["d e"]);
        assert_eq!(q["flag"], vec![""]);
    }

    #[test]
    fn dav_destination_strips_origin_and_normalises() {
        let mut h = HeaderMap::new();
        h.insert(
            "destination",
            "https://cloud.test/webdav/alice/%2e%2e/%2e%2e/etc/passwd"
                .parse()
                .unwrap(),
        );
        let inputs = InputSet {
            headers: true,
            ..Default::default()
        };
        let v = RequestView::build(
            inputs,
            &Method::from_bytes(b"MOVE").unwrap(),
            &"/".parse().unwrap(),
            &h,
            String::new,
        );
        assert_eq!(v.dav_destination(), "/etc/passwd");
    }
}
