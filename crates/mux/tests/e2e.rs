#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;

use bytes::Bytes;
use mux::ChannelIo;
use mux::MuxConfig;
use mux::run_client;
use mux::run_server;
use shape::ShapeConfig;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::sync::watch;

async fn spawn_echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });

    addr
}

async fn start_mux_pair(shape: ShapeConfig) -> (SocketAddr, watch::Sender<bool>) {
    let (c2s_tx, c2s_rx) = mpsc::channel::<Bytes>(64);
    let (s2c_tx, s2c_rx) = mpsc::channel::<Bytes>(64);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let config = MuxConfig {
        shape,
        ..MuxConfig::default()
    };

    let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = client_listener.local_addr().unwrap();

    let server_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
        let _ = run_server(
            ChannelIo {
                inbound: c2s_rx,
                outbound: s2c_tx,
            },
            config,
            server_shutdown,
        )
        .await;
    });

    tokio::spawn(async move {
        let _ = run_client(
            client_listener,
            ChannelIo {
                inbound: s2c_rx,
                outbound: c2s_tx,
            },
            config,
            shutdown_rx,
        )
        .await;
    });

    (proxy_addr, shutdown_tx)
}

#[tokio::test]
async fn socks5_end_to_end_with_aggressive_fragmentation() {
    let echo_addr = spawn_echo_server().await;
    // Force tiny 5-byte chunks so SOCKS5 greeting and CONNECT are fragmented across multiple frames.
    let tiny_chunks = ShapeConfig {
        rate: 0,
        burst: 0,
        min_chunk: 3,
        max_chunk: 5,
        jitter: std::time::Duration::ZERO,
    };
    let (proxy_addr, shutdown) = start_mux_pair(tiny_chunks).await;

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();

    let mut auth_reply = [0u8; 2];
    client.read_exact(&mut auth_reply).await.unwrap();
    assert_eq!(auth_reply, [0x05, 0x00]);

    let SocketAddr::V4(v4) = echo_addr else {
        panic!("expected IPv4 echo address");
    };
    let mut req = vec![0x05, 0x01, 0x00, 0x01];
    req.extend_from_slice(&v4.ip().octets());
    req.extend_from_slice(&v4.port().to_be_bytes());
    client.write_all(&req).await.unwrap();

    let mut rep = [0u8; 10];
    client.read_exact(&mut rep).await.unwrap();
    assert_eq!(rep[0], 0x05);
    assert_eq!(rep[1], 0x00);

    let payload = b"hello fragmented socks5 over virtual channel!";
    client.write_all(payload).await.unwrap();

    let mut echoed = vec![0u8; payload.len()];
    client.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, payload);

    let _ = shutdown.send(true);
}

#[tokio::test]
async fn socks4_concurrent_multiplexed_streams() {
    let echo_addr = spawn_echo_server().await;
    let (proxy_addr, shutdown) = start_mux_pair(ShapeConfig::disabled()).await;

    let SocketAddr::V4(v4) = echo_addr else {
        panic!("expected IPv4 echo address");
    };

    let mut tasks = Vec::new();
    for idx in 0..8u8 {
        tasks.push(tokio::spawn(async move {
            let mut client = TcpStream::connect(proxy_addr).await.unwrap();

            let mut req = vec![0x04, 0x01];
            req.extend_from_slice(&v4.port().to_be_bytes());
            req.extend_from_slice(&v4.ip().octets());
            req.push(0x00);
            client.write_all(&req).await.unwrap();

            let mut rep = [0u8; 8];
            client.read_exact(&mut rep).await.unwrap();
            assert_eq!(rep[1], 0x5a);

            let msg = vec![idx; 8192];
            client.write_all(&msg).await.unwrap();

            let mut echoed = vec![0u8; msg.len()];
            client.read_exact(&mut echoed).await.unwrap();
            assert_eq!(echoed, msg);
        }));
    }

    for task in tasks {
        task.await.unwrap();
    }

    let _ = shutdown.send(true);
}
