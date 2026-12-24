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

/// One operation a guest may call. The proxy's table is built from the op table's guest exposure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestRoute {
    pub method: String,
    /// Path template such as `/v1/vms/{vm}`.
    pub path: String,
    pub upgrade: bool,
}

impl GuestRoute {
    /// Exact match on the segment count; a parameter matches one non-empty segment.
    pub fn matches(&self, _method: &str, _path: &str) -> bool {
        todo!()
    }
}
