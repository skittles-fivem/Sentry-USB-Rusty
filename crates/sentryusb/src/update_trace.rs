//! Logging setup: the journal as before, and the update modules' events also
//! to the update log (`sentryusb_api::update_log`).

use std::fmt::Write;

use tracing::field::{Field, Visit};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, filter};

/// The journal shows what `journal` lets through. The update log has its own
/// filter, so a quieter RUST_LOG does not empty it.
pub fn init(journal: EnvFilter) {
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(journal))
        .with(update_layer(sentryusb_api::update_log::event))
        .init();
}

fn update_layer<S>(write: fn(&tracing::Level, &str, &str)) -> impl Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    UpdateLayer(write).with_filter(filter::filter_fn(|event| {
        *event.level() <= tracing::Level::INFO && sentryusb_api::update_log::is_update_target(event.target())
    }))
}

struct UpdateLayer(fn(&tracing::Level, &str, &str));

impl<S: tracing::Subscriber> Layer<S> for UpdateLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut text = Text::default();
        event.record(&mut text);
        (self.0)(event.metadata().level(), event.metadata().target(), &format!("{}{}", text.message, text.fields));
    }
}

#[derive(Default)]
struct Text {
    message: String,
    fields: String,
}

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _ = match field.name() {
            "message" => write!(self.message, "{value:?}"),
            name => write!(self.fields, " {name}={value:?}"),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn keep(level: &tracing::Level, target: &str, message: &str) {
        SEEN.lock().unwrap().push(format!("{level} {target} {message}"));
    }

    #[test]
    fn update_events_reach_the_log_whatever_the_journal_shows_and_others_do_not() {
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::sink).with_filter(EnvFilter::new("off")))
            .with(update_layer(keep));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "sentryusb_api::update", tries = 2, "downloading {}", "v1");
            tracing::warn!(target: "sentryusb::migrate", "slow");
            tracing::debug!(target: "sentryusb_api::update", "detail");
            tracing::info!(target: "sentryusb_api::ble", "paired");
        });
        assert_eq!(*SEEN.lock().unwrap(), ["INFO sentryusb_api::update downloading v1 tries=2", "WARN sentryusb::migrate slow"]);
    }
}
