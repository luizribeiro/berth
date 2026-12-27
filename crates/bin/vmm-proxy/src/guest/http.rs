//! One request from the guest: read strictly, and written again from what was understood, so that
//! berthd never sees a byte whose meaning is open to doubt.

use berth_agent_proto::{GUEST_HTTP_LIMITS, GuestRoute, is_refused_header};
use berth_api::{Method, OPS, PayloadKind, Problem, ProblemCode};
use berth_vmm_proto::{GuestRefusal, GuestRefused};

/// Mean something between the guest and the proxy only.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "expect",
    "host",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
];

/// The operations that turn a connection into a stream.
pub fn upgrades() -> Vec<GuestRoute> {
    OPS.iter()
        .filter(|op| op.reply == PayloadKind::Upgrade)
        .map(|op| GuestRoute {
            method: op.method.key().to_owned(),
            path: op.path.to_owned(),
            upgrade: true,
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    /// How many bytes follow the head.
    pub body: usize,
    /// The guest sends the body once it is told to.
    pub waits: bool,
    pub upgrade: bool,
}

/// Why a request goes no further.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub code: ProblemCode,
    pub reason: GuestRefusal,
    pub detail: &'static str,
    pub method: String,
    pub target: String,
}

impl Refused {
    pub fn before_reading(code: ProblemCode, reason: GuestRefusal, detail: &'static str) -> Self {
        Self {
            code,
            reason,
            detail,
            method: String::new(),
            target: String::new(),
        }
    }

    pub fn notice(&self) -> GuestRefused {
        GuestRefused::new(self.reason, &self.method, &self.target, 1)
    }
}

type Reason = (ProblemCode, GuestRefusal, &'static str);

const fn malformed(detail: &'static str) -> Reason {
    (ProblemCode::Invalid, GuestRefusal::Malformed, detail)
}

const fn too_large(detail: &'static str) -> Reason {
    (ProblemCode::TooLarge, GuestRefusal::TooLarge, detail)
}

impl Request {
    /// The request at the start of `bytes` and the length of its head, or `None` when there must be
    /// more to it.
    pub fn read(bytes: &[u8], upgrades: &[GuestRoute]) -> Result<Option<(Self, usize)>, Refused> {
        let limits = GUEST_HTTP_LIMITS;
        let mut headers = vec![httparse::EMPTY_HEADER; limits.max_headers];
        let mut head = httparse::Request::new(&mut headers);
        let result = read(bytes, &mut head).and_then(|length| {
            let Some(length) = length else {
                return Ok(None);
            };
            Ok(Some((Self::understand(&head, upgrades)?, length)))
        });
        result.map_err(|(code, reason, detail)| Refused {
            code,
            reason,
            detail,
            method: head.method.unwrap_or_default().to_owned(),
            target: head.path.unwrap_or_default().to_owned(),
        })
    }

    fn understand(
        head: &httparse::Request<'_, '_>,
        upgrades: &[GuestRoute],
    ) -> Result<Self, Reason> {
        if head.version != Some(1) {
            return Err(malformed("only HTTP/1.1 is spoken here"));
        }
        let method = head.method.unwrap_or_default();
        if !Method::ALL.iter().any(|known| known.key() == method) {
            return Err(malformed("the API does not have this method"));
        }
        let target = head.path.unwrap_or_default();
        check_target(target)?;

        let mut headers: Vec<(String, String)> = Vec::with_capacity(head.headers.len());
        for header in head.headers.iter() {
            let name = header.name.to_ascii_lowercase();
            if is_refused_header(&name) {
                let detail = "the request has a header that a guest may not send";
                return Err((ProblemCode::Invalid, GuestRefusal::RefusedHeader, detail));
            }
            let printable = |byte: &u8| matches!(byte, b'\t' | b' '..=b'~');
            let value = std::str::from_utf8(header.value).ok();
            let Some(value) = value.filter(|value| value.as_bytes().iter().all(printable)) else {
                return Err(malformed("a header's value is not plain text"));
            };
            // Two of the same could be read in two ways.
            if headers.iter().any(|(other, _)| *other == name) {
                return Err(malformed("a header is repeated"));
            }
            headers.push((name, value.to_owned()));
        }
        let header = |name: &str| {
            let mut headers = headers.iter();
            headers
                .find(|(other, _)| other == name)
                .map(|(_, value)| value.as_str())
        };

        if header("host").is_none() {
            return Err(malformed("the host header is missing"));
        }
        if header("transfer-encoding").is_some() {
            return Err(malformed("the body needs a content-length"));
        }
        let body = header("content-length").map_or(Ok(0), body_length)?;
        let mut asks_for_upgrade = false;
        for option in header("connection").unwrap_or_default().split(',') {
            match option.trim().to_ascii_lowercase().as_str() {
                "" | "close" | "keep-alive" | "te" => {}
                "upgrade" => asks_for_upgrade = true,
                // It could name any other header, to have it removed on the way.
                _ => return Err(malformed("the connection header has an unknown option")),
            }
        }
        let waits = match header("expect") {
            None => false,
            Some(expected) if expected.eq_ignore_ascii_case("100-continue") => true,
            Some(_) => return Err(malformed("the expect header asks for something unknown")),
        };
        let path = target.split('?').next().unwrap_or_default();
        let upgrade = asks_for_upgrade
            && body == 0
            && header("upgrade").is_some_and(|to| to.eq_ignore_ascii_case("websocket"))
            && upgrades.iter().any(|route| route.matches(method, path));

        headers.retain(|(name, _)| {
            !HOP_BY_HOP.contains(&name.as_str())
                && name != "content-length"
                && (upgrade || !name.starts_with("sec-websocket-"))
        });
        Ok(Self {
            method: method.to_owned(),
            target: target.to_owned(),
            headers,
            body,
            waits,
            upgrade,
        })
    }

    pub fn head(&self) -> Vec<u8> {
        let mut head = format!(
            "{} {} HTTP/1.1\r\nhost: berth\r\n",
            self.method, self.target
        );
        let mut line = |name: &str, value: &str| {
            head.extend([name, ": ", value, "\r\n"]);
        };
        if self.upgrade {
            line("connection", "upgrade");
            line("upgrade", "websocket");
        } else {
            line("connection", "close");
        }
        // Without it a server would take the body of a GET for the next request.
        if self.body > 0 || self.method != "GET" {
            line("content-length", &self.body.to_string());
        }
        for (name, value) in &self.headers {
            line(name, value);
        }
        head.push_str("\r\n");
        head.into_bytes()
    }

    pub fn method(&self) -> &str {
        &self.method
    }

    pub fn target(&self) -> &str {
        &self.target
    }
}

/// The length of the head, once all of it is there.
fn read<'b>(
    bytes: &'b [u8],
    head: &mut httparse::Request<'_, 'b>,
) -> Result<Option<usize>, Reason> {
    let max = GUEST_HTTP_LIMITS.max_head;
    let end = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n");
    let length = end.map(|end| end + 4);
    let seen = &bytes[..length.unwrap_or(bytes.len())];
    // Some parsers take a single LF for the end of a line, and so for the end of the head.
    let lone =
        |(index, byte): (usize, &u8)| *byte == b'\n' && (index == 0 || seen[index - 1] != b'\r');
    if seen.starts_with(b"\r") || seen.iter().enumerate().any(lone) {
        return Err(malformed("a line does not end with CRLF"));
    }
    if seen.len() > max || (length.is_none() && seen.len() == max) {
        return Err(too_large("the head of the request is too large"));
    }
    if length.is_none() {
        return Ok(None);
    }
    match head.parse(seen) {
        Ok(httparse::Status::Complete(parsed)) if Some(parsed) == length => Ok(length),
        Err(httparse::Error::TooManyHeaders) => Err(too_large("the request has too many headers")),
        _ => Err(malformed("the request is not HTTP/1.1")),
    }
}

/// `/path?query` with the characters that RFC 3986 allows there, and nothing else.
fn check_target(target: &str) -> Result<(), Reason> {
    let allowed =
        |byte: u8| byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?%".contains(&byte);
    let escapes = target.split('%').skip(1).all(|rest| {
        let digits = rest.as_bytes().get(..2);
        digits.is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
    });
    // Two slashes at the start would be the name of a host for some.
    if target.starts_with('/')
        && !target.starts_with("//")
        && target.bytes().all(allowed)
        && escapes
    {
        Ok(())
    } else {
        Err(malformed("the target of the request is not a path"))
    }
}

fn body_length(value: &str) -> Result<usize, Reason> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(malformed("the content-length is not a number"));
    }
    match value.parse() {
        Ok(length) if length <= GUEST_HTTP_LIMITS.max_body => Ok(length),
        _ => Err(too_large("the body of the request is too large")),
    }
}

/// The proxy's own answer, after which it hangs up.
pub fn answer(refused: &Refused) -> Vec<u8> {
    let problem = Problem::new(refused.code, refused.detail);
    let body = serde_json::to_vec(&problem).unwrap_or_default();
    let mut answer = format!(
        "HTTP/1.1 {} {}\r\ncontent-type: application/problem+json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n",
        problem.status,
        problem.title,
        body.len()
    )
    .into_bytes();
    answer.extend(body);
    answer
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::*;

    fn read(request: &str) -> Result<Option<(Request, usize)>, Refused> {
        Request::read(request.as_bytes(), &upgrades())
    }

    fn accept(request: &str) -> Request {
        let (request, length) = read(request).unwrap().unwrap();
        assert!(length > 0);
        request
    }

    fn rewritten(request: &str) -> String {
        String::from_utf8(accept(request).head()).unwrap()
    }

    fn reason(request: &str) -> GuestRefusal {
        match read(request) {
            Err(refused) => refused.reason,
            Ok(other) => panic!("{request:?} gave {other:?}"),
        }
    }

    #[test]
    fn a_request_is_written_again_from_its_parts() {
        let request = "POST /v1/vms?dryRun=true HTTP/1.1\r\nHost: evil.example:80\r\n\
                       Content-Type:   application/json \r\nCONTENT-LENGTH: 002\r\n\
                       Keep-Alive: 5\r\nConnection: Keep-Alive\r\nexpect: 100-Continue\r\n\
                       X-Request: a\tb\r\n\r\n{}";
        let (parsed, length) = read(request).unwrap().unwrap();
        assert_eq!(&request[length..], "{}");
        assert_eq!(
            (parsed.body, parsed.waits, parsed.upgrade),
            (2, true, false)
        );
        assert_eq!(
            String::from_utf8(parsed.head()).unwrap(),
            "POST /v1/vms?dryRun=true HTTP/1.1\r\nhost: berth\r\nconnection: close\r\n\
             content-length: 2\r\ncontent-type: application/json\r\nx-request: a\tb\r\n\r\n"
        );
    }

    /// Whether the guest may do it is berthd's decision.
    #[test]
    fn operations_that_guests_do_not_have_go_through() {
        for request in [
            "DELETE /v1/nodes/n1",
            "GET /v1/audit",
            "PUT /not/of/this/api",
        ] {
            let head = format!("{request} HTTP/1.1\r\nhost: berth\r\n\r\n");
            assert!(rewritten(&head).starts_with(request));
        }
    }

    #[test]
    fn only_streams_are_upgraded() {
        let request = |method: &str, path: &str| {
            format!(
                "{method} {path} HTTP/1.1\r\nhost: berth\r\nconnection: Upgrade\r\n\
                 upgrade: WebSocket\r\nsec-websocket-version: 13\r\nsec-websocket-key: k\r\n\r\n"
            )
        };
        for stream in ["console", "exec", "connect"] {
            let head = rewritten(&request("GET", &format!("/v1/vms/web/{stream}?port=22")));
            assert!(head.contains("\r\nconnection: upgrade\r\nupgrade: websocket\r\n"));
            assert!(head.contains("\r\nsec-websocket-key: k\r\n"));
        }
        for (method, path) in [
            ("GET", "/v1/vms/web"),
            ("GET", "/v1/vms/web/console/"),
            ("GET", "/v1/vms//console"),
            ("POST", "/v1/vms/web/console"),
        ] {
            let request = request(method, path);
            assert!(!accept(&request).upgrade);
            let head = rewritten(&request);
            assert!(head.contains("\r\nconnection: close\r\n"));
            assert!(
                !head.contains("upgrade") && !head.contains("websocket"),
                "{head}"
            );
        }
    }

    #[test]
    fn what_can_be_read_in_two_ways_is_refused() {
        let with = |header: &str| format!("GET / HTTP/1.1\r\nhost: berth\r\n{header}\r\n\r\n");
        for request in [
            with("transfer-encoding: chunked"),
            with("content-length: 1\r\ntransfer-encoding: chunked"),
            with("content-length: 1\r\ncontent-length: 1"),
            with("content-length: 1, 1"),
            with("content-length: +1"),
            with("content-length:"),
            with("content-length: 0x1"),
            with("host: other"),
            with("x: a\r\n b"),
            with("x : a"),
            with("x: \u{e9}"),
            with("x: a\u{0}b"),
            with("connection: content-type"),
            with("expect: miracles"),
            with("x: a\ny: b"),
            "GET / HTTP/1.1\nhost: berth\n\n".into(),
            "\r\nGET / HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "GET / HTTP/1.1\r\n\r\n".into(),
            "GET / HTTP/1.0\r\nhost: berth\r\n\r\n".into(),
            "GET  / HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "get / HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "CONNECT berth:80 HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "TRACE / HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "GET http://berth/ HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "GET //berth/v1 HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "GET /a#b HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "GET /%zz HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "GET /% HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
            "GET /\"x\" HTTP/1.1\r\nhost: berth\r\n\r\n".into(),
        ] {
            assert_eq!(reason(&request), GuestRefusal::Malformed, "{request:?}");
        }
    }

    #[test]
    fn a_guest_cannot_claim_to_be_somebody() {
        for name in berth_agent_proto::REFUSED_HEADERS {
            let name = name.replace('*', "x").to_uppercase();
            let request = format!("GET /v1/vms HTTP/1.1\r\nhost: b\r\n{name}: x\r\n\r\n");
            let refused = read(&request).unwrap_err();
            assert_eq!(refused.reason, GuestRefusal::RefusedHeader, "{name}");
            assert_eq!(refused.code.status(), 400);
            assert_eq!((&*refused.method, &*refused.target), ("GET", "/v1/vms"));
        }
    }

    #[test]
    fn everything_has_a_limit() {
        let limits = GUEST_HTTP_LIMITS;
        let head = |rest: &str| format!("GET / HTTP/1.1\r\nhost: berth\r\n{rest}");
        let body = |length| head(&format!("content-length: {length}\r\n\r\n"));
        assert_eq!(accept(&body(limits.max_body)).body, limits.max_body);
        assert_eq!(reason(&body(limits.max_body + 1)), GuestRefusal::TooLarge);
        let huge = head(&format!("content-length: {}\r\n\r\n", "9".repeat(100)));
        assert_eq!(reason(&huge), GuestRefusal::TooLarge);

        let headers = |count: usize| {
            let headers: String = (0..count).map(|n| format!("x{n}: y\r\n")).collect();
            head(&(headers + "\r\n"))
        };
        accept(&headers(limits.max_headers - 1));
        assert_eq!(reason(&headers(limits.max_headers)), GuestRefusal::TooLarge);

        let long = |size: usize| head(&format!("x: {}", "y".repeat(size - head("x: ").len())));
        assert_eq!(read(&long(limits.max_head - 1)), Ok(None));
        assert_eq!(reason(&long(limits.max_head)), GuestRefusal::TooLarge);
        accept(&(long(limits.max_head - 4) + "\r\n\r\n"));
        assert_eq!(
            reason(&(long(limits.max_head) + "\r\n\r\n")),
            GuestRefusal::TooLarge
        );
    }

    fn header() -> impl Strategy<Value = String> {
        let name = prop_oneof![
            prop::sample::select(vec![
                "Host",
                "content-length",
                "Connection",
                "upgrade",
                "Transfer-Encoding",
                "Expect",
                "authorization",
                "x-a",
            ])
            .prop_map(str::to_owned),
            "[!-~]{0,8}",
        ];
        let value = prop_oneof![
            prop::sample::select(vec!["1", "close", "upgrade", "websocket", "100-continue"])
                .prop_map(str::to_owned),
            "[ -~\t\r\n]{0,12}",
        ];
        let end = prop::sample::select(vec!["\r\n", "\r\n", "\r\n", "\r\n", "\n", "\r"]);
        (name, value, end).prop_map(|(name, value, end)| format!("{name}: {value}{end}"))
    }

    proptest! {
        /// A server that reads the new request finds exactly what was understood here, and one request.
        #[test]
        fn what_is_written_reads_the_same(
            method in prop::sample::select(vec!["GET", "POST", "DELETE", "get", "X"]),
            target in "/[ -~]{0,20}|[ -~]{0,8}",
            headers in vec(header(), 0..5),
        ) {
            let headers = headers.concat();
            let request = format!("{method} {target} HTTP/1.1\r\nhost: b\r\n{headers}\r\n");
            if let Ok(Some((understood, length))) = read(&request) {
                prop_assert!(length <= request.len());
                let head = understood.head();
                let mut parsed = [httparse::EMPTY_HEADER; 70];
                let mut parsed = httparse::Request::new(&mut parsed);
                let status = parsed.parse(&head).unwrap();
                prop_assert_eq!(status, httparse::Status::Complete(head.len()));
                prop_assert_eq!(parsed.method, Some(method));
                prop_assert_eq!(parsed.path, Some(&*target));
                let count = |name: &str| {
                    let headers = parsed.headers.iter();
                    headers.filter(|header| header.name.eq_ignore_ascii_case(name)).count()
                };
                prop_assert_eq!(count("host"), 1);
                prop_assert_eq!(count("connection"), 1);
                prop_assert_eq!(count("transfer-encoding"), 0);
                prop_assert!(count("content-length") <= 1);
                prop_assert!(parsed.headers.iter().all(|header| !is_refused_header(header.name)));
                // It passes its own filter.
                let again = Request::read(&head, &upgrades()).unwrap().unwrap().0;
                prop_assert_eq!(again.head(), head);
            }
        }

        #[test]
        fn garbage_never_panics(bytes in vec(any::<u8>(), 0..512)) {
            let _ = Request::read(&bytes, &upgrades());
            let mut late = b"GET / HTTP/1.1\r\nhost: b\r\n".to_vec();
            late.extend(bytes);
            let _ = Request::read(&late, &upgrades());
        }

        #[test]
        fn the_head_is_the_same_however_it_arrives(headers in vec(header(), 0..4), cut in any::<prop::sample::Index>()) {
            let request = format!("GET / HTTP/1.1\r\nhost: b\r\n{}\r\nrest", headers.concat());
            let start = &request[..cut.index(request.len())];
            // Nothing that comes later can turn a refusal into something else.
            if let Ok(Some(early)) = read(start) {
                prop_assert_eq!(read(&request).unwrap().unwrap(), early);
            }
            if read(start).is_err() {
                prop_assert!(read(&request).is_err());
            }
        }
    }
}
