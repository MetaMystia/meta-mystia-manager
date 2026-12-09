//! 东方夜雀食堂小助手 OAuth/OIDC 登录门禁。
//!
//! 只在交互式安装/升级前使用：先说明、再让用户确认，然后用系统浏览器完成授权，
//! 最后把回调中的一次性授权码交给下载服务换取本工具自己的下载会话。OAuth token
//! 始终只由服务端持有和刷新，本工具不保存 access token 或 refresh token。

mod crypto;
mod discovery;
mod exchange;
mod loopback;
mod pkce;

use crate::error::{ManagerError, Result};
use crate::http::build_agent_with_timeouts;
use crate::i18n::{TextId, t, tf};
use crate::net::remote_config;
use crate::platform;
use crate::telemetry;
use crate::ui::{Ui, UiEvent};

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use std::{
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};

const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const AGENT_GLOBAL_TIMEOUT: Duration = Duration::from_secs(30);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(60);
const OIDC_SCOPE: &str = "openid profile offline_access";

/// 一次登录会话（下载服务凭据仅保存在内存中）。
#[derive(Clone)]
pub struct AccountSession {
    /// 换下载密钥用的会话令牌，不写入诊断包
    pub download_token: String,
    /// 昵称
    pub nickname: Option<String>,
    /// 服务端账号 ID
    pub user_id: String,
    /// 用户名
    pub username: String,
}

impl AccountSession {
    /// 展示用名称：优先昵称，昵称为空时退回用户名。
    fn display_name(&self) -> String {
        match self.nickname.as_deref().map(str::trim) {
            Some(nickname) if !nickname.is_empty() => format!("{nickname}（{}）", self.username),
            _ => self.username.clone(),
        }
    }
}

static SESSION: OnceLock<Mutex<Option<AccountSession>>> = OnceLock::new();

/// 确保当前进程已登录。
///
/// - 已登录：直接复用当次会话并返回 `true`。
/// - 用户拒绝确认、在浏览器中取消或等待超时：返回 `false`，调用方回到操作菜单。
/// - 真正的失败（网络异常、客户端失效、账号不可用等）：返回 `Err`。
pub fn ensure_logged_in(ui: &dyn Ui, config_url: &str) -> Result<bool> {
    if current_account().is_some() {
        return Ok(true);
    }

    login(ui, config_url)
}

/// 取当前登录会话；未登录时返回 `None`。
pub fn current_account() -> Option<AccountSession> {
    let slot = SESSION
        .get()?
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    slot.clone()
}

/// 清除当前登录态；下载会话被服务端判定失效时调用，下次操作会重新登录。
pub fn clear_session() {
    if let Some(slot) = SESSION.get() {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// 当前登录态对应的下载会话 token（用于申请一次性下载密钥）。
pub fn current_download_token() -> Option<String> {
    current_account().map(|account| account.download_token)
}

fn login(ui: &dyn Ui, config_url: &str) -> Result<bool> {
    ui.emit(UiEvent::Message(t(TextId::Err_LoginIntro)))?;

    let config = remote_config::get(ui, config_url)?;

    if !ui.emit(UiEvent::OAuthAskOpenBrowser)?.bool()? {
        telemetry::report_event("OAuth.Login.Cancelled", Some("declined"));
        ui.emit(UiEvent::Message(t(TextId::Err_LoginCancelled)))?;
        return Ok(false);
    }

    let authorization_endpoint =
        discovery::fetch_authorization_endpoint(ui, &config.oauth.issuer_url)?;
    let server = loopback::CallbackServer::bind()?;
    let pkce = pkce::create_pkce_pair()?;
    let state = pkce::create_state()?;
    let nonce = pkce::create_nonce()?;
    let redirect_uri = server.redirect_uri();
    let authorize_url = create_authorize_url(
        &authorization_endpoint,
        &config.oauth.client_id,
        &redirect_uri,
        &state,
        &nonce,
        &pkce.code_challenge,
    );

    if platform::open_url(&authorize_url).is_err() {
        ui.emit(UiEvent::Message(&tf(
            TextId::Err_LoginManualUrl,
            &[("url", &authorize_url)],
        )))?;
    }
    ui.emit(UiEvent::Message(t(TextId::Err_LoginWaiting)))?;

    let cancelled = || ui.is_download_cancelled();
    let code = match server.wait_for_callback(&state, LOGIN_TIMEOUT, &cancelled)? {
        loopback::CallbackOutcome::Authorized { code } => {
            platform::focus_manager_window();

            code
        }
        loopback::CallbackOutcome::Cancelled => {
            telemetry::report_event("OAuth.Login.Cancelled", Some("cancelled"));
            ui.emit(UiEvent::Message(t(TextId::Err_LoginCancelled)))?;
            return Ok(false);
        }
        loopback::CallbackOutcome::Failed { error } => {
            telemetry::report_event("OAuth.Login.Failed", Some(&error));
            return Err(ManagerError::OAuthLoginFailed(
                t(TextId::Err_LoginInvalid).to_string(),
            ));
        }
        loopback::CallbackOutcome::TimedOut => {
            telemetry::report_event("OAuth.Login.Cancelled", Some("timeout"));
            ui.emit(UiEvent::Message(t(TextId::Err_LoginTimeout)))?;
            return Ok(false);
        }
    };

    let agent = build_agent_with_timeouts(
        &config.oauth.session_url,
        Some(AGENT_CONNECT_TIMEOUT),
        Some(AGENT_GLOBAL_TIMEOUT),
        Some(AGENT_GLOBAL_TIMEOUT),
    );
    let session = exchange::create_session(
        &agent,
        &config.oauth.session_url,
        &config.oauth.client_id,
        &code,
        &redirect_uri,
        &nonce,
        &pkce.code_verifier,
    )?;
    let session = AccountSession {
        download_token: session.download_token,
        nickname: session.nickname,
        user_id: session.user_id,
        username: session.username,
    };

    store_session(session.clone());
    telemetry::report_event("OAuth.Login.Success", Some(&session.user_id));
    ui.emit(UiEvent::Message(&tf(
        TextId::Err_LoginAs,
        &[("name", &session.display_name())],
    )))?;

    Ok(true)
}

fn encode_query_value(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

fn create_authorize_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    code_challenge: &str,
) -> String {
    let separator = if authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };

    format!(
        "{authorization_endpoint}{separator}client_id={}\
         &code_challenge={}\
         &code_challenge_method=S256\
         &nonce={}\
         &redirect_uri={}\
         &response_type=code\
         &scope={}\
         &state={}",
        encode_query_value(client_id),
        encode_query_value(code_challenge),
        encode_query_value(nonce),
        encode_query_value(redirect_uri),
        encode_query_value(OIDC_SCOPE),
        encode_query_value(state),
    )
}

fn store_session(session: AccountSession) {
    let slot = SESSION.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(session);
}
