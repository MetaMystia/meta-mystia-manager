//! 授权码交换：把浏览器回调拿到的一次性 `code` 交给下载服务，换回本工具的下载会话。
//!
//! OAuth `client_secret`、access token 和 refresh token 都只保存在下载服务端。

use crate::error::{ManagerError, Result, service_error};
use crate::i18n::{TextId, t, tf};

use serde::Deserialize;

/// 授权码交换成功后的账号资料与下载会话凭据。
pub struct DownloadSession {
    /// 换下载密钥用的会话令牌
    pub download_token: String,
    /// 昵称
    pub nickname: Option<String>,
    /// 服务端账号 ID
    pub user_id: String,
    /// 用户名
    pub username: String,
}

#[derive(Deserialize)]
struct SessionResponse {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    user: Option<SessionUser>,
}

#[derive(Deserialize)]
struct SessionUser {
    id: String,
    #[serde(default)]
    nickname: Option<String>,
    username: String,
}

/// 用一次性授权码、PKCE verifier、redirect URI 和 nonce 换取下载会话。
pub fn create_session(
    agent: &ureq::Agent,
    session_url: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    nonce: &str,
    code_verifier: &str,
) -> Result<DownloadSession> {
    let request_body = serde_json::json!({
        "client_id": client_id,
        "code": code,
        "code_verifier": code_verifier,
        "nonce": nonce,
        "redirect_uri": redirect_uri,
    });
    let request_body = serde_json::to_string(&request_body).map_err(|e| {
        ManagerError::OAuthLoginFailed(tf(
            TextId::Err_LoginBuildRequestFailed,
            &[("error", &e.to_string())],
        ))
    })?;

    // Agent 关闭了 http_status_as_error，因此 4xx/5xx 也会回到这里，由错误码决定提示。
    let response = agent
        .post(session_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send(request_body.as_str())
        .map_err(transport_error)?;

    let http_status = response.status().as_u16();
    let text = response.into_body().read_to_string().map_err(|e| {
        ManagerError::OAuthLoginFailed(tf(
            TextId::Err_LoginReadResponseFailed,
            &[("error", &e.to_string())],
        ))
    })?;
    let body: SessionResponse = serde_json::from_str(&text).map_err(|e| {
        ManagerError::OAuthLoginFailed(tf(
            TextId::Err_LoginParseResponseFailed,
            &[("error", &e.to_string())],
        ))
    })?;

    if !(200..300).contains(&http_status) || body.error.is_some() {
        return Err(service_error(
            t(TextId::Err_Op_Login),
            body.error.as_deref().unwrap_or_default(),
            http_status,
        ));
    }
    let (Some(download_token), Some(user)) = (body.token, body.user) else {
        return Err(service_error(
            t(TextId::Err_Op_Login),
            body.error.as_deref().unwrap_or_default(),
            http_status,
        ));
    };
    if download_token.is_empty() || user.id.is_empty() || user.username.is_empty() {
        return Err(ManagerError::OAuthLoginFailed(
            t(TextId::Err_LoginInvalid).to_string(),
        ));
    }

    Ok(DownloadSession {
        download_token,
        nickname: user.nickname,
        user_id: user.id,
        username: user.username,
    })
}

fn transport_error(error: ureq::Error) -> ManagerError {
    match error {
        ureq::Error::Io(_)
        | ureq::Error::ConnectionFailed
        | ureq::Error::HostNotFound
        | ureq::Error::Timeout(_) => {
            ManagerError::OAuthLoginFailed(t(TextId::Err_LoginOffline).to_string())
        }
        other => ManagerError::OAuthLoginFailed(tf(
            TextId::Err_LoginFailedDetail,
            &[("error", &other.to_string())],
        )),
    }
}
