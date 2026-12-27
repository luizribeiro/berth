/// What the per-VM proxy accepts from a guest's HTTP/1.1 connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestHttpLimits {
    pub max_head: usize,
    pub max_headers: usize,
    pub max_body: usize,
    pub max_conns: usize,
}

pub const GUEST_HTTP_LIMITS: GuestHttpLimits = GuestHttpLimits {
    max_head: 16 << 10,
    max_headers: 64,
    max_body: 1 << 20,
    max_conns: 32,
};

/// A request that carries one of these is refused. A trailing `*` matches any suffix.
pub const REFUSED_HEADERS: &[&str] = &[
    "authorization",
    "berth-manager",
    "berth-on-behalf",
    "berth-proof",
    "berth-workload",
    "forwarded",
    "origin",
    "sec-fetch-*",
    "via",
    "x-forwarded-*",
];

/// Whether a guest may not send a header of this name. Header names ignore case.
pub fn is_refused_header(name: &str) -> bool {
    REFUSED_HEADERS
        .iter()
        .any(|refused| match refused.strip_suffix('*') {
            Some(prefix) => name
                .get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix)),
            None => name.eq_ignore_ascii_case(refused),
        })
}

/// One operation of the API. The proxy's table is built from the op table: it upgrades connections
/// only where the operation is a stream, and leaves every other decision to `authorize()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestRoute {
    pub method: String,
    /// Path template such as `/v1/vms/{vm}`.
    pub path: String,
    pub upgrade: bool,
}

impl GuestRoute {
    /// Exact match on the segment count; a parameter matches one non-empty segment. `path` is the
    /// request path without its query.
    pub fn matches(&self, method: &str, path: &str) -> bool {
        let mut wanted = self.path.split('/');
        let mut given = path.split('/');
        self.method == method
            && loop {
                match (wanted.next(), given.next()) {
                    (None, None) => break true,
                    (Some(wanted), Some(given)) if segment_matches(wanted, given) => {}
                    _ => break false,
                }
            }
    }
}

fn segment_matches(wanted: &str, given: &str) -> bool {
    if wanted.starts_with('{') && wanted.ends_with('}') {
        !given.is_empty()
    } else {
        wanted == given
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn route(path: &str) -> GuestRoute {
        GuestRoute {
            method: "GET".into(),
            path: path.into(),
            upgrade: false,
        }
    }

    #[test]
    fn identity_and_proxy_headers_are_refused_in_any_case() {
        for name in [
            "Authorization",
            "BERTH-PROOF",
            "berth-on-behalf",
            "Berth-Workload",
            "X-Forwarded-For",
            "x-forwarded-",
            "Sec-Fetch-Site",
            "Via",
        ] {
            assert!(is_refused_header(name), "{name}");
        }
        for name in [
            "accept",
            "content-type",
            "x-forwarde",
            "viaduct",
            "berth",
            "",
        ] {
            assert!(!is_refused_header(name), "{name}");
        }
    }

    #[test]
    fn a_route_matches_whole_segments_only() {
        let vm = route("/v1/vms/{vm}");
        assert!(vm.matches("GET", "/v1/vms/web-1"));
        for path in [
            "/v1/vms",
            "/v1/vms/",
            "/v1/vms/web-1/",
            "/v1/vms/web-1/console",
            "/v1//vms/web-1",
            "v1/vms/web-1",
            "",
        ] {
            assert!(!vm.matches("GET", path), "{path}");
        }
        assert!(!vm.matches("DELETE", "/v1/vms/web-1"));
        assert!(!vm.matches("get", "/v1/vms/web-1"));
        assert!(route("/v1/vms/{vm}/exec").matches("GET", "/v1/vms/web-1/exec"));
    }

    proptest! {
        #[test]
        fn any_request_line_is_decided(method in ".{0,8}", path in ".{0,60}", name in ".{0,40}") {
            let _ = route("/v1/vms/{vm}").matches(&method, &path);
            let _ = is_refused_header(&name);
        }
    }
}
