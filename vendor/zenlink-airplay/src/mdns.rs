//! The `_airplay._tcp` and `_raop._tcp` adverts, so iOS lists the receiver in Screen Mirroring.
//!
//! Application-maintained ZenLink copy: scope both records to the advertised LAN
//! addresses and report asynchronous mDNS socket/daemon errors.

use std::net::{IpAddr, UdpSocket};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mdns_sd::{DaemonEvent, IfKind, ServiceDaemon, ServiceInfo};

use crate::info::Receiver;

/// IPv4 addresses of real LAN adapters (no virtual switches, VPN taps, WSL, loopback).
pub fn lan_ipv4() -> Vec<IpAddr> {
    const SKIP: [&str; 16] = [
        "vethernet",
        "virtual",
        "vmware",
        "hyper-v",
        "loopback",
        "wsl",
        "tap",
        "wireguard",
        "wintun",
        "tailscale",
        "zerotier",
        "vpn",
        "docker",
        "vbox",
        "bluetooth",
        // Meta's 198.18.0.0/15 adapter is a virtual/tunnel interface, not the
        // physical WLAN used by the iPhone.
        "meta",
    ];
    let mut ips: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|interface| {
            let name = interface.name.to_lowercase();
            !SKIP.iter().any(|skip| name.contains(skip))
        })
        .map(|interface| interface.ip())
        .filter(|ip| {
            matches!(ip, IpAddr::V4(v4)
                if !v4.is_loopback()
                    && !v4.is_link_local()
                    // RFC 2544 benchmarking range used by some virtual adapters.
                    && !(v4.octets()[0] == 198 && v4.octets()[1] == 18
                        || v4.octets()[0] == 198 && v4.octets()[1] == 19))
        })
        .collect();
    ips.sort_by_key(|ip| ip.to_string());
    ips.dedup();

    // Ask Windows' routing table which local IPv4 it would use for an ordinary
    // outbound connection. UDP connect only selects a route; it sends no packet.
    // Prefer that active adapter when it is one of our non-virtual LAN candidates.
    let route_ip = UdpSocket::bind(("0.0.0.0", 0))
        .ok()
        .and_then(|socket| {
            socket.connect(("1.1.1.1", 53)).ok()?;
            socket.local_addr().ok()
        })
        .map(|address| address.ip());
    if let Some(ip) = route_ip {
        if ips.contains(&ip) {
            log::info!("airplay: selected default-route LAN address {ip} for mDNS");
            return vec![ip];
        }
        log::warn!(
            "airplay: default route uses {ip}, which is not a filtered LAN adapter; using available LAN candidates {ips:?}"
        );
    }
    ips
}

/// Registered adverts; dropping it withdraws them and stops the monitor.
pub struct Advert {
    daemon: ServiceDaemon,
    names: Vec<String>,
    monitor_stop: Arc<AtomicBool>,
    monitor_thread: Option<JoinHandle<()>>,
}

impl Advert {
    pub fn start(r: &Receiver, port: u16) -> Result<Self, String> {
        let ips = lan_ipv4();
        if ips.is_empty() {
            return Err(
                "mDNS: no usable LAN IPv4 address; connect the PC to the same Wi-Fi/LAN as the iPhone"
                    .into(),
            );
        }

        let daemon = ServiceDaemon::new().map_err(|e| format!("mDNS daemon: {e}"))?;
        // The worker opens multicast sockets asynchronously after new(); monitor() is
        // the only way to surface delayed bind and multicast failures.
        let monitor = daemon
            .monitor()
            .map_err(|e| format!("mDNS monitor: {e}"))?;
        let monitor_stop = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&monitor_stop);
        let monitor_thread = thread::Builder::new()
            .name("zenlink-mdns-monitor".into())
            .spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match monitor.try_recv() {
                        Ok(DaemonEvent::Error(error)) => {
                            log::error!("airplay: mDNS daemon error: {error}");
                        }
                        Ok(DaemonEvent::Announce(service, interface)) => {
                            log::info!("airplay: mDNS announced {service} on {interface}");
                        }
                        Ok(DaemonEvent::Respond(interface)) => {
                            log::debug!("airplay: mDNS response sent on {interface}");
                        }
                        Ok(DaemonEvent::IpAdd(ip)) => {
                            log::info!("airplay: mDNS interface address added: {ip}");
                        }
                        Ok(DaemonEvent::IpDel(ip)) => {
                            log::warn!("airplay: mDNS interface address removed: {ip}");
                        }
                        Ok(DaemonEvent::NameChange(change)) => {
                            log::warn!(
                                "airplay: mDNS name conflict: {} -> {}",
                                change.original,
                                change.new_name
                            );
                        }
                        Ok(_) => {}
                        Err(mdns_sd::TryRecvError::Empty) => {
                            thread::sleep(Duration::from_millis(200));
                        }
                        Err(mdns_sd::TryRecvError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| format!("mDNS monitor thread: {e}"))?;

        let mac = r.id.mac.replace(':', "");
        let host = format!("ZenLink-{}.local.", &mac[mac.len() - 6..]);
        let raop = format!("{mac}@{}", r.name);
        let mut names = Vec::new();
        for (ty, name, txt) in [
            ("_airplay._tcp.local.", r.name.to_string(), r.txt_airplay()),
            ("_raop._tcp.local.", raop, r.txt_raop()),
        ] {
            let props: Vec<(&str, &str)> = txt.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let mut info = ServiceInfo::new(ty, &name, &host, &ips[..], port, &props[..])
                .map_err(|e| format!("mDNS {ty}: {e}"))?;
            // Keep each service's interface scope aligned with its A records.
            info.set_interfaces(ips.iter().copied().map(IfKind::Addr).collect());
            names.push(info.get_fullname().to_string());
            daemon
                .register(info)
                .map_err(|e| format!("mDNS {ty}: {e}"))?;
        }
        log::info!(
            "airplay: advertised \"{}\" on {ips:?} port {port}",
            r.name
        );
        Ok(Self {
            daemon,
            names,
            monitor_stop,
            monitor_thread: Some(monitor_thread),
        })
    }
}

impl Drop for Advert {
    fn drop(&mut self) {
        self.monitor_stop.store(true, Ordering::Release);
        for name in &self.names {
            let _ = self.daemon.unregister(name);
        }
        let _ = self.daemon.shutdown();
        if let Some(thread) = self.monitor_thread.take() {
            let _ = thread.join();
        }
    }
}
