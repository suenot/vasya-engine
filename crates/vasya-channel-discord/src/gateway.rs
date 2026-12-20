//! Live messages through `twilight-gateway`.

use crate::{api::to_msg, inbox::Msg};
use std::sync::Arc;
use twilight_gateway::{Event, EventTypeFlags, Intents, Shard, ShardId, StreamExt as _};

/// What a running gateway connection reports.
#[derive(Clone, Debug)]
pub enum GatewayEvent {
    /// "ready", "closed <code>" or "error".
    Status(String),
    Message(Msg),
}

pub type Sink = Arc<dyn Fn(GatewayEvent) + Send + Sync>;

/// Starts one gateway connection. The real one talks to Discord; tests start nothing.
pub trait Gateway: Send + Sync {
    fn start(&self, token: String, sink: Sink) -> tokio::task::AbortHandle;
}

pub struct TwilightGateway;

impl Gateway for TwilightGateway {
    fn start(&self, token: String, sink: Sink) -> tokio::task::AbortHandle {
        crate::ensure_crypto();
        tokio::spawn(async move {
            // MESSAGE_CONTENT is a privileged intent: it must be switched on for the bot in the
            // Discord developer portal, otherwise Discord closes the connection with 4014.
            let intents =
                Intents::GUILD_MESSAGES | Intents::DIRECT_MESSAGES | Intents::MESSAGE_CONTENT;
            let mut shard = Shard::new(ShardId::ONE, token, intents);
            let wanted =
                EventTypeFlags::READY | EventTypeFlags::MESSAGE_CREATE;
            sink(GatewayEvent::Status("connecting".into()));
            while let Some(item) = shard.next_event(wanted).await {
                match item {
                    Ok(Event::Ready(_)) => sink(GatewayEvent::Status("ready".into())),
                    Ok(Event::MessageCreate(m)) => sink(GatewayEvent::Message(to_msg(&m.message))),
                    Ok(Event::GatewayClose(frame)) => sink(GatewayEvent::Status(match frame {
                        Some(f) => format!("closed {}", f.code),
                        None => "closed".into(),
                    })),
                    Ok(_) => {}
                    Err(e) => {
                        tracing::debug!(error = %e, "discord gateway receive error");
                        sink(GatewayEvent::Status("error".into()));
                    }
                }
            }
            sink(GatewayEvent::Status("stopped".into()));
        })
        .abort_handle()
    }
}
