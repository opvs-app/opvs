use std::fmt::Debug;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter};
use opvs_core::LogBuffer;

const DEFAULT_LOG_FILTER: &str = "info,lofty=error,webrtc=error,webrtc_ice=error,webrtc_mdns=error,webrtc_sctp=error,webrtc_dtls=error,webrtc_data=error,webrtc_util=error,turn=error,stun=error";

const NOISY_LOG_PREFIXES: &[&str] = &[
    "lofty", "webrtc", "turn", "stun", "mdns", "dtls", "sctp", "ice", "mio",
];

fn is_noisy_target(target: &str) -> bool {
    NOISY_LOG_PREFIXES.iter().any(|&prefix| {
        target
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('_'))
    })
}

fn is_internal_log_field(name: &str) -> bool {
    matches!(
        name,
        "log.target" | "log.module_path" | "log.file" | "log.line"
    )
}

struct FieldCollector {
    message: String,
    log_target: Option<String>,
    fields: Vec<String>,
}

impl Visit for FieldCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let name = field.name();
        if name == "message" {
            self.message = format!("{value:?}");
        } else if name == "log.target" {
            self.log_target = Some(format!("{value:?}").trim_matches('"').to_string());
        } else if !is_internal_log_field(name) {
            self.fields.push(format!("{name}={value:?}"));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let name = field.name();
        if name == "message" {
            self.message = value.to_string();
        } else if name == "log.target" {
            self.log_target = Some(value.to_string());
        } else if !is_internal_log_field(name) {
            self.fields.push(format!("{name}={value}"));
        }
    }
}

struct BufferLayer {
    buffer: LogBuffer,
}

impl<S: Subscriber> Layer<S> for BufferLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut collector = FieldCollector {
            message: String::new(),
            log_target: None,
            fields: Vec::new(),
        };
        event.record(&mut collector);

        let target = collector
            .log_target
            .as_deref()
            .unwrap_or_else(|| meta.target());

        if *meta.level() != Level::ERROR && is_noisy_target(target) {
            return;
        }

        let full_msg = match (collector.message.is_empty(), collector.fields.is_empty()) {
            (false, true) => collector.message,
            (false, false) => format!("{} ({})", collector.message, collector.fields.join(", ")),
            (true, false) => collector.fields.join(", "),
            (true, true) => String::new(),
        };

        self.buffer.push(meta.level().as_str(), target, full_msg);
    }
}

pub fn init_logging(buffer: LogBuffer) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer())
        .with(BufferLayer { buffer })
        .init();
}
