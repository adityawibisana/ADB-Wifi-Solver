// No console window behind the app on Windows (release builds).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adb;
mod app;
mod finder;
mod firewall;
mod history;
mod logcat;
mod mdns;
mod net;
mod pairing;
mod qr;
mod remote;
mod scrcpy;

use std::sync::OnceLock;
use std::time::Instant;
use tauri::Manager;

static LAUNCHED: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since the process started, for the startup timings in the adb log.
pub fn ms_since_launch() -> u128 {
    LAUNCHED.get().map_or(0, |t| t.elapsed().as_millis())
}

fn main() {
    LAUNCHED.get_or_init(Instant::now);
    tauri::Builder::default()
        .setup(|app| {
            let shared = app::Shared::new(app.handle().clone());
            app.manage(shared.clone());
            shared.start();
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app::get_state,
            app::get_log,
            app::clear_log,
            app::set_adb,
            app::start_pairing,
            app::cancel_pairing,
            app::disconnect,
            app::reconnect,
            app::switch_to_wifi,
            app::find_device,
            app::forget_device,
            app::set_auto_reconnect,
            app::restart_server,
            app::refresh,
            app::dismiss_notice,
            app::open_settings,
            app::firewall_networks,
            app::fix_firewall,
            app::logcat_watch,
            app::get_logcat,
            app::clear_logcat,
            app::erase_logcat,
            app::save_logcat,
            app::reveal_file,
            app::remote_save,
            app::remote_test,
            app::remote_share,
            app::remote_set_sharing,
            app::remote_remove_share,
            app::remote_set_direct,
            app::remote_set_direct_connections,
            app::remote_revoke_code,
            app::remote_revoke_device,
            app::remote_approve,
            app::remote_pair,
            app::remote_dismiss_pairing,
            app::remote_set_connect,
            app::remote_forget,
            app::remote_control_screen,
        ])
        .run(tauri::generate_context!())
        .expect("could not start adbqr");
}
