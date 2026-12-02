use std::sync::Arc;

use anyhow::Result;
use eframe::egui;
use pocketcam_desktop::transport::SharedAppState;
use pocketcam_desktop::transport::adb::spawn_adb_watcher;
use pocketcam_desktop::transport::mdns::spawn_mdns_browser;
use pocketcam_desktop::transport::session::spawn_transport_supervisor;
use pocketcam_desktop::ui::PocketCamApp;
use tokio::sync::{mpsc, watch};

fn main() -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("pocketcam-net")
        .build()?;

    let shared = Arc::new(SharedAppState::new());
    let (action_tx, action_rx) = mpsc::unbounded_channel();
    let (adb_tx, adb_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let _guard = rt.enter();
    let adb_task = spawn_adb_watcher(adb_tx, shutdown_rx.clone());
    let mdns_task = spawn_mdns_browser(Arc::clone(&shared.mdns_devices), shutdown_rx.clone());
    let session_task =
        spawn_transport_supervisor(Arc::clone(&shared), action_rx, adb_rx, shutdown_rx);

    let icon_image = image::load_from_memory(include_bytes!("../../../relay-icon.ico"))?.to_rgba8();
    let (icon_width, icon_height) = icon_image.dimensions();
    let icon_data = egui::IconData {
        rgba: icon_image.into_raw(),
        width: icon_width,
        height: icon_height,
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Relay — PocketCam Receiver")
            .with_icon(Arc::new(icon_data))
            .with_inner_size([1120.0, 680.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };

    let shared_ui = Arc::clone(&shared);
    let tx_ui = action_tx.clone();
    let ui_res = eframe::run_native(
        "Relay",
        native_options,
        Box::new(move |cc| Ok(Box::new(PocketCamApp::new(cc, shared_ui, tx_ui)))),
    );

    let _ = shutdown_tx.send(true);
    let _ = action_tx.send(pocketcam_desktop::transport::TransportAction::Disconnect);
    rt.block_on(async move {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(800), adb_task).await;
        let _ = tokio::time::timeout(std::time::Duration::from_millis(800), mdns_task).await;
        let _ = tokio::time::timeout(std::time::Duration::from_millis(800), session_task).await;
    });

    // Drop Tokio tasks gracefully on window close.

    ui_res.map_err(|e| anyhow::anyhow!("eframe error: {e}"))
}
