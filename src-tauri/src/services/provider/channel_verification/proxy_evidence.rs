//! Compare a completed attempt with its saved channel at status-read time.
//! Only a keyed proof of the wire connection and its revision is retained.
use super::{own_listener_port, saved_target, AppType, Database, Provider, UniversalProvider};
use crate::proxy::http_client;
use http::header::{HeaderMap, HeaderValue};
use serde_json::json;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ConfigurationProof(String);

#[derive(Clone)]
pub(crate) struct Observation {
    app: AppType,
    revision: u64,
    listener_port: u16,
}

impl Observation {
    pub(crate) fn new(db: &Database, app: AppType, listener_port: u16) -> Self {
        Self {
            app,
            revision: db.channel_config_revision(),
            listener_port,
        }
    }

    pub(crate) fn bind_attempt(
        &self,
        provider: &Provider,
        url: &url::Url,
        model: Option<&str>,
        headers: &HeaderMap,
        client_revision: u64,
    ) -> Option<ConfigurationProof> {
        let channel_id = owner(provider).or_else(|| legacy_owner(provider, &self.app))?;
        if own_listener_port(url, None, Some(self.listener_port)) {
            return None;
        }
        let mut url = url.clone();
        if self.app == AppType::Claude {
            // The pinned Claude Code client uses this protocol flag on Messages.
            // Other query values may select a different route or credential.
            match url.query() {
                Some("beta=true") => url.set_query(None),
                None => {}
                _ => return None,
            }
        }
        connection_proof(
            &self.app,
            channel_id,
            &provider.id,
            &url,
            model?,
            authentication(&self.app, headers)?,
            (self.revision, client_revision),
        )
    }
}

pub(crate) fn current(
    db: &Database,
    channel: &UniversalProvider,
    provider: &Provider,
    app: &AppType,
    revision: u64,
) -> Option<ConfigurationProof> {
    if !matches!(app, AppType::Claude | AppType::Codex) {
        return None;
    }
    let client_revision = http_client::configuration_revision()?;
    // Legacy generated children use a deterministic ID. Adopted children
    // must also point back to this channel through the explicit link.
    if owner(provider).is_none()
        && (channel.has_adopted_child(app.as_str())
            || legacy_owner(provider, app) != Some(channel.id.as_str()))
    {
        return None;
    }
    let target = saved_target(db, channel, provider, app).ok()?;
    if match app {
        AppType::Claude => {
            target.url.query().is_some()
                || target
                    .provider
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.local_proxy_request_overrides.as_ref())
                    .is_some_and(|overrides| !overrides.headers.is_empty())
        }
        AppType::Codex => {
            crate::proxy::providers::should_convert_codex_responses_to_chat(
                &target.provider,
                "/responses",
            ) || crate::proxy::providers::should_convert_codex_responses_to_anthropic(
                &target.provider,
                "/responses",
            )
        }
        _ => return None,
    } {
        return None;
    }
    let proof = connection_proof(
        app,
        &channel.id,
        &provider.id,
        &target.url,
        &target.model,
        authentication(app, &target.headers)?,
        (revision, client_revision),
    )?;
    (db.channel_config_revision() == revision
        && http_client::configuration_revision() == Some(client_revision))
    .then_some(proof)
}

fn owner(provider: &Provider) -> Option<&str> {
    provider.meta.as_ref()?.shared_channel_id.as_deref()
}

fn legacy_owner<'a>(provider: &'a Provider, app: &AppType) -> Option<&'a str> {
    provider.id.strip_prefix(match app {
        AppType::Claude => "universal-claude-",
        AppType::Codex => "universal-codex-",
        _ => return None,
    })
}

fn authentication<'a>(
    app: &AppType,
    headers: &'a HeaderMap,
) -> Option<(&'static str, &'a HeaderValue)> {
    let name = if *app == AppType::Claude && headers.contains_key("x-api-key") {
        "x-api-key"
    } else {
        "authorization"
    };
    if headers.get_all(name).iter().count() != 1
        || [
            "authorization",
            "x-api-key",
            "cookie",
            "cookie2",
            "api-key",
            "proxy-authorization",
            "x-auth-token",
            "x-access-token",
            "x-goog-api-key",
            "chatgpt-account-id",
            "openai-project",
            "openai-organization",
        ]
        .iter()
        .any(|&other| other != name && headers.contains_key(other))
    {
        return None;
    }
    Some((name, headers.get(name)?))
}

fn connection_proof(
    app: &AppType,
    channel: &str,
    provider: &str,
    url: &url::Url,
    model: &str,
    (auth_header, credential): (&str, &HeaderValue),
    revisions: (u64, u64),
) -> Option<ConfigurationProof> {
    super::super::linking::channel_snapshot_proof(json!({
        "purpose": "native-channel-proxy-completion",
        "app": app.as_str(),
        "channel": channel,
        "provider": provider,
        "url": url.as_str(),
        "model": model,
        "authHeader": auth_header,
        "credential": credential.to_str().ok()?,
        "revisions": revisions,
    }))
    .ok()
    .map(ConfigurationProof)
}
