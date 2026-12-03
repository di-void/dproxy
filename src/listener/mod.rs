mod idle_copy;

use crate::telemetry::ActiveConns;
use idle_copy::copy_bidirectional_with_idle_timer;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout;

const DIAL_TIMEOUT_SECS: u64 = 5;
const IDLE_TIMEOUT_SECS: u64 = 300; // 5 minutes
const MAX_CONN_LIFETIME_SECS: u64 = 1800; // 30 minutes

pub async fn start(local_addr: SocketAddr, upstream_addr: SocketAddr) -> io::Result<()> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    // bind
    socket.bind(local_addr)?;

    // listen
    let listener = socket.listen(100)?; // max of 100 unaccepted tcp connections
    println!("Proxy is listening on: {:?}", listener.local_addr()?);
    let conns = ActiveConns::default();

    // connection loop
    loop {
        match listener.accept().await {
            Ok(conn) => {
                let (mut client, addr) = conn;
                let guard = conns.enter();
                println!("Accepted new client connection: {:?}", addr);

                tokio::spawn(async move {
                    let _guard = guard;
                    // dial upstream
                    match timeout(
                        Duration::from_secs(DIAL_TIMEOUT_SECS),
                        TcpStream::connect(&upstream_addr),
                    )
                    .await
                    {
                        Ok(res) => {
                            let mut upstream = match res {
                                Ok(up) => up,
                                Err(e) => {
                                    eprintln!(
                                        "Couldn't connect to upstream addr {upstream_addr:?}: {e}"
                                    );
                                    return;
                                }
                            };

                            // Dropping copy_bidirectional future on timeout drops both streams at task end,
                            // which closes both sockets.
                            match timeout(
                                Duration::from_secs(MAX_CONN_LIFETIME_SECS),
                                copy_bidirectional_with_idle_timer(
                                    &mut client,
                                    &mut upstream,
                                    Some(Duration::from_secs(IDLE_TIMEOUT_SECS)),
                                ),
                            )
                            .await
                            {
                                Ok(Ok((a, b))) => {
                                    println!("wrote {a} bytes from {addr:?} to {upstream_addr:?}");
                                    println!("wrote {b} bytes from {upstream_addr:?} to {addr:?}");
                                }
                                Ok(Err(e)) if e.kind() == io::ErrorKind::TimedOut => eprintln!(
                                    "[timeout] idle timeout reached, observed no traffic between {addr:?} and {upstream_addr:?}: {e}"
                                ),
                                Ok(Err(e)) => eprintln!(
                                    "Error while copying between {addr:?} and {upstream_addr:?}: {e}"
                                ),
                                Err(_) => eprintln!(
                                    "[timeout] Max lifetime reached, closing {addr:?} <-> {upstream_addr:?}"
                                ),
                            }
                        }
                        Err(_) => {
                            // timeout hit
                            eprintln!(
                                "[timeout] Couldn't connect to upstream endpoint: {upstream_addr}"
                            );
                        }
                    }
                });
            }
            Err(e) => {
                // EMFILE/ENFILE etc: accept fails instantly until an fd frees up, so back off
                // instead of spinning the CPU and flooding the log.
                eprintln!("Couldn't get client: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}
