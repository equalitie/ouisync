use crate::with_redaction;
use std::any::TypeId;
use tracing::{
    Dispatch, Event, Level, Metadata, Subscriber,
    level_filters::LevelFilter,
    span::{Attributes, Id, Record},
    subscriber::Interest,
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

/// [`Layer`] wrapper that turns redaction of [`Redacted`](crate::Redacted) values on or off,
/// according to the level of the event or span being processed by the inner layer.
///
/// Records at levels enabled by [`max_redacted_level`](Self::with_max_redacted_level) (by default
/// [`LevelFilter::INFO`], i.e. `ERROR`, `WARN` and `INFO`) are redacted, the more verbose ones
/// (by default `DEBUG` and `TRACE`) are not.
///
/// Wrap the layer that formats the log output (e.g. `tracing_subscriber::fmt::layer()`) in it:
///
/// ```
/// use ouisync_redact::RedactLayer;
/// use tracing::level_filters::LevelFilter;
/// use tracing_subscriber::{fmt, layer::SubscriberExt};
///
/// // Redact `ERROR`, `WARN` and `INFO` (the default):
/// let subscriber = tracing_subscriber::registry().with(RedactLayer::new(fmt::layer()));
///
/// // Redact only `ERROR` and `WARN`:
/// let subscriber = tracing_subscriber::registry()
///     .with(RedactLayer::new(fmt::layer()).with_max_redacted_level(LevelFilter::WARN));
/// ```
///
/// Note that span fields are formatted (and cached) when the span is created or recorded, so they
/// are redacted according to the level of the span, not of the events inside it.
pub struct RedactLayer<L> {
    inner: L,
    max_redacted_level: LevelFilter,
}

impl<L> RedactLayer<L> {
    /// Default value of [`max_redacted_level`](Self::with_max_redacted_level).
    pub const DEFAULT_MAX_REDACTED_LEVEL: LevelFilter = LevelFilter::INFO;

    pub fn new(inner: L) -> Self {
        Self {
            inner,
            max_redacted_level: Self::DEFAULT_MAX_REDACTED_LEVEL,
        }
    }

    /// Sets the most verbose level that is still redacted. Records at this level and the more
    /// severe ones are redacted, the more verbose ones are not. [`LevelFilter::OFF`] disables
    /// redaction completely, [`LevelFilter::TRACE`] redacts every level.
    pub fn with_max_redacted_level(self, level: LevelFilter) -> Self {
        Self {
            max_redacted_level: level,
            ..self
        }
    }

    pub fn into_inner(self) -> L {
        self.inner
    }

    fn redact(&self, level: &Level) -> bool {
        self.max_redacted_level >= *level
    }

    fn with_level<R>(&self, level: &Level, f: impl FnOnce() -> R) -> R {
        with_redaction(self.redact(level), f)
    }

    fn with_span_level<S, R>(&self, id: &Id, ctx: &Context<'_, S>, f: impl FnOnce() -> R) -> R
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        match ctx.span(id) {
            Some(span) => self.with_level(span.metadata().level(), f),
            None => f(),
        }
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
        self.with_level(attrs.metadata().level(), || {
            self.inner.on_new_span(attrs, id, ctx)
        })
    }

    fn on_record(&self, span: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        self.with_span_level(span, &ctx, || {
            self.inner.on_record(span, values, ctx.clone())
        })
    }

    fn on_follows_from(&self, span: &Id, follows: &Id, ctx: Context<'_, S>) {
        self.inner.on_follows_from(span, follows, ctx)
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        self.with_level(event.metadata().level(), || self.inner.on_event(event, ctx))
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        self.with_span_level(id, &ctx, || self.inner.on_enter(id, ctx.clone()))
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        self.with_span_level(id, &ctx, || self.inner.on_exit(id, ctx.clone()))
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let redact = ctx
            .span(&id)
            .map(|span| self.redact(span.metadata().level()));

        match redact {
            Some(redact) => with_redaction(redact, || self.inner.on_close(id, ctx)),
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
    use crate::{Redacted, redact};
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

    fn with_subscriber(max_redacted_level: Option<LevelFilter>, f: impl FnOnce(&Buffer)) {
        let buffer = Buffer::default();
        let writer = buffer.clone();

        let layer = RedactLayer::new(
            fmt::layer()
                .with_ansi(false)
                .with_writer(move || writer.clone()),
        );
        let layer = match max_redacted_level {
            Some(level) => layer.with_max_redacted_level(level),
            None => layer,
        };

        let subscriber = tracing_subscriber::registry()
            .with(LevelFilter::TRACE)
            .with(layer);

        tracing::subscriber::with_default(subscriber, || f(&buffer));
    }

    const SECRET: &str = "192.168.1.1";

    fn log_at(level: Level, value: &Redacted<&str>) {
        if level == Level::ERROR {
            tracing::error!(%value);
        } else if level == Level::WARN {
            tracing::warn!(%value);
        } else if level == Level::INFO {
            tracing::info!(%value);
        } else if level == Level::DEBUG {
            tracing::debug!(%value);
        } else {
            tracing::trace!(%value);
        }
    }

    #[test]
    fn events() {
        with_subscriber(None, |buffer| {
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
        with_subscriber(None, |buffer| {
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

    #[test]
    fn custom_max_redacted_level() {
        // (max redacted level, levels expected to be redacted)
        let cases = [
            (LevelFilter::OFF, &[][..]),
            (LevelFilter::ERROR, &[Level::ERROR][..]),
            (LevelFilter::WARN, &[Level::ERROR, Level::WARN][..]),
            (
                LevelFilter::TRACE,
                &[
                    Level::ERROR,
                    Level::WARN,
                    Level::INFO,
                    Level::DEBUG,
                    Level::TRACE,
                ][..],
            ),
        ];

        for (max_redacted_level, redacted) in cases {
            with_subscriber(Some(max_redacted_level), |buffer| {
                let value = redact(SECRET);

                for level in [
                    Level::ERROR,
                    Level::WARN,
                    Level::INFO,
                    Level::DEBUG,
                    Level::TRACE,
                ] {
                    log_at(level, &value);

                    let output = buffer.take();
                    assert_eq!(
                        !output.contains(SECRET),
                        redacted.contains(&level),
                        "max_redacted_level: {max_redacted_level}, level: {level}, output: {output}"
                    );
                }
            });
        }
    }
}
