#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;

use bytes::Bytes;
use clipboard::ClipboardDecoder;
use clipboard::ClipboardItem;
use mux::ChannelIo;
use mux::ControlIo;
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
    let (proxy_addr, shutdown, _, _) = start_mux_pair_with_control(shape, false).await;
    (proxy_addr, shutdown)
}

type ControlEndpoints = (mpsc::Sender<Bytes>, mpsc::Receiver<Bytes>);

async fn start_mux_pair_with_control(
    shape: ShapeConfig,
    with_control: bool,
) -> (
    SocketAddr,
    watch::Sender<bool>,
    Option<ControlEndpoints>,
    Option<ControlEndpoints>,
) {
    let (c2s_tx, c2s_rx) = mpsc::channel::<Bytes>(64);
    let (s2c_tx, s2c_rx) = mpsc::channel::<Bytes>(64);

    let (client_ctrl, client_ep) = if with_control {
        let (in_tx, in_rx) = mpsc::channel::<Bytes>(64);
        let (out_tx, out_rx) = mpsc::channel::<Bytes>(64);
        (
            Some(ControlIo {
                inbound: in_tx,
                outbound: out_rx,
            }),
            Some((out_tx, in_rx)),
        )
    } else {
        (None, None)
    };

    let (server_ctrl, server_ep) = if with_control {
        let (in_tx, in_rx) = mpsc::channel::<Bytes>(64);
        let (out_tx, out_rx) = mpsc::channel::<Bytes>(64);
        (
            Some(ControlIo {
                inbound: in_tx,
                outbound: out_rx,
            }),
            Some((out_tx, in_rx)),
        )
    } else {
        (None, None)
    };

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
            server_ctrl,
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
            client_ctrl,
            config,
            shutdown_rx,
        )
        .await;
    });

    (proxy_addr, shutdown_tx, client_ep, server_ep)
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

#[tokio::test]
async fn clipboard_control_stream_bidirectional_with_fragmentation() {
    let tiny_chunks = ShapeConfig {
        rate: 0,
        burst: 0,
        min_chunk: 5,
        max_chunk: 11,
        jitter: std::time::Duration::ZERO,
    };
    let (_, shutdown, client_ep, server_ep) = start_mux_pair_with_control(tiny_chunks, true).await;
    let (client_tx, mut client_rx) = client_ep.unwrap();
    let (server_tx, mut server_rx) = server_ep.unwrap();

    let c2s_item = ClipboardItem::Text("local -> remote 剪切板测试".to_owned());
    client_tx.send(c2s_item.encode().unwrap()).await.unwrap();

    let mut server_decoder = ClipboardDecoder::new();
    let received_on_server = loop {
        let chunk = server_rx.recv().await.unwrap();
        server_decoder.push(&chunk);
        if let Some(item) = server_decoder.next_item().unwrap() {
            break item;
        }
    };
    assert_eq!(received_on_server, c2s_item);

    let s2c_item = ClipboardItem::Text("remote -> local ".repeat(512));
    server_tx.send(s2c_item.encode().unwrap()).await.unwrap();

    let mut client_decoder = ClipboardDecoder::new();
    let received_on_client = loop {
        let chunk = client_rx.recv().await.unwrap();
        client_decoder.push(&chunk);
        if let Some(item) = client_decoder.next_item().unwrap() {
            break item;
        }
    };
    assert_eq!(received_on_client, s2c_item);

    let _ = shutdown.send(true);
}
