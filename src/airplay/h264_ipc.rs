//! Localhost TCP IPC for compressed H.264 access units from an optional
//! external AirPlay receiver.
//!
//! Wire format: each access unit is preceded by a four-byte unsigned
//! big-endian byte length, followed by one complete Annex-B access unit.
//! The endpoint binds only to IPv4 loopback and never exposes an unauthenticated
//! media ingest port to the LAN. It transports bytes only; it does not decrypt,
//! authenticate, depacketize, or decode AirPlay media.

use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// Maximum size of one encoded H.264 access unit accepted over IPC (8 MiB).
pub const MAX_ACCESS_UNIT_SIZE: usize = 8 * 1024 * 1024;
/// Number of access units buffered between the IPC worker and decoder worker.
pub const DEFAULT_QUEUE_CAPACITY: usize = 4;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// A complete Annex-B H.264 access unit received from the external process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H264AccessUnit {
    pub bytes: Vec<u8>,
}

/// A non-blocking consumer handle for the H.264 IPC queue.
pub struct H264IpcReceiver {
    local_addr: SocketAddr,
    receiver: Receiver<H264AccessUnit>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl H264IpcReceiver {
    /// Bind an ephemeral loopback port and start receiving framed access units.
    pub fn bind() -> Result<Self> {
        Self::bind_with_capacity(DEFAULT_QUEUE_CAPACITY)
    }

    /// Bind with an explicit bounded queue capacity.
    pub fn bind_with_capacity(queue_capacity: usize) -> Result<Self> {
        if queue_capacity == 0 {
            bail!("H.264 IPC queue capacity must be greater than zero");
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("bind H.264 IPC listener to localhost")?;
        listener
            .set_nonblocking(true)
            .context("set H.264 IPC listener nonblocking")?;
        let local_addr = listener.local_addr().context("read H.264 IPC address")?;

        let (sender, receiver) = mpsc::sync_channel(queue_capacity);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("h264-ipc".to_owned())
            .spawn(move || accept_loop(listener, sender, worker_stop))
            .context("spawn H.264 IPC worker")?;

        tracing::info!(%local_addr, queue_capacity, "Local H.264 IPC receiver started");
        Ok(Self {
            local_addr,
            receiver,
            stop,
            worker: Some(worker),
        })
    }

    /// Address an external local process should connect to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Take the next access unit without blocking the caller.
    pub fn try_recv(&self) -> std::result::Result<H264AccessUnit, TryRecvError> {
        self.receiver.try_recv()
    }

    /// Stop accepting clients and join the IPC worker.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::warn!("H.264 IPC worker panicked during shutdown");
            }
        }
        tracing::info!(%self.local_addr, "Local H.264 IPC receiver stopped");
    }
}

impl Drop for H264IpcReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, sender: SyncSender<H264AccessUnit>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer)) => {
                if !peer.ip().is_loopback() {
                    tracing::warn!(%peer, "Rejected non-loopback H.264 IPC client");
                    continue;
                }
                if let Err(error) = stream.set_read_timeout(Some(POLL_INTERVAL)) {
                    tracing::warn!(%peer, %error, "Could not configure H.264 IPC read timeout");
                    continue;
                }
                tracing::info!(%peer, "External H.264 IPC client connected");
                read_client(stream, &sender, &stop);
                tracing::info!(%peer, "External H.264 IPC client disconnected");
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                tracing::error!(%error, "H.264 IPC accept failed");
                thread::sleep(POLL_INTERVAL);
            }
        }
    }
}

fn read_client(mut stream: TcpStream, sender: &SyncSender<H264AccessUnit>, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let mut length_bytes = [0u8; 4];
        match read_exact_interruptible(&mut stream, &mut length_bytes, stop) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => {
                tracing::debug!(%error, "H.264 IPC client header read ended");
                return;
            }
        }

        let length = u32::from_be_bytes(length_bytes) as usize;
        if length == 0 || length > MAX_ACCESS_UNIT_SIZE {
            tracing::warn!(length, "Rejected invalid H.264 IPC access-unit length");
            return;
        }

        let mut bytes = vec![0u8; length];
        if let Err(error) = read_exact_interruptible(&mut stream, &mut bytes, stop) {
            if !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) {
                tracing::debug!(%error, "H.264 IPC access-unit read ended");
                return;
            }
            // A timeout can occur after a partial read. Restarting the frame
            // would lose framing, so read_exact_interruptible internally
            // retains the partial read until complete or shutdown.
            continue;
        }

        match sender.try_send(H264AccessUnit { bytes }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                tracing::warn!("H.264 IPC queue is full; dropping newest access unit");
            }
            Err(TrySendError::Disconnected(_)) => {
                tracing::debug!("H.264 IPC consumer disconnected; closing client");
                return;
            }
        }
    }
}

fn read_exact_interruptible(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut offset = 0;
    while offset < buffer.len() {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "IPC receiver stopping",
            ));
        }
        match stream.read(&mut buffer[offset..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => offset += read,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    fn wait_for_frame(receiver: &H264IpcReceiver) -> H264AccessUnit {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match receiver.try_recv() {
                Ok(frame) => return frame,
                Err(TryRecvError::Empty) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for H.264 IPC frame"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(TryRecvError::Disconnected) => panic!("H.264 IPC channel disconnected"),
            }
        }
    }

    #[test]
    fn receives_length_prefixed_annex_b_access_unit() {
        let receiver = H264IpcReceiver::bind().expect("bind H.264 IPC");
        let mut client = TcpStream::connect(receiver.local_addr()).expect("connect IPC client");
        let access_unit = [0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21];
        client
            .write_all(&(access_unit.len() as u32).to_be_bytes())
            .expect("write length");
        client.write_all(&access_unit).expect("write access unit");

        assert_eq!(wait_for_frame(&receiver).bytes, access_unit);
    }

    #[test]
    fn rejects_zero_length_and_oversized_access_units() {
        let receiver = H264IpcReceiver::bind().expect("bind H.264 IPC");
        let mut client = TcpStream::connect(receiver.local_addr()).expect("connect IPC client");
        client
            .write_all(&0u32.to_be_bytes())
            .expect("write zero length");
        client.flush().expect("flush");
        thread::sleep(Duration::from_millis(50));
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));

        let mut client = TcpStream::connect(receiver.local_addr()).expect("reconnect IPC client");
        client
            .write_all(&((MAX_ACCESS_UNIT_SIZE as u32) + 1).to_be_bytes())
            .expect("write oversized length");
        client.flush().expect("flush");
        thread::sleep(Duration::from_millis(50));
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn rejects_zero_capacity() {
        assert!(H264IpcReceiver::bind_with_capacity(0).is_err());
    }
}
