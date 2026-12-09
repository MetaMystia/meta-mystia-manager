//! OIDC Discovery：只读取授权端点，其余 token 交换仍由服务端完成。

use crate::error::{ManagerError, Result};
use crate::http::build_metadata_agent;
use crate::i18n::{TextId, t, tf};
use crate::net::check_response_status;
use crate::ui::Ui;

use serde::Deserialize;

#[derive(Deserialize)]
struct DiscoveryDocument {
    authorization_endpoint: String,
    issuer: String,
}

/// 从 `issuer_url/.well-known/openid-configuration` 读取标准授权端点。
pub fn fetch_authorization_endpoint(ui: &dyn Ui, issuer_url: &str) -> Result<String> {
    let issuer_url = issuer_url.trim_end_matches('/');
    let discovery_url = format!("{issuer_url}/.well-known/openid-configuration");
    let agent = build_metadata_agent(&discovery_url);
    let response = agent.get(&discovery_url).call().map_err(|e| {
        ManagerError::OAuthLoginFailed(tf(
            TextId::Err_LoginFailedDetail,
            &[("error", &e.to_string())],
        ))
    })?;

    if let Some(err) =
        check_response_status(&response, ui, t(TextId::Err_Op_Login).to_string().as_str())
    {
        return Err(err);
    }

    let text = response.into_body().read_to_string().map_err(|e| {
        ManagerError::OAuthLoginFailed(tf(
            TextId::Err_LoginReadResponseFailed,
            &[("error", &e.to_string())],
        ))
    })?;
    let document: DiscoveryDocument = serde_json::from_str(&text).map_err(|e| {
        ManagerError::OAuthLoginFailed(tf(
            TextId::Err_LoginParseResponseFailed,
            &[("error", &e.to_string())],
        ))
    })?;
    let endpoint = document.authorization_endpoint.trim();
    if document.issuer.trim_end_matches('/') != issuer_url
        || !same_https_origin(issuer_url, endpoint)
        || endpoint.contains('#')
    {
        return Err(ManagerError::OAuthLoginFailed(
            t(TextId::Err_LoginInvalid).to_string(),
        ));
    }

    Ok(endpoint.to_string())
}

fn same_https_origin(left: &str, right: &str) -> bool {
    https_authority(left)
        .zip(https_authority(right))
        .is_some_and(|(left_authority, right_authority)| left_authority == right_authority)
}

fn https_authority(url: &str) -> Option<&str> {
    let rest = url
        .get(..8)
        .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
        .map(|_| &url[8..])?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next().unwrap_or(authority);

    (!host.is_empty()).then_some(host)
}
