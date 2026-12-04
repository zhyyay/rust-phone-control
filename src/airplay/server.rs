//! TCP listener lifecycle for the AirPlay control endpoint.

use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};

use super::{
    config,
    fairplay::{FairPlayProviderBackend, FairPlayProviderRuntime, FairPlaySapProvider},
    rtsp,
};

pub struct ControlServer {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    // Kept until Drop has stopped and joined the listener/client workers.
    _fairplay_runtime: Option<Arc<FairPlayProviderRuntime>>,
}

impl ControlServer {
    pub fn start() -> Result<Self> {
        Self::start_inner(None)
    }

    /// Start the listener with an explicitly supplied authorized FairPlay SAP
    /// provider. The default start() path remains fail-closed.
    pub fn start_with_fairplay_provider(provider: Arc<dyn FairPlaySapProvider>) -> Result<Self> {
        let runtime =
            Arc::new(FairPlayProviderRuntime::initialize(provider).context(
                "FairPlay SAP provider is not ready for complete stream-key negotiation",
            )?);
        Self::start_inner(Some(runtime))
    }

    /// Start with an SDK backend whose lifetime is tied to this server.
    pub fn start_with_fairplay_backend(backend: Arc<dyn FairPlayProviderBackend>) -> Result<Self> {
        let runtime = Arc::new(
            FairPlayProviderRuntime::initialize_with_backend(backend).context(
                "FairPlay SAP SDK backend failed initialization or readiness validation",
            )?,
        );
        Self::start_inner(Some(runtime))
    }

    fn start_inner(fairplay_runtime: Option<Arc<FairPlayProviderRuntime>>) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", config::TCP_PORT))
            .with_context(|| format!("bind AirPlay TCP port {}", config::TCP_PORT))?;
        listener
            .set_nonblocking(true)
            .context("set AirPlay listener nonblocking")?;

        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let fairplay_provider = fairplay_runtime.as_ref().map(|runtime| runtime.provider());
        let worker = thread::Builder::new()
            .name("airplay-control".to_owned())
            .spawn(move || run_listener(listener, worker_stop, fairplay_provider))
            .context("spawn AirPlay control listener")?;

        tracing::info!(port = config::TCP_PORT, "AirPlay control listener started");
        Ok(Self {
            stop,
            worker: Some(worker),
            _fairplay_runtime: fairplay_runtime,
        })
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("AirPlay control listener thread panicked");
            }
        }
        tracing::info!("AirPlay control listener stopped");
    }
}

fn run_listener(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    fairplay_provider: Option<Arc<dyn FairPlaySapProvider>>,
) {
    struct ClientWorker {
        peer: std::net::SocketAddr,
        shutdown_socket: TcpStream,
        worker: JoinHandle<()>,
    }

    let mut clients: Vec<ClientWorker> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        // Reap completed handlers continuously so long-running applications do
        // not retain finished thread handles or socket clones indefinitely.
        let mut index = 0;
        while index < clients.len() {
            if clients[index].worker.is_finished() {
                let client = clients.swap_remove(index);
                if client.worker.join().is_err() {
                    tracing::warn!(peer = %client.peer, "AirPlay client handler panicked");
                }
            } else {
                index += 1;
            }
        }

        match listener.accept() {
            Ok((stream, peer)) => {
                if peer.ip().is_loopback() {
                    tracing::warn!(
                        %peer,
                        "AirPlay control connection came from this PC, not the iPhone"
                    );
                } else {
                    tracing::info!(
                        %peer,
                        "AirPlay control connection came from a LAN device"
                    );
                }
                if clients.len() >= 16 {
                    tracing::warn!(%peer, "Rejecting AirPlay client because the handler limit is reached");
                    continue;
                }
                let shutdown_socket = match stream.try_clone() {
                    Ok(socket) => socket,
                    Err(error) => {
                        tracing::warn!(%peer, %error, "Could not create AirPlay client shutdown handle");
                        continue;
                    }
                };
                tracing::info!(%peer, "AirPlay TCP client accepted; starting handler");
                match thread::Builder::new()
                    .name("airplay-client".to_owned())
                    .spawn({
                        let provider = fairplay_provider.clone();
                        move || handle_client(stream, peer, provider)
                    }) {
                    Ok(worker) => {
                        clients.push(ClientWorker {
                            peer,
                            shutdown_socket,
                            worker,
                        });
                        tracing::debug!(%peer, "AirPlay client handler thread spawned");
                    }
                    Err(error) => {
                        tracing::error!(%peer, error = %error, "Failed to spawn AirPlay client handler");
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(30));
            }
            Err(error) => {
                tracing::error!(error = %error, "AirPlay listener accept failed");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    // Closing the cloned sockets interrupts blocked RTSP reads immediately.
    // Join every handler before the listener owner and its runtime are dropped.
    tracing::info!(
        active_clients = clients.len(),
        "Stopping AirPlay client handlers"
    );
    for client in &clients {
        let _ = client.shutdown_socket.shutdown(std::net::Shutdown::Both);
    }
    for client in clients {
        if client.worker.join().is_err() {
            tracing::warn!(peer = %client.peer, "AirPlay client handler panicked during shutdown");
        }
    }
    tracing::info!("All AirPlay client handlers stopped");
}

fn handle_client(
    stream: TcpStream,
    peer: std::net::SocketAddr,
    fairplay_provider: Option<Arc<dyn FairPlaySapProvider>>,
) {
    // On Windows, accepted sockets can retain the listener's nonblocking
    // mode. RTSP uses blocking reads with explicit timeouts, so switch each
    // client connection back to blocking mode before handing it to the parser.
    if let Err(error) = stream.set_nonblocking(false) {
        tracing::error!(
            %peer,
            error_kind = ?error.kind(),
            error = %error,
            "Failed to set AirPlay client socket to blocking mode"
        );
        return;
    }

    tracing::info!(%peer, "AirPlay client handler entered");
    match rtsp::serve_with_fairplay_provider(stream, fairplay_provider) {
        Ok(()) => tracing::info!(%peer, "AirPlay client handler completed normally"),
        Err(error) => {
            tracing::error!(
                %peer,
                error_kind = ?error.kind(),
                error = %error,
                "AirPlay RTSP client handler failed"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::run_listener;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;
    use std::time::Duration;

    fn options_round_trip(address: std::net::SocketAddr, cseq: u32) {
        let mut writer = TcpStream::connect(address).expect("connect AirPlay client");
        writer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set client read timeout");
        let mut reader = BufReader::new(writer.try_clone().expect("clone client stream"));
        write!(
            writer,
            "OPTIONS * RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
        )
        .expect("write OPTIONS request");
        writer.flush().expect("flush OPTIONS request");

        let mut status = String::new();
        reader.read_line(&mut status).expect("read OPTIONS status");
        assert!(status.starts_with("RTSP/1.0 200"), "{status}");
        let mut saw_cseq = false;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read OPTIONS headers");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if line.eq_ignore_ascii_case(&format!("CSeq: {cseq}\r\n")) {
                saw_cseq = true;
            }
        }
        assert!(saw_cseq, "OPTIONS response must echo CSeq {cseq}");
    }

    #[test]
    fn listener_accepts_a_new_rtsp_client_after_previous_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test AirPlay listener");
        listener
            .set_nonblocking(true)
            .expect("set test listener nonblocking");
        let address = listener.local_addr().expect("read test listener address");
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || run_listener(listener, worker_stop, None));

        options_round_trip(address, 1);
        options_round_trip(address, 2);

        stop.store(true, Ordering::Release);
        worker.join().expect("AirPlay listener worker exits");
    }
    #[test]
    fn listener_serves_two_concurrent_rtsp_clients() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test AirPlay listener");
        listener
            .set_nonblocking(true)
            .expect("set test listener nonblocking");
        let address = listener.local_addr().expect("read test listener address");
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || run_listener(listener, worker_stop, None));

        let mut first = TcpStream::connect(address).expect("connect first RTSP client");
        let mut second = TcpStream::connect(address).expect("connect second RTSP client");
        for stream in [&first, &second] {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set concurrent client read timeout");
        }
        let mut first_reader = BufReader::new(first.try_clone().expect("clone first client"));
        let mut second_reader = BufReader::new(second.try_clone().expect("clone second client"));

        for (stream, cseq) in [(&mut first, 11), (&mut second, 22)] {
            write!(
                stream,
                "OPTIONS * RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
            )
            .expect("write concurrent OPTIONS request");
            stream.flush().expect("flush concurrent OPTIONS request");
        }

        for (reader, cseq) in [(&mut first_reader, 11), (&mut second_reader, 22)] {
            let mut status = String::new();
            reader
                .read_line(&mut status)
                .expect("read concurrent status");
            assert!(status.starts_with("RTSP/1.0 200"), "{status}");
            let mut saw_cseq = false;
            loop {
                let mut line = String::new();
                reader
                    .read_line(&mut line)
                    .expect("read concurrent headers");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if line.eq_ignore_ascii_case(&format!("CSeq: {cseq}\r\n")) {
                    saw_cseq = true;
                }
            }
            assert!(saw_cseq, "concurrent response must echo CSeq {cseq}");
        }

        drop(first);
        drop(second);
        stop.store(true, Ordering::Release);
        worker.join().expect("AirPlay listener worker exits");
    }

    #[test]
    fn listener_shutdown_interrupts_a_client_waiting_for_an_incomplete_rtsp_request() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test AirPlay listener");
        listener
            .set_nonblocking(true)
            .expect("set test listener nonblocking");
        let address = listener.local_addr().expect("read test listener address");
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || run_listener(listener, worker_stop, None));

        let mut client = TcpStream::connect(address).expect("connect RTSP client");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set client read timeout");
        let mut reader = BufReader::new(client.try_clone().expect("clone RTSP client"));

        write!(
            client,
            "OPTIONS * RTSP/1.0\r\nCSeq: 31\r\nContent-Length: 0\r\n\r\n"
        )
        .expect("write initial OPTIONS request");
        client.flush().expect("flush initial OPTIONS request");

        let mut status = String::new();
        reader
            .read_line(&mut status)
            .expect("read initial OPTIONS status");
        assert!(status.starts_with("RTSP/1.0 200"), "{status}");
        loop {
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .expect("read initial OPTIONS headers");
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }

        // Leave the handler blocked inside request parsing. Stopping the
        // listener must shut down the cloned socket and join this client.
        write!(client, "OPTIONS * RTSP/1.0\r\nCSeq: 32\r\n")
            .expect("write incomplete OPTIONS request");
        client.flush().expect("flush incomplete OPTIONS request");

        // A second request must be served after the first connection was
        // accepted. This prevents the test from stopping the listener before
        // the incomplete request has reached a client handler.
        options_round_trip(address, 33);

        stop.store(true, Ordering::Release);
        worker
            .join()
            .expect("listener shutdown interrupts and joins idle client");
    }
}
