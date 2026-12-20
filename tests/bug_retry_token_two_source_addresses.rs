//! A dial fails with `INVALID_TOKEN` when the client sends its first flight from two
//! source addresses and the server answers each with a QUIC `Retry`.
//!
//! Crates: iroh 1.7.0, noq 1.7.0.
//!
//! The steps:
//! 1. With no selected path, iroh sends the client's Initial to every known address of
//!    the remote:
//!    <https://github.com/n0-computer/iroh/blob/main/iroh/src/socket/remote_map/remote_state.rs>
//!    (`handle_msg_send_datagram`). A client with two interfaces sends it from two
//!    source addresses, A and B.
//! 2. The server answers each with a `Retry`. Each token is bound to the client address
//!    it was sent to (noq-proto `token.rs`, `TokenPayload::Retry { address, .. }`).
//! 3. The client takes the `Retry` from A and resends its Initial with token A.
//! 4. The `Retry` from B arrives while the client is still handshaking. In
//!    `Connection::handle_packet` (noq-proto `connection/mod.rs`), a packet that
//!    `decrypt_packet` returns `Ok` for moves path 0 to its source address ("server
//!    migrated to new remote"). A `Retry` is not protected, so `decrypt_packet` returns
//!    `Ok(None)` and the move happens before `process_packet` checks its integrity tag
//!    and drops it as a second `Retry` (RFC 9000 § 17.2.5.2). Path 0 now points at B.
//! 5. The client's next Initial, with token A, goes to B. The server checks the token
//!    against the source address, gets `InvalidRetryTokenError`, and closes with
//!    `INVALID_TOKEN` (noq-proto `endpoint.rs`, `handle_first_packet`). The dial fails.
//!
//! Step 4 needs the client to be in the Initial phase when the second `Retry` lands:
//! once a Handshake packet authenticates, `allow_server_migration` is false and the
//! late `Retry` is dropped. Loss of the Initial that carries the token keeps the client
//! there until its retransmission timer fires. With 10% random loss on both paths and
//! no other fault, 10 of 200 dials failed this way. With no loss at all, the race lost
//! 1 of 20 dials on loopback.
//!
//! Skipping the migration for a `Retry` alone is not a fix. Path 0 then keeps the
//! address iroh maps the remote to, and iroh sends the Initial with token A to every
//! known address, B included, with the same `INVALID_TOKEN` close. The fix we tested
//! moves path 0 only for the `Retry` that the client accepts: `handle_packet` skips
//! `Header::Retry`, and the `Header::Retry` branch of `process_decrypted_packet` moves
//! path 0 to the packet's address after its validity checks, when
//! `allow_server_migration` holds. With that change all 20 dials connect.
//!
//! Upstream: iroh#4114 reported this for multi-homed hosts. It was closed in June 2026
//! as no longer reproducible, on the belief that noq#608 fixed it. noq#608 moves the
//! handshake migration after authentication, but `decrypt_packet` returns `Ok` for a
//! `Retry`, so a `Retry` counts as authenticated there.
//!
//! Setup: one server at 127.0.0.1 and one client at 127.0.0.1. The client dials two
//! addresses, each a UDP forwarder. The forwarders send to the server from 127.0.0.3
//! and 127.0.0.5, so the server sees two client source addresses, as with a dual-homed
//! client. The server answers every attempt with no proven address with
//! `Incoming::retry`, as a server does under load. Two faults make the order fixed:
//! - path B holds the client's datagrams for 20 ms, so the server gets B's first flight
//!   after it has answered A's, and sends two `Retry` packets;
//! - path A drops the two datagrams the client sends after A's `Retry`: the Initial
//!   with token A. The client then waits for its retransmission timer, and B's `Retry`
//!   lands in that wait.
//!
//! Observed at 1.7.0 on Linux loopback: 20 of 20 dials fail with "received an invalid
//! Retry Token in a client Initial". The control runs the same faults over path A
//! alone and connects 20 of 20: the retransmission goes back to A.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, RelayMode};
use tokio::net::UdpSocket;
use tokio::task::AbortHandle;

const ALPN: &[u8] = b"iroh-tests/retry-two-sources";
const DIALS: usize = 20;
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// What a forwarder does to the datagrams the client sends towards the server.
#[derive(Debug, Clone, Copy)]
struct Faults {
    /// How long it holds each datagram.
    delay: Duration,
    /// How many datagrams it drops after it passes a `Retry` back to the client.
    drop_after_retry: usize,
}

/// Path A: lose the Initial that carries the token.
const LOSE_TOKEN_FLIGHT: Faults = Faults {
    delay: Duration::ZERO,
    drop_after_retry: 2,
};
/// Path B: arrive after path A.
const LATE: Faults = Faults {
    delay: Duration::from_millis(20),
    drop_after_retry: 0,
};

/// Whether `datagram` starts with a QUIC v1 `Retry` packet (RFC 9000 § 17.2.5).
fn is_retry(datagram: &[u8]) -> bool {
    datagram.first().is_some_and(|b| b & 0xf0 == 0xf0)
}

/// A UDP forwarder: the client sends to the returned address, and the server sees
/// `source` as the client's address.
struct Forwarder {
    addr: SocketAddr,
    tasks: [AbortHandle; 2],
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn forwarder(source: Ipv4Addr, server: SocketAddr, faults: Faults) -> Result<Forwarder> {
    let front = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let back = Arc::new(UdpSocket::bind((source, 0)).await?);
    let addr = front.local_addr()?;
    let client = Arc::new(Mutex::new(None::<SocketAddr>));
    let to_drop = Arc::new(AtomicUsize::new(0));

    let to_server = tokio::spawn({
        let (front, back, client, to_drop) =
            (front.clone(), back.clone(), client.clone(), to_drop.clone());
        async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((len, from)) = front.recv_from(&mut buf).await {
                *client.lock().unwrap() = Some(from);
                if to_drop
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    continue;
                }
                let datagram = buf[..len].to_vec();
                let back = back.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(faults.delay).await;
                    let _ = back.send_to(&datagram, server).await;
                });
            }
        }
    });
    let to_client = tokio::spawn(async move {
        let mut buf = vec![0u8; 65536];
        while let Ok((len, _)) = back.recv_from(&mut buf).await {
            if is_retry(&buf[..len]) {
                to_drop.store(faults.drop_after_retry, Ordering::SeqCst);
            }
            let client = *client.lock().unwrap();
            if let Some(client) = client {
                let _ = front.send_to(&buf[..len], client).await;
            }
        }
    });
    Ok(Forwarder {
        addr,
        tasks: [to_server.abort_handle(), to_client.abort_handle()],
    })
}

async fn bind(alpns: Vec<Vec<u8>>) -> Result<Endpoint> {
    Ok(Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?
        .alpns(alpns)
        .bind()
        .await?)
}

/// A server that answers every attempt with no proven address with a `Retry`, and
/// accepts the rest.
async fn retrying_server() -> Result<(Endpoint, SocketAddr)> {
    let server = bind(vec![ALPN.to_vec()]).await?;
    let addr = *server.bound_sockets().first().context("server socket")?;
    tokio::spawn({
        let server = server.clone();
        async move {
            while let Some(incoming) = server.accept().await {
                if !incoming.remote_addr_validated() {
                    if let Err(err) = incoming.retry() {
                        err.into_incoming().refuse();
                    }
                    continue;
                }
                tokio::spawn(async move {
                    if let Ok(accepting) = incoming.accept()
                        && let Ok(conn) = accepting.await
                    {
                        conn.closed().await;
                    }
                });
            }
        }
    });
    Ok((server, addr))
}

/// Dial `DIALS` times, each from a new client over new forwarders with `paths`, and
/// return the error of each failed dial.
async fn dial_all(paths: &[(Ipv4Addr, Faults)]) -> Result<Vec<String>> {
    let (server, server_addr) = retrying_server().await?;
    let mut failures = Vec::new();
    for i in 0..DIALS {
        let mut forwarders = Vec::new();
        for (source, faults) in paths {
            forwarders.push(forwarder(*source, server_addr, *faults).await?);
        }
        let addr = forwarders
            .iter()
            .fold(EndpointAddr::new(server.id()), |addr, f| {
                addr.with_ip_addr(f.addr)
            });
        let client = bind(vec![]).await?;
        match tokio::time::timeout(DIAL_TIMEOUT, client.connect(addr, ALPN)).await {
            Ok(Ok(conn)) => conn.close(0u32.into(), b"done"),
            Ok(Err(err)) => failures.push(format!("dial {i}: {err:#}")),
            Err(_) => failures.push(format!("dial {i}: timed out")),
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), client.close()).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), server.close()).await;
    Ok(failures)
}

fn report(case: &str, failures: &[String]) {
    println!("{case}: {} of {DIALS} dials failed", failures.len());
    for failure in failures.iter().take(3) {
        println!("  {failure}");
    }
}

const A: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);
const B: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 5);

#[tokio::test(flavor = "multi_thread")]
async fn second_retry_does_not_redirect_the_handshake() -> Result<()> {
    let failures = dial_all(&[(A, LOSE_TOKEN_FLIGHT), (B, LATE)]).await?;
    report("two source addresses", &failures);
    assert!(
        failures.is_empty(),
        "{} of {DIALS} dials failed",
        failures.len()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn control_one_source_address() -> Result<()> {
    let failures = dial_all(&[(A, LOSE_TOKEN_FLIGHT)]).await?;
    report("one source address", &failures);
    assert!(failures.is_empty());
    Ok(())
}
