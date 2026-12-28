use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, WinHttpWriteData, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_QUERY_RAW_HEADERS_CRLF, WINHTTP_QUERY_STATUS_CODE,
};

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub set_cookies: Vec<String>,
    pub body: Vec<u8>,
}

/// Pure-Win32 WinHTTP HTTPS client (TLS via SChannel, automatic system proxy, zero OpenSSL).
pub struct WinHttpClient {
    user_agent: String,
    timeout_ms: i32,
    cookie_jar: Mutex<HashMap<String, String>>,
}

struct OwnedHandle(*mut c_void);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Debug, Clone)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("不支持的 URL 协议: {}", url);
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            (h.to_string(), port)
        } else {
            (authority.to_string(), if https { 443 } else { 80 })
        }
    } else {
        (authority.to_string(), if https { 443 } else { 80 })
    };
    if host.is_empty() {
        bail!("无效的 URL 主机: {}", url);
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

impl WinHttpClient {
    pub fn new(user_agent: impl Into<String>, timeout_ms: i32) -> Self {
        Self {
            user_agent: user_agent.into(),
            timeout_ms: timeout_ms.max(5_000),
            cookie_jar: Mutex::new(HashMap::new()),
        }
    }

    pub fn clear_cookies(&self) {
        self.cookie_jar.lock().unwrap().clear();
    }

    pub fn set_cookie_header(&self, cookie_pair: &str) {
        if let Some((k, v)) = cookie_pair.split_once('=') {
            self.cookie_jar
                .lock()
                .unwrap()
                .insert(k.trim().to_string(), v.trim().to_string());
        }
    }

    pub fn cookie_header(&self) -> Option<String> {
        let guard = self.cookie_jar.lock().unwrap();
        if guard.is_empty() {
            return None;
        }
        let s = guard
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        Some(s)
    }

    pub fn request(
        &self,
        method: &str,
        url: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        max_response_bytes: usize,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<HttpResponse> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            bail!("已取消请求");
        }
        let parsed = parse_url(url)?;
        let ua_w = to_wide(&self.user_agent);
        let session = OwnedHandle(unsafe {
            WinHttpOpen(
                PCWSTR(ua_w.as_ptr()),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        });
        if session.0.is_null() {
            bail!("WinHttpOpen 失败");
        }

        unsafe {
            let _ = WinHttpSetTimeouts(
                session.0,
                self.timeout_ms,
                self.timeout_ms,
                self.timeout_ms,
                self.timeout_ms,
            );
        }

        let host_w = to_wide(&parsed.host);
        let connect = OwnedHandle(unsafe {
            WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), parsed.port, 0)
        });
        if connect.0.is_null() {
            bail!("无法连接到主机 {}", parsed.host);
        }

        let method_w = to_wide(method);
        let path_w = to_wide(&parsed.path_and_query);
        let flags = if parsed.https {
            WINHTTP_FLAG_SECURE
        } else {
            Default::default()
        };
        let req = OwnedHandle(unsafe {
            WinHttpOpenRequest(
                connect.0,
                PCWSTR(method_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            )
        });
        if req.0.is_null() {
            bail!("WinHttpOpenRequest 失败");
        }

        let mut hdr_lines = String::new();
        let mut has_cookie = false;
        for (k, v) in extra_headers {
            if k.eq_ignore_ascii_case("cookie") {
                has_cookie = true;
            }
            hdr_lines.push_str(k);
            hdr_lines.push_str(": ");
            hdr_lines.push_str(v);
            hdr_lines.push_str("\r\n");
        }
        if !has_cookie {
            if let Some(cookie) = self.cookie_header() {
                hdr_lines.push_str("Cookie: ");
                hdr_lines.push_str(&cookie);
                hdr_lines.push_str("\r\n");
            }
        }
        let hdr_w = to_wide(&hdr_lines);
        let body_len = body.map(|b| b.len()).unwrap_or(0);

        let send_ok = unsafe {
            WinHttpSendRequest(
                req.0,
                if hdr_lines.is_empty() {
                    None
                } else {
                    Some(&hdr_w[..hdr_w.len() - 1])
                },
                None,
                0,
                body_len as u32,
                0,
            )
        };
        if send_ok.is_err() {
            bail!("网络请求发送失败 ({})", parsed.host);
        }

        if let Some(bytes) = body {
            let mut offset = 0usize;
            while offset < bytes.len() {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    bail!("已停止上传");
                }
                let end = (offset + 64 * 1024).min(bytes.len());
                let mut written = 0u32;
                let res = unsafe {
                    WinHttpWriteData(
                        req.0,
                        Some(bytes[offset..end].as_ptr() as *const c_void),
                        (end - offset) as u32,
                        &mut written,
                    )
                };
                if res.is_err() || written == 0 {
                    bail!("网络数据写入失败");
                }
                offset += written as usize;
            }
        }

        if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
            bail!("未收到服务器响应或请求超时");
        }

        // Query status code
        let mut status_buf = [0u16; 16];
        let mut status_len = (status_buf.len() * 2) as u32;
        let mut idx = 0u32;
        unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE,
                PCWSTR::null(),
                Some(status_buf.as_mut_ptr() as *mut c_void),
                &mut status_len,
                &mut idx,
            )
            .map_err(|_| anyhow!("读取 HTTP 状态码失败"))?;
        }
        let status_str = String::from_utf16_lossy(&status_buf[..(status_len as usize / 2)]);
        let status: u16 = status_str.trim().parse().unwrap_or(0);

        // Query raw headers
        let mut raw_len = 0u32;
        let mut idx2 = 0u32;
        let _ = unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_RAW_HEADERS_CRLF,
                PCWSTR::null(),
                None,
                &mut raw_len,
                &mut idx2,
            )
        };
        let mut headers = HashMap::new();
        let mut set_cookies = Vec::new();
        if raw_len > 0 && raw_len <= 256 * 1024 {
            let mut hbuf = vec![0u16; (raw_len as usize / 2) + 2];
            let mut idx3 = 0u32;
            if unsafe {
                WinHttpQueryHeaders(
                    req.0,
                    WINHTTP_QUERY_RAW_HEADERS_CRLF,
                    PCWSTR::null(),
                    Some(hbuf.as_mut_ptr() as *mut c_void),
                    &mut raw_len,
                    &mut idx3,
                )
            }
            .is_ok()
            {
                let htext = String::from_utf16_lossy(&hbuf[..(raw_len as usize / 2)]);
                for line in htext.split("\r\n").skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        let kl = k.trim().to_ascii_lowercase();
                        let vt = v.trim().to_string();
                        if kl == "set-cookie" {
                            if let Some(pair) = vt.split(';').next() {
                                self.set_cookie_header(pair);
                            }
                            set_cookies.push(vt);
                        } else {
                            headers.insert(kl, vt);
                        }
                    }
                }
            }
        }

        // Read response body
        let mut resp_body = Vec::new();
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                bail!("已取消请求");
            }
            let mut avail = 0u32;
            if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) }.is_err() {
                bail!("读取响应流失败");
            }
            if avail == 0 {
                break;
            }
            if resp_body.len() + avail as usize > max_response_bytes {
                bail!("响应过大");
            }
            let start_len = resp_body.len();
            resp_body.resize(start_len + avail as usize, 0);
            let mut read = 0u32;
            if unsafe {
                WinHttpReadData(
                    req.0,
                    resp_body[start_len..].as_mut_ptr() as *mut c_void,
                    avail,
                    &mut read,
                )
            }
            .is_err()
            {
                bail!("读取响应体失败");
            }
            resp_body.truncate(start_len + read as usize);
            if read == 0 {
                break;
            }
        }

        Ok(HttpResponse {
            status,
            headers,
            set_cookies,
            body: resp_body,
        })
    }
}
