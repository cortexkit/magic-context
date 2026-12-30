use std::time::Duration;

use cortexkit_bus_naming::federation::{HUB_API_PREFIX, HUB_MEMORY_FILE_STREAM};
use mc_share::hub::{Hub, Session, Unavailable};
use mc_share_nats::test_support::proxy::Gate;
use tokio::time::timeout;

use super::{connect, executable, until, Proxy, Server};

const CLOSE_WATCHDOG: Duration = Duration::from_millis(750);

#[tokio::test]
async fn close_joins_a_dropped_open_and_can_be_called_twice() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let mut arrivals = hub.arrivals();
    proxy.upstream(Gate::Hold);
    tokio::select! {
        _ = until(|| proxy.held_up() != 0) => {},
        result = hub.connect() => panic!("the held handshake finished: {result:?}"),
    }
    timeout(CLOSE_WATCHDOG, async {
        hub.close().await;
        hub.close().await;
    })
    .await
    .expect("close did not retire the opening thread");
    proxy.upstream(Gate::Discard);
    until(|| proxy.closes() == 1).await;
    assert!(
        !arrivals.has_changed().unwrap(),
        "there was no open session to end"
    );
    proxy.upstream(Gate::Pass);
    let id = connect(&mut hub).await;
    assert_eq!(hub.session(id).head().await, Ok(None));
    hub.close().await;
    assert!(*arrivals.borrow_and_update() > 0);
}

#[tokio::test]
async fn close_does_not_wait_for_a_hanging_request_to_get_a_reply() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let id = connect(&mut hub).await;
    proxy.hold_upstream_subject(format!(
        "{HUB_API_PREFIX}.STREAM.MSG.GET.{HUB_MEMORY_FILE_STREAM}"
    ));
    {
        let mut session = hub.session(id);
        tokio::select! {
            _ = until(|| proxy.held_up() != 0) => {},
            result = session.head() => panic!("the held request finished: {result:?}"),
        }
    }
    timeout(CLOSE_WATCHDOG, hub.close())
        .await
        .expect("close waited for the held request");
    // Let the proxy read the EOF without forwarding the held request.
    proxy.upstream(Gate::Discard);
    until(|| proxy.closes() == 1).await;
    assert_eq!(hub.session(id).head().await, Err(Unavailable::SessionOver));
}

#[tokio::test]
async fn the_scoped_login_switch_only_affects_new_dials() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let mut first = server.hub(0);
    let mut second = server.hub(1);
    let connected = connect(&mut first).await;
    server.refuse_login(0, true);
    assert_eq!(first.session(connected).head().await, Ok(None));
    connect(&mut second).await;
    first.close().await;
    assert_eq!(first.connect().await, Err(Unavailable::NoAnswer));
    server.refuse_login(0, false);
    assert_ne!(connect(&mut first).await, connected);
}
