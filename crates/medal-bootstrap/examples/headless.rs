//! Offline, in-process client. Uses temporary storage and an injected model.
use async_trait::async_trait;
use futures::stream;
use medal_bootstrap::{
    LaunchOptions,
    client::{Client, Launch},
    config::resolve_config,
};
use medal_core::{
    BoxStream, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ProviderError,
};
use medal_protocol::{AgentEvent, PolicyMode, StopReason};
use medal_provider::ModelCatalog;
use std::{error::Error, sync::Arc, time::Duration};

struct Offline;

#[async_trait]
impl ModelProvider for Offline {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::claude_5_6()
    }

    async fn stream(
        &self,
        _: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        Ok(Box::pin(stream::iter([
            Ok(ModelStreamEvent::TextDelta("hello from Medal".into())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let options = LaunchOptions {
        no_sandbox: true,
        mode: Some(PolicyMode::Standard),
        model: Some("claude-sonnet-5-6".into()),
        session_dir: Some(home.path().join("sessions")),
        no_skills: true,
        no_memory: true,
        ..LaunchOptions::new(workspace.path())
    };
    let mut config = resolve_config(
        &options,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    config.medal_home = home.path().into();
    config.cache_path = home.path().join("cache/models.dev.json");
    let mut launch = Launch::new(config);
    launch.provider = Some(Arc::new(Offline));
    let mut client = Client::new_session(launch).await?;

    // Optional capabilities can be checked before enabling UI controls.
    if let Some(configuration) = client.configuration() {
        configuration.refresh_context().await?;
    }
    let ack = client.set_policy_mode(PolicyMode::Plan).await?;
    if !matches!(
        ack,
        AgentEvent::PolicyModeChanged {
            current: PolicyMode::Plan,
            ..
        }
    ) {
        return Err("unexpected mode acknowledgement".into());
    }
    client.prompt("Say hello").await?;
    let mut text = String::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), client.events().recv())
            .await?
            .ok_or("session closed")?;
        match event {
            AgentEvent::ModelTextDelta { delta, .. } => text.push_str(&delta),
            AgentEvent::TurnCompleted {
                stop_reason: StopReason::EndTurn,
                ..
            } => break,
            AgentEvent::TurnCompleted { .. } => return Err("incomplete turn".into()),
            AgentEvent::Error { message, .. } => return Err(message.into()),
            AgentEvent::PolicyModeChanged { .. } => return Err("duplicate acknowledgement".into()),
            _ => {}
        }
    }
    client.shutdown().await;
    if text != "hello from Medal" {
        return Err("unexpected model output".into());
    }
    println!("{text}");
    Ok(())
}
