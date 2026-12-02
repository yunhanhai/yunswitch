//! Compare a completed attempt with its saved channel at status-read time.
//! Only a keyed proof of the wire connection and its revision is retained.
use super::{own_listener_port, saved_target, AppType, Database, Provider, UniversalProvider};
use crate::proxy::http_client;
use http::header::AUTHORIZATION;
use serde_json::json;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ConfigurationProof(String);

#[derive(Clone, Copy)]
pub(crate) struct Observation {
    revision: u64,
    listener_port: u16,
}

impl Observation {
    pub(crate) fn new(db: &Database, listener_port: u16) -> Self {
        Self {
            revision: db.channel_config_revision(),
            listener_port,
        }
    }

    pub(crate) fn bind_attempt(
        self,
        provider: &Provider,
        url: &url::Url,
        model: Option<&str>,
        headers: &http::HeaderMap,
        client_revision: u64,
    ) -> Option<ConfigurationProof> {
        let channel_id =
            owner(provider).or_else(|| provider.id.strip_prefix("universal-codex-"))?;
        if own_listener_port(url, None, Some(self.listener_port))
            || headers.get_all(AUTHORIZATION).iter().count() != 1
            || [
                "cookie",
                "cookie2",
                "api-key",
                "x-api-key",
                "x-goog-api-key",
                "chatgpt-account-id",
                "openai-project",
                "openai-organization",
            ]
            .iter()
            .any(|name| headers.contains_key(*name))
        {
            return None;
        }
        connection_proof(
            channel_id,
            &provider.id,
            url,
            model?,
            headers.get(AUTHORIZATION)?,
            (self.revision, client_revision),
        )
    }
}

pub(crate) fn current(
    db: &Database,
    channel: &UniversalProvider,
    provider: &Provider,
    revision: u64,
) -> Option<ConfigurationProof> {
    let client_revision = http_client::configuration_revision()?;
    // Legacy generated children use a deterministic ID. Adopted children
    // must also point back to this channel through the explicit link.
    if owner(provider).is_none() && channel.has_adopted_child("codex") {
        return None;
    }
    let target = saved_target(db, channel, provider, &AppType::Codex).ok()?;
    if crate::proxy::providers::should_convert_codex_responses_to_chat(
        &target.provider,
        "/responses",
    ) || crate::proxy::providers::should_convert_codex_responses_to_anthropic(
        &target.provider,
        "/responses",
    ) {
        return None;
    }
    let proof = connection_proof(
        &channel.id,
        &provider.id,
        &target.url,
        &target.model,
        target.headers.get(AUTHORIZATION)?,
        (revision, client_revision),
    )?;
    (db.channel_config_revision() == revision
        && http_client::configuration_revision() == Some(client_revision))
    .then_some(proof)
}

fn owner(provider: &Provider) -> Option<&str> {
    provider.meta.as_ref()?.shared_channel_id.as_deref()
}

fn connection_proof(
    channel: &str,
    provider: &str,
    url: &url::Url,
    model: &str,
    authorization: &http::HeaderValue,
    revisions: (u64, u64),
) -> Option<ConfigurationProof> {
    super::super::linking::channel_snapshot_proof(json!({
        "purpose": "native-codex-proxy-completion-v1",
        "channel": channel,
        "provider": provider,
        "url": url.as_str(),
        "model": model,
        "authorization": authorization.to_str().ok()?,
        "revisions": revisions,
    }))
    .ok()
    .map(ConfigurationProof)
}
