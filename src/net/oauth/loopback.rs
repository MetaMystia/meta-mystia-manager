//! 本地回环回调服务。
//!
//! 只绑定本地回环 `127.0.0.1` 的临时端口，固定路径 `/oauth/callback`，收到一次有效回调即结束。
//! 回调可能是授权成功（带 `code` 与原始 `state`），
//! 也可能是用户在授权页取消（带 `error=access_denied` 与原始 `state`）。

use crate::error::{ManagerError, Result};
use crate::i18n::{TextId, t, tf};

use percent_encoding::percent_decode_str;
use std::{
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    thread::sleep,
    time::{Duration, Instant},
};

// 回调路径
/// 本地回调固定路径。
pub const CALLBACK_PATH: &str = "/oauth/callback";

// 监听与读取限制
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(30);
const CONNECTION_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST_BYTES: usize = 8 * 1024;

/// 一次登录回调的结果。
pub enum CallbackOutcome {
    /// 授权成功，附一次性授权码
    Authorized { code: String },
    /// 用户在授权页取消
    Cancelled,
    /// 授权服务返回了非取消类错误
    Failed { error: String },
    /// 等待超时
    TimedOut,
}

#[derive(Debug, PartialEq, Eq)]
enum CallbackRequest {
    Authorized {
        code: String,
        state: String,
    },
    Cancelled {
        state: Option<String>,
    },
    Failed {
        error: String,
        state: Option<String>,
    },
    /// 不是回调路径（例如浏览器自动请求 favicon），忽略
    Ignored,
    Malformed,
}

/// 监听回环临时端口的回调服务器。
pub struct CallbackServer {
    listener: TcpListener,
    port: u16,
}

impl CallbackServer {
    /// 绑定 `127.0.0.1` 的临时端口并设为非阻塞。
    pub fn bind() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| {
            ManagerError::OAuthLoginFailed(tf(
                TextId::Err_LoopbackListenFailed,
                &[("error", &e.to_string())],
            ))
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| {
                ManagerError::OAuthLoginFailed(tf(
                    TextId::Err_LoopbackReadPortFailed,
                    &[("error", &e.to_string())],
                ))
            })?
            .port();
        listener.set_nonblocking(true).map_err(|e| {
            ManagerError::OAuthLoginFailed(tf(
                TextId::Err_LoopbackSetOptionFailed,
                &[("error", &e.to_string())],
            ))
        })?;

        Ok(Self { listener, port })
    }

    /// 返回本地回调地址。
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{CALLBACK_PATH}", self.port)
    }

    /// 等待回调，直到拿到有效回调、调用方取消或超时。
    pub fn wait_for_callback(
        &self,
        expected_state: &str,
        timeout: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<CallbackOutcome> {
        let deadline = Instant::now() + timeout;

        loop {
            if cancelled() {
                return Ok(CallbackOutcome::Cancelled);
            }

            if Instant::now() >= deadline {
                return Ok(CallbackOutcome::TimedOut);
            }

            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(outcome) = handle_connection(stream, expected_state) {
                        return Ok(outcome);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    sleep(ACCEPT_POLL_INTERVAL);
                }
                Err(e) => {
                    return Err(ManagerError::OAuthLoginFailed(tf(
                        TextId::Err_LoopbackAcceptFailed,
                        &[("error", &e.to_string())],
                    )));
                }
            }
        }
    }
}

/// 处理一次连接；返回 `Some` 表示本次回调已经给出结论。
fn handle_connection(mut stream: TcpStream, expected_state: &str) -> Option<CallbackOutcome> {
    let _ = stream.set_read_timeout(Some(CONNECTION_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECTION_READ_TIMEOUT));

    let Some(request_target) = read_request_target(&mut stream) else {
        write_response(
            &mut stream,
            "400 Bad Request",
            t(TextId::Err_Page_UnreadableTitle),
            t(TextId::Err_Page_UnreadableBody),
            false,
        );
        return None;
    };

    match parse_request_target(&request_target) {
        CallbackRequest::Authorized { code, state } => {
            if state != expected_state {
                write_response(
                    &mut stream,
                    "400 Bad Request",
                    t(TextId::Err_Page_BadRequest),
                    "",
                    false,
                );
                return None;
            }

            write_response(
                &mut stream,
                "200 OK",
                t(TextId::Err_Page_Done),
                t(TextId::Err_Page_DoneBody),
                true,
            );
            Some(CallbackOutcome::Authorized { code })
        }
        CallbackRequest::Cancelled { state } => {
            if state.as_deref() != Some(expected_state) {
                write_response(
                    &mut stream,
                    "400 Bad Request",
                    t(TextId::Err_Page_BadRequest),
                    "",
                    false,
                );
                return None;
            }

            write_response(
                &mut stream,
                "200 OK",
                t(TextId::Err_Page_Cancelled),
                t(TextId::Err_Page_CancelledBody),
                false,
            );
            Some(CallbackOutcome::Cancelled)
        }
        CallbackRequest::Failed { error, state } => {
            if state.as_deref() != Some(expected_state) {
                write_response(
                    &mut stream,
                    "400 Bad Request",
                    t(TextId::Err_Page_BadRequest),
                    "",
                    false,
                );
                return None;
            }

            write_response(
                &mut stream,
                "200 OK",
                t(TextId::Err_Page_BadRequest),
                t(TextId::Err_Page_UnreadableBody),
                false,
            );
            Some(CallbackOutcome::Failed { error })
        }
        CallbackRequest::Ignored => {
            write_response(
                &mut stream,
                "404 Not Found",
                t(TextId::Err_Page_NotFound),
                "",
                false,
            );
            None
        }
        CallbackRequest::Malformed => {
            write_response(
                &mut stream,
                "400 Bad Request",
                t(TextId::Err_Page_BadParams),
                "",
                false,
            );
            None
        }
    }
}

fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];

    while buffer.len() < MAX_REQUEST_BYTES {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);

        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }

    let text = String::from_utf8_lossy(&buffer);
    let request_line = text.lines().next()?;
    let mut parts = request_line.split(' ');
    let method = parts.next()?;
    let target = parts.next()?;

    (method == "GET" && target.starts_with('/')).then(|| target.to_string())
}

fn parse_request_target(target: &str) -> CallbackRequest {
    let (path, query) = match target.split_once('?') {
        None => (target, ""),
        Some((path, query)) => (path, query),
    };
    if path != CALLBACK_PATH {
        return CallbackRequest::Ignored;
    }

    let mut error = None;
    let mut code = None;
    let mut state = None;

    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (raw_key, raw_value) = match pair.split_once('=') {
            None => (pair, ""),
            Some((key, value)) => (key, value),
        };
        let key = decode_query_component(raw_key);
        let value = decode_query_component(raw_value);

        match key.as_str() {
            "error" => error = Some(value),
            "state" => state = Some(value),
            "code" => code = Some(value),
            _ => {}
        }
    }

    if let Some(error) = error {
        return if error == "access_denied" {
            CallbackRequest::Cancelled { state }
        } else {
            CallbackRequest::Failed { error, state }
        };
    }

    match (code, state) {
        (Some(code), Some(state)) if !code.is_empty() && !state.is_empty() => {
            CallbackRequest::Authorized { code, state }
        }
        _ => CallbackRequest::Malformed,
    }
}

fn decode_query_component(value: &str) -> String {
    percent_decode_str(&value.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned()
}

/// 回写一个极简页面；浏览器可能提前断开，写失败不影响回调结论。
///
/// `auto_close` 为真时尝试关掉标签页：只有浏览器允许脚本关闭该标签时才会生效，
/// 不允许时页面继续显示提示。
fn write_response(stream: &mut TcpStream, status: &str, title: &str, hint: &str, auto_close: bool) {
    let script = if auto_close {
        "<script>try{window.open('', '_self', '');}catch(e){}window.close();</script>"
    } else {
        ""
    };
    let body = format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\
         <title>{title}</title></head><body><h1>{title}</h1><p>{hint}</p>{script}</body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );

    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}
