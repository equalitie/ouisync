use crate::with_level;
use std::any::TypeId;
use tracing::{
    Dispatch, Event, Level, Metadata, Subscriber,
    level_filters::LevelFilter,
    span::{Attributes, Id, Record},
    subscriber::Interest,
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

/// [`Layer`] wrapper that makes [`Redacted`](crate::Redacted) values formatted by the inner layer
/// redacted or not according to the level of the event or span being processed.
///
/// Wrap the layer that formats the log output (e.g. `tracing_subscriber::fmt::layer()`) in it:
///
/// ```
/// use ouisync_redact::RedactLayer;
/// use tracing_subscriber::{fmt, layer::SubscriberExt};
///
/// let subscriber = tracing_subscriber::registry().with(RedactLayer::new(fmt::layer()));
/// ```
pub struct RedactLayer<L> {
    inner: L,
}

impl<L> RedactLayer<L> {
    pub fn new(inner: L) -> Self {
        Self { inner }
    }

    pub fn into_inner(self) -> L {
        self.inner
    }
}

fn span_level<S>(id: &Id, ctx: &Context<'_, S>) -> Option<Level>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    ctx.span(id).map(|span| *span.metadata().level())
}

fn with_span_level<S, R>(id: &Id, ctx: &Context<'_, S>, f: impl FnOnce() -> R) -> R
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    match span_level(id, ctx) {
        Some(level) => with_level(level, f),
        None => f(),
    }
}

impl<L, S> Layer<S> for RedactLayer<L>
where
    L: Layer<S>,
    S: Subscriber + for<'a> LookupSpan<'a>,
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
        with_level(*attrs.metadata().level(), || {
            self.inner.on_new_span(attrs, id, ctx)
        })
    }

    fn on_record(&self, span: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        with_span_level(span, &ctx, || {
            self.inner.on_record(span, values, ctx.clone())
        })
    }

    fn on_follows_from(&self, span: &Id, follows: &Id, ctx: Context<'_, S>) {
        self.inner.on_follows_from(span, follows, ctx)
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        with_level(*event.metadata().level(), || {
            self.inner.on_event(event, ctx)
        })
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        with_span_level(id, &ctx, || self.inner.on_enter(id, ctx.clone()))
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        with_span_level(id, &ctx, || self.inner.on_exit(id, ctx.clone()))
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let level = span_level(&id, &ctx);

        match level {
            Some(level) => with_level(level, || self.inner.on_close(id, ctx)),
            None => self.inner.on_close(id, ctx),
        }
    }

    fn on_id_change(&self, old: &Id, new: &Id, ctx: Context<'_, S>) {
        self.inner.on_id_change(old, new, ctx)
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
    use crate::redact;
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

    fn with_subscriber(f: impl FnOnce(&Buffer)) {
        let buffer = Buffer::default();
        let writer = buffer.clone();

        let subscriber = tracing_subscriber::registry()
            .with(LevelFilter::TRACE)
            .with(RedactLayer::new(
                fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || writer.clone()),
            ));

        tracing::subscriber::with_default(subscriber, || f(&buffer));
    }

    const SECRET: &str = "192.168.1.1";

    #[test]
    fn events() {
        with_subscriber(|buffer| {
            let value = redact(SECRET);

            tracing::error!(%value);
            tracing::warn!(?value);
            tracing::info!("value: {value}");

            let output = buffer.take();
            assert!(!output.contains(SECRET), "{output}");
            assert_eq!(output.matches(&format!("{value}")).count(), 2, "{output}");
            assert_eq!(output.matches(&format!("{value:?}")).count(), 1, "{output}");

            tracing::debug!(%value);
            tracing::trace!(?value);

            let output = buffer.take();
            assert!(output.contains(&format!("value={SECRET}")), "{output}");
            assert!(output.contains(&format!("value={SECRET:?}")), "{output}");
        });
    }

    #[test]
    fn spans() {
        with_subscriber(|buffer| {
            let value = redact(SECRET);

            let span = tracing::info_span!("info_span", %value);
            span.in_scope(|| tracing::debug!("inside info span"));

            let output = buffer.take();
            assert!(!output.contains(SECRET), "{output}");
            assert!(output.contains(&value.to_string()), "{output}");

            let span = tracing::debug_span!("debug_span", value = tracing::field::Empty);
            span.record("value", tracing::field::display(&value));
            span.in_scope(|| tracing::debug!("inside debug span"));

            let output = buffer.take();
            assert!(output.contains(SECRET), "{output}");
        });
    }
}
