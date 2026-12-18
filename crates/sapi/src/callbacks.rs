use crate::context::{Permanent, ctx, with_ctx};
use crate::diagnostics::syslog_to_level;
use crate::types::{BodyCursor, BodyView, CgiBody, Chunks, RequestHeaders, ResponseHeaders};
use crate::*;
use ::http::header::{AUTHORIZATION, COOKIE, HeaderName, HeaderValue};
use core::slice;
use std::ffi::{CStr, CString, c_void};
use std::fmt::NumBuffer;
use std::os::raw::{c_char, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{null, null_mut};

// Catch panics at the FFI boundary so a failed request recycles instead of aborting the process.
// https://doc.rust-lang.org/reference/conditional-compilation.html#panic
#[cfg(panic = "abort")]
compile_error!("rapira_sapi needs panic = \"unwind\": callbacks::guard relies on catch_unwind");

pub fn guard<T>(default: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        tracing::error!(target: "rapira", "panic caught at the FFI boundary; default substituted");
        default
    })
}

/// Clamps `http_response_code` before casting to `u16`.
fn head_status(h: &sapi_headers_struct) -> u16 {
    if h.http_response_code != 0 {
        h.http_response_code.clamp(100, 599) as u16
    } else {
        200
    }
}

fn head_lines(h: &sapi_headers_struct) -> impl Iterator<Item = &sapi_header_struct> {
    let mut el: *mut _zend_llist_element = h.headers.head;
    std::iter::from_fn(move || {
        if el.is_null() {
            return None;
        }
        // SAFETY: `el` is a live `_zend_llist_element` whose trailing flexible array holds a `sapi_header_struct`.
        unsafe {
            let cur = el;
            el = (*cur).next;
            Some(&*(&raw const (*cur).data).cast::<sapi_header_struct>())
        }
    })
}

fn header_field(sh: &sapi_header_struct) -> Option<(HeaderName, HeaderValue)> {
    if sh.header.is_null() || sh.header_len == 0 {
        return None;
    }
    let line: &[u8] = unsafe { slice::from_raw_parts(sh.header as *const u8, sh.header_len) };
    let Some(field) = split_header_line(line) else {
        tracing::debug!(
            target: "php",
            "dropped unrepresentable response header: {}",
            String::from_utf8_lossy(line)
        );
        return None;
    };
    Some(field)
}

/// Parses an HTTP header line according to RFC 9110.
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.6.2
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.5
fn split_header_line(line: &[u8]) -> Option<(HeaderName, HeaderValue)> {
    let i: usize = line.iter().position(|&b| b == b':')?;
    let name = HeaderName::from_bytes(line[..i].trim_ascii()).ok()?;
    let value = HeaderValue::from_bytes(line[i + 1..].trim_ascii()).ok()?;
    Some((name, value))
}

/// Returns the separator for repeating `name`, or `None` for singleton fields.
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.3
/// https://www.rfc-editor.org/rfc/rfc6265#section-4.2.1
fn field_line_separator(name: &[u8]) -> Option<&'static [u8]> {
    const SINGLETON: [&[u8]; 6] = [
        b"authorization",
        b"proxy-authorization",
        b"content-type",
        b"content-length",
        b"referer",
        b"from",
    ];
    if SINGLETON.iter().any(|s| name.eq_ignore_ascii_case(s)) {
        None
    } else if name.eq_ignore_ascii_case(b"cookie") {
        Some(b"; ")
    } else {
        Some(b", ")
    }
}

/// Joins repeated lines of `name` into `buf` when allowed, returning the first line otherwise.
pub(crate) fn joined_field<'a>(
    headers: &'a RequestHeaders,
    name: &HeaderName,
    buf: &'a mut Vec<u8>,
) -> Option<&'a [u8]> {
    let mut values = headers.get_all(name).iter().map(HeaderValue::as_bytes);
    let first = values.next()?;
    let (Some(sep), Some(second)) = (
        field_line_separator(name.as_str().as_bytes()),
        values.next(),
    ) else {
        return Some(first);
    };
    buf.clear();
    buf.extend_from_slice(first);
    for value in std::iter::once(second).chain(values) {
        buf.extend_from_slice(sep);
        buf.extend_from_slice(value);
    }
    Some(buf)
}

/// Formats `HTTP_<FIELD>` on the stack when it fits, or on the heap for longer names.
/// https://www.rfc-editor.org/rfc/rfc3875#section-4.1.18
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.1
fn cgi_header_name<'a>(field: &[u8], stack: &'a mut [u8; 128], long: &'a mut Vec<u8>) -> &'a [u8] {
    let len = 5 + field.len();
    let name = if len <= stack.len() {
        &mut stack[..len]
    } else {
        long.resize(len, 0);
        long.as_mut_slice()
    };
    name[..5].copy_from_slice(b"HTTP_");
    for (dst, &b) in name[5..].iter_mut().zip(field) {
        *dst = if b == b'-' || b == b'.' {
            b'_'
        } else {
            b.to_ascii_uppercase()
        };
    }
    name
}

/// Owns header storage across calls into Zend, including a PHP bailout.
pub struct CgiHeaders {
    pub(crate) raw: RequestHeaders,
    pub(crate) cookie: Option<CString>,
    joined: Vec<u8>,
    long_name: Vec<u8>,
}

impl CgiHeaders {
    pub fn new(raw: RequestHeaders) -> Self {
        let mut joined = Vec::new();
        let cookie = joined_field(&raw, &COOKIE, &mut joined)
            .map(|v| crate::types::cgi_cstring("Cookie", v));
        Self {
            raw,
            cookie,
            joined,
            long_name: Vec::new(),
        }
    }

    /// Visit each field once. Group repeated values without extra lookups.
    fn visit_unique(&mut self, mut visit: impl FnMut(&[u8], &[u8], &mut Vec<u8>)) {
        if self.raw.len() == self.raw.keys_len() {
            for (name, value) in &self.raw {
                visit(
                    name.as_str().as_bytes(),
                    value.as_bytes(),
                    &mut self.long_name,
                );
            }
            return;
        }
        let joined = &mut self.joined;
        let long_name = &mut self.long_name;
        let cookie = self.cookie.as_deref().map(CStr::to_bytes);
        // http 1.6.0 groups values by identical HeaderName reference in entry order.
        // https://docs.rs/http/1.6.0/src/http/header/map.rs.html#2471-2503
        let mut fields = self.raw.iter().peekable();
        while let Some((name, first)) = fields.next() {
            let name_bytes = name.as_str().as_bytes();
            let mut rest = std::iter::from_fn(|| {
                fields
                    .next_if(|&(key, _)| std::ptr::eq(key, name))
                    .map(|(_, v)| v.as_bytes())
            });
            if name == COOKIE
                && let Some(c) = cookie
            {
                for _ in rest {}
                visit(name_bytes, c, long_name);
                continue;
            }
            let Some(second) = rest.next() else {
                visit(name_bytes, first.as_bytes(), long_name);
                continue;
            };
            if let Some(sep) = field_line_separator(name_bytes) {
                joined.clear();
                joined.extend_from_slice(first.as_bytes());
                joined.extend_from_slice(sep);
                joined.extend_from_slice(second);
                for val in rest {
                    joined.extend_from_slice(sep);
                    joined.extend_from_slice(val);
                }
                visit(name_bytes, joined.as_slice(), long_name);
            } else {
                for _ in rest {}
                visit(name_bytes, first.as_bytes(), long_name);
            }
        }
    }
}

#[inline]
unsafe fn sapi_head_status() -> u16 {
    head_status(unsafe { &(*rapira_sg()).sapi_headers })
}

/// # Safety
/// `buf` must point at `len` readable bytes and `aborted` at a writable `bool`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_ub_write(
    buf: *const c_char,
    len: usize,
    aborted: *mut bool,
) -> usize {
    guard(None, || {
        let data = unsafe { slice::from_raw_parts(buf.cast::<u8>(), len) };
        let Some(ex) = (unsafe { ctx() }) else {
            tracing::info!(target: "php", "{}", String::from_utf8_lossy(data));
            return Some(len);
        };
        match ex.write_body(data, || unsafe { sapi_head_status() }) {
            Ok(written) => Some(written),
            Err(()) => {
                // SAFETY: called on an active PHP thread; reads atomic EG(timed_out).
                if unsafe { crate::rapira_timed_out() } {
                    ex.mark_errored(true);
                }
                unsafe { *aborted = true };
                Some(0)
            }
        }
    })
    .unwrap_or_else(|| {
        unsafe { *aborted = true };
        0
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_abort_stream() {
    with_ctx((), CgiExchange::abort_open_stream);
}

/// # Safety
/// Called from C (`rapira_flush`) on an active PHP thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_flush() -> bool {
    guard(false, || {
        let Some(ex) = (unsafe { ctx() }) else {
            return true;
        };
        if ex.flush(|| unsafe { sapi_head_status() }) {
            return true;
        }
        // SAFETY: called on an active PHP thread; reads atomic EG(timed_out).
        if unsafe { crate::rapira_timed_out() } {
            ex.mark_errored(true);
        }
        false
    })
}

/// # Safety
/// `h` must be a valid `*mut sapi_headers_struct`.
pub unsafe extern "C" fn send_headers(h: *mut sapi_headers_struct) -> c_int {
    guard(SAPI_HEADER_SEND_FAILED as c_int, || {
        let Some(ex) = (unsafe { ctx() }) else {
            return SAPI_HEADER_SENT_SUCCESSFULLY as c_int;
        };
        // SAFETY: called on an active PHP thread inside a SAPI send_headers callback.
        if unsafe { crate::rapira_flush_failed() } {
            return SAPI_HEADER_SENT_SUCCESSFULLY as c_int;
        }
        // Keep headers open for a catch block. Returning failure here disables all
        // later output in php_output_header() (main/output.c).
        if !ex.head_committed() && unsafe { !(*rapira_eg()).exception.is_null() } {
            unsafe { (*rapira_sg()).headers_sent = Default::default() };
            return SAPI_HEADER_SENT_SUCCESSFULLY as c_int;
        }
        ex.send_headers(|| {
            let h = unsafe { &*h };
            let mut headers = ResponseHeaders::new();
            for (name, value) in head_lines(h).filter_map(header_field) {
                headers.append(name, value);
            }
            (head_status(h), headers)
        });
        SAPI_HEADER_SENT_SUCCESSFULLY as c_int
    })
}

pub(crate) unsafe extern "C" fn read_post(buf: *mut c_char, count: usize) -> usize {
    with_ctx(0, |ctx| {
        // SAFETY: PHP supplies a writable buffer for this read.
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), count) };
        ctx.req_mut().body.read_post(dst)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_buffer_form() {
    with_ctx((), |ctx| ctx.req_mut().body.buffer_form());
}

/// A stream opened between Worker requests has an empty body.
/// # Safety
/// `no_buffer` points to a writable flag in the PHP stream opener.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_body_open(view: u8, no_buffer: *mut bool) -> *mut c_void {
    guard(null_mut(), || {
        let Some(view) = BodyView::from_ffi(view) else {
            return null_mut();
        };
        // SAFETY: the PHP thread opens one cursor without a nested SAPI call.
        let cursor = match unsafe { ctx() } {
            Some(ctx) => ctx.req_mut().body.cursor(view),
            None => CgiBody::from(Chunks::default()).cursor(BodyView::Raw),
        };
        // SAFETY: the C opener owns the flag until this call returns.
        unsafe { *no_buffer = cursor.fixed_len().is_some() };
        Box::into_raw(Box::new(cursor)).cast()
    })
}

/// Reads up to `count` bytes from `cursor` into `buf`.
/// # Safety
/// `cursor` must be live and `buf` writable for `count` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_body_read(
    cursor: *mut c_void,
    buf: *mut c_char,
    count: usize,
) -> usize {
    guard(0, || {
        // SAFETY: PHP owns this cursor and its read buffer for the call.
        let cur = unsafe { &mut *cursor.cast::<BodyCursor>() };
        let dst = unsafe { slice::from_raw_parts_mut(buf.cast::<u8>(), count) };
        cur.read(dst)
    })
}

/// Seeks `cursor`, matching `php_stream_memory_seek`. Returns 0 on success, -1 on failure.
/// # Safety
/// `cursor` must be live and `newoffs` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_body_seek(
    cursor: *mut c_void,
    offset: i64,
    whence: c_int,
    newoffs: *mut i64,
) -> c_int {
    guard(-1, || {
        let cur = unsafe { &mut *cursor.cast::<BodyCursor>() };
        match cur.seek(offset, whence) {
            Some(pos) => {
                unsafe { *newoffs = pos };
                0
            }
            None => {
                unsafe { *newoffs = -1 };
                -1
            }
        }
    })
}

/// Returns the fixed size for `stat`, or zero for an empty or deferred input.
/// # Safety
/// `cursor` must be live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_body_len(cursor: *const c_void) -> usize {
    guard(0, || unsafe {
        (*cursor.cast::<BodyCursor>()).fixed_len().unwrap_or(0)
    })
}

/// Drops a `BodyCursor` created by `rapira_rs_body_open`.
/// # Safety
/// `cursor` must be live and dropped at most once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_body_drop(cursor: *mut c_void) {
    guard((), || {
        drop(unsafe { Box::from_raw(cursor.cast::<BodyCursor>()) });
    });
}

/// Returns the Authorization header of the bound request for `php_handle_auth_data` in `module.c`.
#[unsafe(no_mangle)]
pub extern "C" fn rapira_rs_authorization() -> *const c_char {
    with_ctx(null(), |ctx| {
        ctx.req()
            .authorization
            .as_ref()
            .map_or(null(), |a| a.as_ptr())
    })
}

pub(crate) unsafe extern "C" fn read_cookies() -> *mut c_char {
    with_ctx(null_mut(), |ctx| {
        ctx.req()
            .headers
            .cookie
            .as_ref()
            .map_or(null_mut(), |c| c.as_ptr() as *mut c_char)
    })
}

/// Maximum `$_SERVER` keys registered beyond `HTTP_*` entries.
const SERVER_VARS_MAX: u32 = 28;

pub(crate) unsafe extern "C" fn register_server_variables(track_vars_array: *mut zval) {
    let put_bytes = |name: &[u8], val: &[u8]| unsafe {
        rapira_register_known_stringl(
            crate::zend::ptr_or_empty(name),
            name.len(),
            crate::zend::ptr_or_empty(val),
            val.len(),
            track_vars_array,
        );
    };
    guard((), || {
        let Some(ctx) = (unsafe { ctx() }) else {
            unsafe { register_boot_variables(track_vars_array, put_bytes) };
            return;
        };
        let reqc = ctx.req_mut();
        let ht = unsafe { (*track_vars_array).value.arr };
        let put_interned = |name: Permanent, value: Permanent| unsafe {
            zend_hash_update(ht, name.as_ptr(), &mut value.zval());
        };
        let put = |name: Permanent, value: &[u8]| unsafe {
            rapira_hash_update_stringl(
                ht,
                name.as_ptr(),
                crate::zend::ptr_or_empty(value),
                value.len(),
            );
        };
        crate::env::with_pool_pairs(|env| {
            let size = SERVER_VARS_MAX + reqc.headers.raw.len() as u32 + env.len() as u32;
            unsafe { zend_hash_extend(ht, size, false) };
            for &(name, value) in env {
                put_interned(name, value);
            }
        });
        let s = crate::context::server_strings();
        let script = crate::context::script();
        let identity = crate::HttpIdentity::current();
        put_interned(s.php_self, script.server_script_name);
        let uri_bytes = reqc.uri.to_bytes();
        let doc_uri = &uri_bytes[..reqc.path_len];
        if doc_uri == b"/" {
            put_interned(s.document_uri, s.slash);
        } else {
            put(s.document_uri, doc_uri);
        }
        put_interned(s.document_root, script.server_document_root);
        let scheme = if reqc.https {
            s.scheme_https
        } else {
            s.scheme_http
        };
        put_interned(s.request_scheme, scheme);
        let mut ip_buf = [0u8; 39];
        let mut port_buf = NumBuffer::new();
        let remote_addr = crate::exchange::ip_text(reqc.remote.ip(), &mut ip_buf).as_bytes();
        let remote_port = reqc.remote.port().format_into(&mut port_buf).as_bytes();
        put(s.remote_host, remote_addr);
        put(s.remote_port, remote_port);
        // REMOTE_IDENT stays empty because no RFC 1413 lookup runs.
        // https://www.rfc-editor.org/rfc/rfc3875#section-4.1.10
        put_interned(s.remote_ident, s.empty);
        let method_bytes = reqc.method.to_bytes();
        match s.method(method_bytes) {
            Some(m) => put_interned(s.request_method, m),
            None => put(s.request_method, method_bytes),
        }
        if uri_bytes == b"/" {
            put_interned(s.request_uri, s.slash);
        } else {
            put(s.request_uri, uri_bytes);
        }
        let query_bytes = reqc.query.to_bytes();
        if query_bytes.is_empty() {
            put_interned(s.query_string, s.empty);
        } else {
            put(s.query_string, query_bytes);
        }
        put_interned(s.script_filename, script.server_filename);
        put_interned(s.script_name, script.server_script_name);
        match reqc.protocol {
            "HTTP/1.1" => put_interned(s.server_protocol, s.http_1_1),
            "HTTP/1.0" => put_interned(s.server_protocol, s.http_1_0),
            other => put(s.server_protocol, other.as_bytes()),
        }
        put_interned(s.server_software, s.rapira);
        put_interned(s.server_name, identity.server_name);
        put_interned(s.server_port, identity.server_port);
        put(s.remote_addr, remote_addr);
        put_interned(s.gateway_interface, s.cgi_1_1);
        if reqc.https {
            put_interned(s.https, s.on);
        } else {
            put_interned(s.https, s.empty);
        }

        let auth_type: &[u8] = reqc
            .headers
            .raw
            .get(AUTHORIZATION)
            .and_then(|v| {
                v.as_bytes()
                    .split(|b| b.is_ascii_whitespace())
                    .find(|s| !s.is_empty())
            })
            .unwrap_or(b"");
        if auth_type.is_empty() {
            put_interned(s.auth_type, s.empty);
        } else {
            put(s.auth_type, auth_type);
        }

        let auth_user = unsafe { (*rapira_sg()).request_info.auth_user };
        if !auth_user.is_null() {
            let user: &CStr = unsafe { CStr::from_ptr(auth_user as *const c_char) };
            put(s.remote_user, user.to_bytes());
        }

        if let Some(ct) = &reqc.ctype {
            put(s.content_type, ct.to_bytes());
        }

        let content_length = reqc.body.len;
        if content_length == 0 {
            put_interned(s.content_length, s.zero);
        } else {
            put(
                s.content_length,
                content_length.format_into(&mut NumBuffer::new()).as_bytes(),
            );
        }
        reqc.headers.visit_unique(|field, value, long_name| {
            if let Some(key) = s.http_header(field) {
                put(key, value);
            } else {
                let mut stack = [0; 128];
                let name = cgi_header_name(field, &mut stack, long_name);
                put_bytes(name, value);
            }
        });
    })
}

/// https://github.com/php/php-src/blob/php-8.5.11/sapi/cli/php_cli.c#L316-L347
unsafe fn register_boot_variables(track_vars_array: *mut zval, put: impl Fn(&[u8], &[u8])) {
    unsafe {
        if let Some(import) = php_import_environment_variables {
            import(track_vars_array);
        }
    }
    let Some(script) = crate::context::SCRIPT.get() else {
        return;
    };
    let path = script.filename().to_bytes();
    put(b"PHP_SELF", path);
    put(b"SCRIPT_NAME", path);
    put(b"SCRIPT_FILENAME", path);
    put(b"PATH_TRANSLATED", path);
    put(b"DOCUMENT_ROOT", b"");
}

pub(crate) unsafe extern "C" fn log_message(message: *const c_char, syslog_type: c_int) {
    guard((), || {
        if message.is_null() {
            return;
        }

        let s = unsafe { CStr::from_ptr(message).to_string_lossy() };
        crate::diagnostics::event_at!("php", syslog_to_level(syslog_type), "{s}");
    })
}

/// Returns true when the engine recorded a fatal error on the active request.
/// https://github.com/php/php-src/blob/php-8.5.11/main/main.c#L1393-L1540
pub(crate) fn fatal_error_recorded() -> bool {
    unsafe {
        let pg = rapira_pg();
        !(*pg).last_error_message.is_null() && (*pg).last_error_type & E_FATAL_ERRORS as c_int != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_header_line_parses_rfc_9110_headers() {
        struct Case {
            name: &'static str,
            line: &'static [u8],
            want: Option<(&'static str, &'static [u8])>,
        }
        let cases = [
            Case {
                name: "missing colon is rejected",
                line: b"no colon here",
                want: None,
            },
            Case {
                name: "empty name is rejected",
                line: b": value",
                want: None,
            },
            Case {
                name: "whitespace-only name is rejected",
                line: b"   : value",
                want: None,
            },
            Case {
                name: "name and value whitespace are trimmed",
                line: b"X-Trace :  hello  ",
                want: Some(("x-trace", b"hello")),
            },
            Case {
                name: "space in header name is rejected",
                line: b"Content Type: text/html",
                want: None,
            },
            Case {
                name: "control byte in value is rejected",
                line: b"X-Trace: \x01",
                want: None,
            },
            Case {
                name: "del byte in value is rejected",
                line: b"X-Trace: a\x7fb",
                want: None,
            },
            Case {
                name: "obs-text bytes stay legal in values",
                line: b"X-Bin: \xff\xfe",
                want: Some(("x-bin", b"\xff\xfe")),
            },
            Case {
                name: "underscores stay legal in names",
                line: b"X_Custom: 1",
                want: Some(("x_custom", b"1")),
            },
        ];
        for case in cases {
            let got = split_header_line(case.line);
            assert_eq!(
                got.as_ref().map(|(n, v)| (n.as_str(), v.as_bytes())),
                case.want,
                "{}",
                case.name
            );
        }
    }

    fn hdrs(lines: &[(&str, &str)]) -> RequestHeaders {
        let mut h = RequestHeaders::new();
        for (k, v) in lines {
            h.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                http::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn repeated_field_lines_join_per_field() {
        struct Case {
            name: &'static str,
            lines: &'static [(&'static str, &'static str)],
            field: &'static [u8],
            want: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "cookie joins on a semicolon",
                lines: &[
                    ("cookie", "a=1"),
                    ("x-forwarded-for", "1.2.3.4"),
                    ("Cookie", "b=2"),
                ],
                field: b"cookie",
                want: Some("a=1; b=2"),
            },
            Case {
                name: "list field joins on a comma",
                lines: &[
                    ("x-forwarded-for", "1.2.3.4"),
                    ("accept", "text/*"),
                    ("X-Forwarded-For", "5.6.7.8"),
                ],
                field: b"x-forwarded-for",
                want: Some("1.2.3.4, 5.6.7.8"),
            },
            Case {
                name: "single line passes through",
                lines: &[("accept", "text/*")],
                field: b"accept",
                want: Some("text/*"),
            },
            Case {
                name: "authorization keeps the first line",
                lines: &[
                    ("authorization", "Bearer one"),
                    ("Authorization", "Bearer two"),
                ],
                field: b"authorization",
                want: Some("Bearer one"),
            },
            Case {
                name: "content-type keeps the first line",
                lines: &[
                    ("content-type", "text/plain"),
                    ("content-type", "text/html"),
                ],
                field: b"content-type",
                want: Some("text/plain"),
            },
            Case {
                name: "absent field has no value",
                lines: &[("accept", "text/*")],
                field: b"referer",
                want: None,
            },
        ];
        for case in cases {
            let headers = hdrs(case.lines);
            let mut buf = Vec::new();
            let field = HeaderName::from_bytes(case.field).unwrap();
            let got = joined_field(&headers, &field, &mut buf);
            assert_eq!(got, case.want.map(str::as_bytes), "{}", case.name);
        }
    }

    #[test]
    fn cgi_header_vars_register_each_name_once() {
        let headers = hdrs(&[
            ("x-forwarded-for", "1.2.3.4"),
            ("cookie", "a=1"),
            ("referer", "https://first.example"),
            ("x-forwarded-for", "5.6.7.8"),
            ("cookie", "b=2"),
            ("referer", "https://second.example"),
        ]);
        let mut got = Vec::new();
        CgiHeaders::new(headers).visit_unique(|field, value, long| {
            let mut stack = [0; 128];
            let name = cgi_header_name(field, &mut stack, long);
            got.push((
                std::str::from_utf8(name).unwrap().to_owned(),
                String::from_utf8(value.to_vec()).unwrap(),
            ));
        });
        let want = [
            ("HTTP_X_FORWARDED_FOR", "1.2.3.4, 5.6.7.8"),
            ("HTTP_COOKIE", "a=1; b=2"),
            ("HTTP_REFERER", "https://first.example"),
        ]
        .map(|(n, v)| (n.to_owned(), v.to_owned()));
        assert_eq!(got, want);
    }

    /// The HTTP plugin keeps only ASCII letters, digits and hyphens in field names. Of these, only a hyphen becomes an underscore.
    #[test]
    fn cgi_header_name_rewrites_only_dash_and_dot() {
        struct Case {
            name: &'static str,
            raw: Vec<u8>,
            want: Vec<u8>,
        }
        let max_stack = vec![b'a'; 123];
        let min_heap = vec![b'b'; 124];
        let longer_heap = vec![b'c'; 130];
        let cases = [
            Case {
                name: "dash becomes underscore",
                raw: b"x-foo".to_vec(),
                want: b"HTTP_X_FOO".to_vec(),
            },
            Case {
                name: "underscore stays underscore",
                raw: b"x_foo".to_vec(),
                want: b"HTTP_X_FOO".to_vec(),
            },
            Case {
                name: "dot becomes underscore",
                raw: b"x.foo".to_vec(),
                want: b"HTTP_X_FOO".to_vec(),
            },
            Case {
                name: "tilde stays unchanged",
                raw: b"x~foo".to_vec(),
                want: b"HTTP_X~FOO".to_vec(),
            },
            Case {
                name: "123-byte field fits in the 128-byte stack buffer",
                raw: max_stack,
                want: [b"HTTP_".as_slice(), &[b'A'; 123]].concat(),
            },
            Case {
                name: "130-byte field allocates in the long buffer",
                raw: longer_heap,
                want: [b"HTTP_".as_slice(), &[b'C'; 130]].concat(),
            },
            Case {
                name: "124-byte field shrinks the long buffer without stale tail bytes",
                raw: min_heap,
                want: [b"HTTP_".as_slice(), &[b'B'; 124]].concat(),
            },
        ];
        let mut long = Vec::new();
        for case in cases {
            let mut stack = [0; 128];
            assert_eq!(
                cgi_header_name(&case.raw, &mut stack, &mut long),
                case.want.as_slice(),
                "{}",
                case.name
            );
        }
    }
}
