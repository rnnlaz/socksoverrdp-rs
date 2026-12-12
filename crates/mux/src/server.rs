use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use bytes::BytesMut;
use protocol::Frame;
use protocol::FrameDecoder;
use protocol::MAX_PAYLOAD_SIZE;
use socks::Handshake;
use socks::HandshakeStep;
use socks::Protocol;
use socks::TargetAddr;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::time;
use tracing::Instrument;
use tracing::debug;
use tracing::info;
use tracing::info_span;
use tracing::warn;

use crate::ChannelIo;
use crate::ConnMap;
use crate::ControlIo;
use crate::FrameWriter;
use crate::MuxConfig;
use crate::MuxError;
use crate::deliver_control;
use crate::deliver_frame;
use crate::spawn_control_pump;
use crate::spawn_writer;
use crate::wait_shutdown;

/// Runs the server-side multiplexer: decodes incoming DVC frames, performs SOCKS4/4a/5 handshakes,
/// and relays TCP streams to target hosts until the channel closes or shutdown is signaled.
pub async fn run_server(
    mut io: ChannelIo,
    control: Option<ControlIo>,
    config: MuxConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), MuxError> {
    let (writer, writer_handle) = spawn_writer(io.outbound, config, shutdown.clone());
    let (control_in, control_handle) = match control {
        Some(ctrl) => {
            let handle = spawn_control_pump(ctrl.outbound, writer.clone(), shutdown.clone());
            (Some(ctrl.inbound), Some(handle))
        }
        None => (None, None),
    };
    let conns: ConnMap = Arc::new(Mutex::new(HashMap::new()));
    let mut decoder = FrameDecoder::new();

    let result = 'demux: loop {
        let chunk = tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown) => break Ok(()),
            maybe = io.inbound.recv() => match maybe {
                Some(data) => data,
                None => break Ok(()),
            },
        };

        if chunk.is_empty() {
            continue;
        }

        decoder.push(&chunk);
        loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    let conn_id = frame.conn_id;
                    if conn_id == protocol::CONTROL_CONN_ID {
                        if let Some(tx) = &control_in {
                            deliver_control(tx, frame.payload, config.write_timeout).await;
                        }
                        continue;
                    }
                    let tx =
                        get_or_spawn_connection(conn_id, &conns, &writer, config, shutdown.clone())
                            .await;
                    deliver_frame(conn_id, &tx, frame, config.write_timeout, &conns, &writer).await;
                }
                Ok(None) => break,
                Err(err) => break 'demux Err(MuxError::Protocol(err)),
            }
        }
    };

    if let Some(handle) = control_handle {
        handle.abort();
    }
    conns.lock().await.clear();
    drop(writer);
    let _ = writer_handle.await;
    result
}

async fn get_or_spawn_connection(
    conn_id: u32,
    conns: &ConnMap,
    writer: &FrameWriter,
    config: MuxConfig,
    shutdown: watch::Receiver<bool>,
) -> mpsc::Sender<Frame> {
    let mut map = conns.lock().await;
    if let Some(tx) = map.get(&conn_id) {
        return tx.clone();
    }

    let (tx, rx) = mpsc::channel(config.conn_queue_capacity);
    map.insert(conn_id, tx.clone());
    drop(map);

    let conns_clone = Arc::clone(conns);
    let writer_clone = writer.clone();
    let span = info_span!("conn", conn_id = format_args!("{conn_id:08x}"));

    tokio::spawn(
        async move {
            handle_connection(conn_id, rx, writer_clone, config, shutdown).await;
            conns_clone.lock().await.remove(&conn_id);
        }
        .instrument(span),
    );

    tx
}

async fn handle_connection(
    conn_id: u32,
    mut rx: mpsc::Receiver<Frame>,
    writer: FrameWriter,
    config: MuxConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    let handshake_res = time::timeout(
        config.handshake_timeout,
        perform_handshake(conn_id, &mut rx, &writer, &mut shutdown),
    )
    .await;

    let Some((protocol, target, leftover)) = (match handshake_res {
        Ok(Some(parsed)) => Some(parsed),
        Ok(None) => None,
        Err(_) => {
            debug!("SOCKS handshake timed out");
            writer.send_close(conn_id).await;
            None
        }
    }) else {
        return;
    };

    info!(?protocol, %target, "connecting to target");
    let ipv6 = target.is_ipv6();

    let stream = match connect_target(&target, config.connect_timeout).await {
        Ok(stream) => {
            let reply = socks::connect_succeeded_reply(protocol, ipv6);
            if !writer.send_data(conn_id, reply).await {
                return;
            }
            stream
        }
        Err(err) => {
            warn!(%target, error = %err, "target connect failed");
            let refused = err.kind() == ErrorKind::ConnectionRefused;
            let reply = socks::connect_failed_reply(protocol, ipv6, refused);
            writer.send_data_and_close(conn_id, reply).await;
            return;
        }
    };

    let (mut reader, mut tcp_writer) = stream.into_split();
    if !leftover.is_empty() && tcp_writer.write_all(&leftover).await.is_err() {
        writer.send_close(conn_id).await;
        return;
    }

    let writer_up = writer.clone();
    let mut shutdown_up = shutdown.clone();
    let target_to_channel = async move {
        let mut buf = BytesMut::with_capacity(MAX_PAYLOAD_SIZE);
        loop {
            buf.clear();
            let read_res = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown_up) => break,
                res = reader.read_buf(&mut buf) => res,
            };
            match read_res {
                Ok(0) => break,
                Ok(_) => {
                    if !writer_up.send_data(conn_id, buf.split().freeze()).await {
                        break;
                    }
                }
                Err(err) => {
                    debug!(error = %err, "target read error");
                    break;
                }
            }
        }
    };

    let channel_to_target = async move {
        loop {
            let frame = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                maybe = rx.recv() => match maybe {
                    Some(frame) => frame,
                    None => break,
                },
            };

            if !frame.payload.is_empty() && tcp_writer.write_all(&frame.payload).await.is_err() {
                break;
            }
            if frame.close {
                break;
            }
        }
        let _ = tcp_writer.shutdown().await;
    };

    tokio::select! {
        _ = target_to_channel => {}
        _ = channel_to_target => {}
    }

    writer.send_close(conn_id).await;
}

async fn perform_handshake(
    conn_id: u32,
    rx: &mut mpsc::Receiver<Frame>,
    writer: &FrameWriter,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<(Protocol, TargetAddr, Bytes)> {
    let mut hs = Handshake::new();

    loop {
        let frame = tokio::select! {
            biased;
            _ = wait_shutdown(shutdown) => return None,
            maybe = rx.recv() => maybe?,
        };

        let mut step = hs.feed(&frame.payload);
        loop {
            match step {
                HandshakeStep::NeedMore => {
                    if frame.close {
                        return None;
                    }
                    break;
                }
                HandshakeStep::SendReply(reply) => {
                    if !writer.send_data(conn_id, reply).await {
                        return None;
                    }
                    step = hs.feed(&[]);
                }
                HandshakeStep::Connect {
                    protocol,
                    target,
                    leftover,
                } => return Some((protocol, target, leftover)),
                HandshakeStep::Reject { reply, error } => {
                    debug!(error = %error, "SOCKS handshake rejected");
                    match reply {
                        Some(reply) => writer.send_data_and_close(conn_id, reply).await,
                        None => writer.send_close(conn_id).await,
                    }
                    return None;
                }
            }
        }
    }
}

async fn connect_target(target: &TargetAddr, timeout: Duration) -> std::io::Result<TcpStream> {
    let fut = async {
        match target {
            TargetAddr::Ipv4(ip, port) => TcpStream::connect((*ip, *port)).await,
            TargetAddr::Ipv6(ip, port) => TcpStream::connect((*ip, *port)).await,
            TargetAddr::Domain(host, port) => TcpStream::connect((host.as_str(), *port)).await,
        }
    };

    match time::timeout(timeout, fut).await {
        Ok(res) => res,
        Err(_) => Err(std::io::Error::new(
            ErrorKind::TimedOut,
            "target connect timed out",
        )),
    }
}
