use super::{BackendMsg, MimirApp};
use crate::{
    app::basket::{executable_orders, Pending},
    esi::endpoints::basket::{BasketClient, MAX_TYPES},
    industry_dag::make_vs_buy::basket::Snapshot,
};
use std::sync::Arc;

impl MimirApp {
    pub(super) fn drain_basket(&mut self) {
        let basket = &mut self.state.basket;
        if self.state.demo {
            basket.requested = false;
            basket.pending = None;
            return;
        }
        if !std::mem::take(&mut basket.requested) || basket.pending.is_some() {
            return;
        }
        let Some(selection) = basket.selection.clone() else {
            return;
        };
        if selection.types.len() > MAX_TYPES
            || selection.types.is_empty()
            || selection.hub != basket.hub
        {
            basket.error = Some("Check basket size and destination");
            return;
        }
        if self.basket_client.is_none() {
            self.basket_client = BasketClient::new();
        }
        let (Some(client), Some(runtime)) = (self.basket_client.clone(), self.runtime.as_ref())
        else {
            basket.error = Some("Market service unavailable");
            return;
        };
        let ticket = Arc::new(());
        let request = ticket.clone();
        let tx = self.tx.clone();
        let graph = self.state.gate_graph();
        let task = runtime.spawn(async move {
            let destination = selection.hub.destination;
            let ids = selection.types.into_iter().collect::<Vec<_>>();
            let mut books = client.fetch(destination.region, &ids).await;
            for book in books.values_mut() {
                book.orders = executable_orders(&book.orders, selection.hub, graph.as_deref());
            }
            tx.send(BackendMsg::BasketFetched {
                ticket: request,
                snapshot: Snapshot { destination, books },
            });
        });
        self.state.basket.pending = Some(Pending { ticket, task });
        tracing::debug!("[INDUSTRY] started station quote refresh");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::basket::{Selection, HUBS};
    use std::time::Duration;

    #[test]
    fn plan_quote_basket_destination_switch_aborts_worker_and_rejects_late_delivery() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut app = MimirApp::new(false, Default::default(), Some(runtime), None);
        let select = |hub| Selection {
            hub,
            product: 36,
            quantity: 1,
            release: "sample".into(),
            types: [34, 35, 36].into(),
        };
        app.state.basket.select(select(HUBS[0]));
        app.state.basket.refresh();
        // This runtime cannot execute a socket request before it is driven.
        app.drain_basket();
        let pending = app.state.basket.pending.as_ref().unwrap();
        let old = pending.ticket.clone();
        let abort = pending.task.abort_handle();
        app.state.basket.select(select(HUBS[1]));
        app.runtime.as_ref().unwrap().block_on(async {
            tokio::time::timeout(Duration::from_secs(1), async {
                while !abort.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        });
        app.state.basket.select(select(HUBS[0]));
        app.state.basket.refresh();
        app.drain_basket();
        app.state.basket.finish(
            &old,
            Snapshot {
                destination: HUBS[0].destination,
                books: Default::default(),
            },
        );
        assert!(app.state.basket.snapshot.is_none() && app.state.basket.loading());
    }

    #[test]
    fn plan_quote_basket_demo_never_creates_a_client() {
        let mut app = MimirApp::new(true, Default::default(), None, None);
        app.state.basket.requested = true;
        app.drain_basket();
        assert!(!app.state.basket.loading());
        assert!(app.basket_client.is_none());
    }
}
