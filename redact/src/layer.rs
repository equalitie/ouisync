use crate::with_redaction;
use std::any::TypeId;
use tracing::{
    Dispatch, Event, Metadata, Subscriber,
    level_filters::LevelFilter,
    span::{Attributes, Id, Record},
    subscriber::Interest,
};
use tracing_subscriber::{Layer, layer::Context};

/// [`Layer`] wrapper that turns redaction of [`Redacted`](crate::Redacted) values on or off for
/// everything the inner layer outputs.
///
/// Wrap the layer that formats the log output (e.g. `tracing_subscriber::fmt::layer()`) in it:
///
/// ```
/// use ouisync_redact::RedactLayer;
/// use tracing_subscriber::{fmt, layer::SubscriberExt};
///
/// // Redact (e.g. in production):
/// let subscriber = tracing_subscriber::registry().with(RedactLayer::new(fmt::layer(), true));
///
/// // Don't redact (e.g. in tests):
/// let subscriber = tracing_subscriber::registry().with(RedactLayer::new(fmt::layer(), false));
/// ```
pub struct RedactLayer<L> {
    inner: L,
    redact: bool,
}

impl<L> RedactLayer<L> {
    /// Creates the layer. If `redact` is `true`, [`Redacted`](crate::Redacted) values in the
    /// output of `inner` are redacted, otherwise they are output as is.
    pub fn new(inner: L, redact: bool) -> Self {
        Self { inner, redact }
    }

    pub fn into_inner(self) -> L {
        self.inner
    }

    fn scope<R>(&self, f: impl FnOnce() -> R) -> R {
        with_redaction(self.redact, f)
    }
}

impl<L, S> Layer<S> for RedactLayer<L>
where
    L: Layer<S>,
    S: Subscriber,
{
    fn on_register_dispatch(&self, subscriber: &Dispatch) {
        self.inner.on_register_dispatch(subscriber)
    }

    fn on_layer(&mut self, subscriber: &mut S) {
        self.inner.on_layer(subscriber)
    }

    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        self.inner.register_callsite(metadata)
    }

    fn enabled(&self, metadata: &Metadata<'_>, ctx: Context<'_, S>) -> bool {
        self.inner.enabled(metadata, ctx)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        self.inner.max_level_hint()
    }

    fn event_enabled(&self, event: &Event<'_>, ctx: Context<'_, S>) -> bool {
        self.inner.event_enabled(event, ctx)
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        self.scope(|| self.inner.on_new_span(attrs, id, ctx))
    }

    fn on_record(&self, span: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        self.scope(|| self.inner.on_record(span, values, ctx))
    }

    fn on_follows_from(&self, span: &Id, follows: &Id, ctx: Context<'_, S>) {
        self.scope(|| self.inner.on_follows_from(span, follows, ctx))
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        self.scope(|| self.inner.on_event(event, ctx))
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        self.scope(|| self.inner.on_enter(id, ctx))
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        self.scope(|| self.inner.on_exit(id, ctx))
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        self.scope(|| self.inner.on_close(id, ctx))
    }

    fn on_id_change(&self, old: &Id, new: &Id, ctx: Context<'_, S>) {
        self.scope(|| self.inner.on_id_change(old, new, ctx))
    }

    unsafe fn downcast_raw(&self, id: TypeId) -> Option<*const ()> {
        if id == TypeId::of::<Self>() {
            Some(self as *const Self as *const ())
        } else {
            // SAFETY: Forwarding to the inner layer, which upholds the contract of `downcast_raw`
            // for the types it recognizes.
            unsafe { self.inner.downcast_raw(id) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Redacted;
    use std::{
        io,
        sync::{Arc, Mutex},
    };
    use tracing_subscriber::{fmt, layer::SubscriberExt};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Buffer {
        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
        }
    }

    impl io::Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn with_subscriber(redact: bool, f: impl FnOnce(&Buffer)) {
        let buffer = Buffer::default();
        let writer = buffer.clone();

        let layer = RedactLayer::new(
            fmt::layer()
                .with_ansi(false)
                .with_writer(move || writer.clone()),
            redact,
        );

        let subscriber = tracing_subscriber::registry()
            .with(LevelFilter::TRACE)
            .with(layer);

        tracing::subscriber::with_default(subscriber, || f(&buffer));
    }

    const SECRET: &str = "192.168.1.1";

    // Logs `value` in events and spans at all levels: 3 times via `Display` and 2 times via
    // `Debug` in events and 2 times via `Display` in spans (once as a span field, once recorded
    // later).
    fn log_all(value: &Redacted<&str>) {
        tracing::error!(%value);
        tracing::warn!(?value);
        tracing::info!("value: {value}");
        tracing::debug!(%value);
        tracing::trace!(?value);

        let span = tracing::info_span!("span", %value);
        span.in_scope(|| tracing::info!("inside span"));

        let span = tracing::debug_span!("recorded_span", value = tracing::field::Empty);
        span.record("value", tracing::field::display(value));
        span.in_scope(|| tracing::debug!("inside recorded span"));
    }

    #[test]
    fn redact_on() {
        with_subscriber(true, |buffer| {
            let value = Redacted::new(SECRET);
            log_all(&value);

            let output = buffer.take();
            assert!(!output.contains(SECRET), "{output}");
            assert_eq!(output.matches(&format!("{value}")).count(), 5, "{output}");
            assert_eq!(output.matches(&format!("{value:?}")).count(), 2, "{output}");
        });
    }

    #[test]
    fn redact_off() {
        with_subscriber(false, |buffer| {
            let value = Redacted::new(SECRET);
            log_all(&value);

            let output = buffer.take();
            assert!(!output.contains(&format!("{value}")), "{output}");
            assert!(!output.contains(&format!("{value:?}")), "{output}");
            assert_eq!(
                output.matches(&format!("value={SECRET}")).count(),
                4,
                "{output}"
            );
            assert_eq!(
                output.matches(&format!("value: {SECRET}")).count(),
                1,
                "{output}"
            );
            assert_eq!(
                output.matches(&format!("value={SECRET:?}")).count(),
                2,
                "{output}"
            );
        });
    }

    #[test]
    fn outside_of_layer_redacted() {
        with_subscriber(false, |_| {
            // Formatting outside of the subscriber is not affected by the layer.
            assert_ne!(Redacted::new(SECRET).to_string(), SECRET);
        });
    }
}
