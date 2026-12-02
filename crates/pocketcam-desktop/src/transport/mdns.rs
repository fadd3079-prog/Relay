use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::sync::watch;

pub const MDNS_SERVICE_TYPE: &str = "_pocketcam._tcp.local.";

/// Discovered wireless PocketCam sender advertised over LAN mDNS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsDevice {
    pub fullname: String,
    pub display_name: String,
    pub addr: IpAddr,
    pub port: u16,
}

/// Spawns a background mDNS browser updating `devices` in real time.
pub fn spawn_mdns_browser(
    devices: Arc<Mutex<Vec<MdnsDevice>>>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(daemon) = ServiceDaemon::new() else {
            log::warn!("failed to start mDNS daemon");
            return;
        };
        let Ok(receiver) = daemon.browse(MDNS_SERVICE_TYPE) else {
            log::warn!("failed to browse mDNS {MDNS_SERVICE_TYPE}");
            let _ = daemon.shutdown();
            return;
        };

        let mut known: BTreeMap<String, MdnsDevice> = BTreeMap::new();

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                event = receiver.recv_async() => {
                    let Ok(ev) = event else { break };
                    match ev {
                        ServiceEvent::ServiceResolved(info) => {
                            let best_ip = info
                                .addresses
                                .iter()
                                .find(|ip| ip.is_ipv4())
                                .or_else(|| info.addresses.iter().next())
                                .map(|ip| ip.to_ip_addr());
                            if let Some(addr) = best_ip {
                                let display_name = info
                                    .fullname
                                    .strip_suffix(MDNS_SERVICE_TYPE)
                                    .map(|s| s.trim_end_matches('.'))
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(&info.host)
                                    .to_owned();
                                known.insert(
                                    info.fullname.clone(),
                                    MdnsDevice {
                                        fullname: info.fullname,
                                        display_name,
                                        addr,
                                        port: info.port,
                                    },
                                );
                                sync_list(&devices, &known);
                            }
                        }
                        ServiceEvent::ServiceRemoved(_, fullname)
                            if known.remove(&fullname).is_some() =>
                        {
                            sync_list(&devices, &known);
                        }
                        _ => {}
                    }
                }
            }
        }

        let _ = daemon.shutdown();
    })
}

fn sync_list(dst: &Arc<Mutex<Vec<MdnsDevice>>>, known: &BTreeMap<String, MdnsDevice>) {
    if let Ok(mut guard) = dst.lock() {
        guard.clear();
        guard.extend(known.values().cloned());
    }
}
