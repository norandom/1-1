//! The app settings' H.264 decoder row (rdp-terminal-graphics task 7).
//! Only `openh264_download` touches the network, and only the user's
//! click calls it (requirement 5.2).

use tauri::State;

use crate::rdp::h264::cisco::{CiscoOpenH264, Status};

#[tauri::command]
pub async fn openh264_status(store: State<'_, CiscoOpenH264>) -> Result<Status, String> {
    Ok(store.status())
}

#[tauri::command]
pub async fn openh264_download(store: State<'_, CiscoOpenH264>) -> Result<Status, String> {
    let status = store.download().await.map_err(|e| e.to_string())?;
    log::info!("OpenH264: {status:?}");
    Ok(status)
}

#[tauri::command]
pub async fn openh264_remove(store: State<'_, CiscoOpenH264>) -> Result<Status, String> {
    let status = store.remove().await.map_err(|e| e.to_string())?;
    log::info!("OpenH264 removed: {status:?}");
    Ok(status)
}
