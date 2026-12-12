//! Where a node's long-lived actors log: in the `node` span of the node's id as it is when
//! they log.
//!
//! The app sends a line to the node its `node` span names, read once when the span is made
//! (`src-tauri/src/logging.rs`). A node's id can change while its actors live on: the first
//! run's network switch renames the first node from zebrad-mainnet to zebrad-testnet and
//! keeps its runtime. A span made when the actors start would keep the old id, so the renamed
//! node's lines would reach no node, and once a Mainnet node is added under that id they would
//! land in its log (bugs-deferred row 22). So a node's span is made again from its spec when
//! its id changed.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use launcher_types::NodeId;
use tokio::sync::watch;

use crate::nodes::NodeSpec;

/// The span of what is logged about the node `id`: the app sends it to that node's log. It
/// has no parent, so a line about one node never sits in another node's span.
pub fn node_span(id: &NodeId) -> tracing::Span {
    tracing::info_span!(parent: None, "node", node = %id)
}

/// Where a long-lived task logs, as its configuration says.
#[derive(Clone, Debug, Default)]
pub enum LogSpan {
    /// In the span current where the task starts, as that span is then.
    #[default]
    Current,
    /// In the [`node_span`] of the node's id as it is each time the task logs.
    Node(watch::Receiver<NodeSpec>),
}

impl LogSpan {
    /// Resolves it where its task starts: [`LogSpan::Current`] takes the span current here.
    pub fn here(self) -> LiveSpan {
        match self {
            Self::Current => LiveSpan {
                span: tracing::Span::current(),
                node: None,
            },
            Self::Node(mut spec) => {
                let id = spec.borrow_and_update().id.clone();
                LiveSpan {
                    span: node_span(&id),
                    node: Some((spec, id)),
                }
            }
        }
    }
}

/// A [`LogSpan`] resolved where its task started.
#[derive(Clone, Debug)]
pub struct LiveSpan {
    span: tracing::Span,
    /// A node's spec, and the id `span` names.
    node: Option<(watch::Receiver<NodeSpec>, NodeId)>,
}

impl LiveSpan {
    /// The span to log in now. A node's is made again when its id changed since the last
    /// call; checking costs an atomic read while the spec is unchanged.
    pub fn get(&mut self) -> &tracing::Span {
        if let Some((spec, id)) = &mut self.node
            // A closed watch keeps its last spec, which may not have been seen yet.
            && spec.has_changed().unwrap_or(true)
        {
            let now = spec.borrow_and_update().id.clone();
            if now != *id {
                self.span = node_span(&now);
                *id = now;
            }
        }
        &self.span
    }

    /// `task`, polled each time in the span [`LiveSpan::get`] gives then.
    pub fn instrument<F: Future>(self, task: F) -> InSpan<F> {
        InSpan {
            task: Box::pin(task),
            span: self,
        }
    }
}

/// A task polled in its [`LiveSpan`]: what [`LiveSpan::instrument`] returns.
pub struct InSpan<F> {
    task: Pin<Box<F>>,
    span: LiveSpan,
}

impl<F> std::fmt::Debug for InSpan<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InSpan")
            .field("span", &self.span)
            .finish_non_exhaustive()
    }
}

impl<F: Future> Future for InSpan<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // `InSpan` is `Unpin`: the task is boxed.
        let this = &mut *self;
        let _entered = this.span.get().enter();
        this.task.as_mut().poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::Network;
    use tokio::sync::mpsc;
    use tracing::{
        Event, Subscriber,
        field::{Field, Visit},
        span,
    };
    use tracing_subscriber::{
        Layer,
        layer::{Context, SubscriberExt},
        registry::LookupSpan,
    };

    use super::*;

    /// Sends, for each event, the `node` field of the innermost span in its scope that has
    /// one, the way the app's log routing finds the node a line is about.
    struct NodeOfEvents(mpsc::UnboundedSender<Option<String>>);

    /// A span's `node` field.
    struct NodeField(String);

    #[derive(Default)]
    struct NodeVisitor(Option<String>);

    impl Visit for NodeVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "node" {
                self.0 = Some(format!("{value:?}"));
            }
        }
    }

    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for NodeOfEvents {
        fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
            let mut node = NodeVisitor::default();
            attrs.record(&mut node);
            if let (Some(node), Some(span)) = (node.0, ctx.span(id)) {
                span.extensions_mut().insert(NodeField(node));
            }
        }

        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            let node = ctx.event_scope(event).and_then(|mut scope| {
                scope.find_map(|span| span.extensions().get::<NodeField>().map(|n| n.0.clone()))
            });
            let _ = self.0.send(node);
        }
    }

    fn renamed(spec: &NodeSpec, id: &str) -> NodeSpec {
        NodeSpec {
            id: NodeId::new(id).expect("a valid id"),
            ..spec.clone()
        }
    }

    /// A task started as the node zebrad-mainnet logs as zebrad-testnet once its spec says
    /// so, and never in the span it was started in.
    #[tokio::test]
    async fn a_task_logs_under_the_nodes_id_as_it_is_when_it_logs() {
        let (tx, mut events) = mpsc::unbounded_channel();
        let _default =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(NodeOfEvents(tx)));
        let first = NodeSpec::first(Network::Mainnet);
        let (spec_tx, spec) = watch::channel(first.clone());
        let (go_tx, mut go) = mpsc::unbounded_channel::<()>();
        let task = tracing::info_span!("node", node = "zakura-mainnet").in_scope(|| {
            LogSpan::Node(spec).here().instrument(async move {
                while go.recv().await.is_some() {
                    tracing::info!("a line");
                }
            })
        });
        let task = tokio::spawn(task);

        go_tx.send(()).expect("the task waits");
        assert_eq!(
            events.recv().await.flatten().as_deref(),
            Some("zebrad-mainnet")
        );
        spec_tx.send_replace(renamed(&first, "zebrad-testnet"));
        go_tx.send(()).expect("the task waits");
        assert_eq!(
            events.recv().await.flatten().as_deref(),
            Some("zebrad-testnet")
        );
        drop(go_tx);
        task.await.expect("the task ends");
    }

    /// The registry renames a node, then drops its spec's sender: the rename it never polled
    /// in between still names the node.
    #[test]
    fn a_rename_just_before_the_spec_closes_still_names_the_node() {
        let first = NodeSpec::first(Network::Mainnet);
        let (spec_tx, spec) = watch::channel(first.clone());
        let mut live = LogSpan::Node(spec).here();
        spec_tx.send_replace(renamed(&first, "zebrad-testnet"));
        drop(spec_tx);
        live.get();
        let id = live.node.as_ref().map(|(_, id)| id.as_str());
        assert_eq!(id, Some("zebrad-testnet"));
    }
}

/// Test help: each event with the node the app's log routing sends it to.
#[cfg(test)]
pub(crate) mod testing {
    use tokio::sync::mpsc;
    use tracing::{
        Dispatch, Event, Level, Subscriber,
        field::{Field, Visit},
        span,
        subscriber::DefaultGuard,
    };
    use tracing_subscriber::{
        Layer,
        layer::{Context, SubscriberExt},
        registry::LookupSpan,
    };

    /// An event as the app's log routing sees it.
    #[derive(Clone, Debug)]
    pub struct Routed {
        pub level: Level,
        pub message: String,
        /// The node whose log it goes to: its own `node` field, or else that of the innermost
        /// span in its scope that has one, as `src-tauri/src/logging.rs` finds it.
        pub node: Option<String>,
    }

    /// Sends every event as [`Routed`].
    struct Route(mpsc::UnboundedSender<Routed>);

    /// A span's `node` field.
    struct NodeField(String);

    /// The `message` and `node` fields of an event or a span.
    #[derive(Default)]
    struct Fields {
        message: Option<String>,
        node: Option<String>,
    }

    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.record_str(field, &format!("{value:?}"));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            match field.name() {
                "message" => self.message = Some(value.to_string()),
                "node" => self.node = Some(value.to_string()),
                _ => {}
            }
        }
    }

    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Route {
        fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
            let mut fields = Fields::default();
            attrs.record(&mut fields);
            if let (Some(node), Some(span)) = (fields.node, ctx.span(id)) {
                span.extensions_mut().insert(NodeField(node));
            }
        }

        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            let node = fields.node.or_else(|| {
                ctx.event_scope(event)?
                    .find_map(|span| span.extensions().get::<NodeField>().map(|n| n.0.clone()))
            });
            let _ = self.0.send(Routed {
                level: *event.metadata().level(),
                message: fields.message.unwrap_or_default(),
                node,
            });
        }
    }

    /// Keeps [`capture`]'s subscriber the thread's default while it lives.
    pub struct Capture {
        _default: DefaultGuard,
        _second: Dispatch,
    }

    /// Sends what this thread logs, and what a thread that takes its subscriber logs, to the
    /// receiver while the [`Capture`] lives.
    pub fn capture() -> (Capture, mpsc::UnboundedReceiver<Routed>) {
        let (tx, rx) = mpsc::unbounded_channel();
        // With one dispatcher registered, tracing-core asks only the default of the thread
        // that first reaches a callsite whether it is interested, and keeps the answer: a test
        // on a thread without a subscriber that reaches a callsite first leaves it out. With
        // a second dispatcher, idle, it asks every one registered.
        let second = Dispatch::new(tracing_subscriber::registry());
        let default =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(Route(tx)));
        let capture = Capture {
            _default: default,
            _second: second,
        };
        (capture, rx)
    }

    /// The events received so far whose message contains `needle`.
    pub fn received(events: &mut mpsc::UnboundedReceiver<Routed>, needle: &str) -> Vec<Routed> {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| event.message.contains(needle))
            .collect()
    }
}
