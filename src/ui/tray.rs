//! Windows desktop integration. All native menu mutations stay on the UI thread.
use super::{build_app_icon, StudioApp};
use eframe::egui::{Context, ViewportCommand};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{cell::Cell, io, sync::mpsc};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIcon, TrayIconBuilder,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{KillTimer, PostMessageW, SetTimer, WM_PAINT},
};
use windows::{
    core::HSTRING,
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
};
use winreg::{enums::*, RegKey};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APP: &str = "EarFun Studio";
const APP_ID: &str = "vn.earfun.Studio";

fn startup_command() -> io::Result<String> {
    let exe = std::env::current_exe()?;
    let path = exe.to_str().ok_or(io::ErrorKind::InvalidData)?;
    let command = format!("\"{path}\"");
    if command.encode_utf16().count() >= 260 {
        return Err(io::Error::other("Đường dẫn ứng dụng quá dài."));
    }
    Ok(command)
}

fn startup_enabled() -> io::Result<bool> {
    let key = match RegKey::predef(HKEY_CURRENT_USER).open_subkey(RUN) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    match key.get_value::<String, _>(APP) {
        Ok(cmd) => Ok(cmd == startup_command()?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn set_startup(enabled: bool) -> io::Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN)?;
    if enabled {
        key.set_value(APP, &startup_command()?)
    } else if startup_enabled()? {
        key.delete_value(APP)
    } else {
        Ok(())
    }
}

// Only app-generated battery percentages and fixed labels enter this XML.
pub(super) fn notify_battery(message: &str) -> Result<(), Box<dyn std::error::Error>> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(format!(r"Software\Classes\AppUserModelId\{APP_ID}"))?;
    key.set_value("DisplayName", &APP)?;
    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from(format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>EarFun Air Pro 4</text><text>{message}</text></binding></visual></toast>"#
    )))?;
    let toast = ToastNotification::CreateToastNotification(&xml)?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)?;
    Ok(())
}

const MODES: [(&str, &str, u8); 3] = [
    ("anc", "Chống ồn", 1),
    ("ambient", "Xuyên âm", 2),
    ("normal", "Bình thường", 0),
];

pub(super) struct Tray {
    hwnd: HWND,
    hidden: Cell<bool>,
    icon: TrayIcon,
    events: mpsc::Receiver<MenuEvent>,
    status: MenuItem,
    modes: [MenuItem; 3],
    game: MenuItem,
    eq: MenuItem,
    disconnect: MenuItem,
}

fn item(item: &MenuItem, label: &str, enabled: bool) {
    if item.text() != label {
        item.set_text(label);
    }
    if item.is_enabled() != enabled {
        item.set_enabled(enabled);
    }
}

// Hidden windows on Windows do not deliver winit's normal redraw requests.
const TRAY_TIMER: usize = 0xEA16;
unsafe extern "system" fn wake_hidden(hwnd: HWND, _: u32, _: usize, _: u32) {
    // SAFETY: SetTimer supplies the owning UI window and WM_PAINT takes no pointers.
    let _ = unsafe { PostMessageW(Some(hwnd), WM_PAINT, WPARAM(0), LPARAM(0)) };
}

impl Tray {
    pub(super) fn hide(&self) -> bool {
        // SAFETY: the timer belongs to this window and is destroyed with it.
        self.hidden
            .set(unsafe { SetTimer(Some(self.hwnd), TRAY_TIMER, 750, Some(wake_hidden)) != 0 });
        self.hidden.get()
    }

    pub(super) fn hidden(&self) -> bool {
        self.hidden.get()
    }

    fn new(cc: &eframe::CreationContext<'_>) -> Result<Self, Box<dyn std::error::Error>> {
        let RawWindowHandle::Win32(window) = cc.window_handle()?.as_raw() else {
            return Err("Không tìm thấy cửa sổ Windows".into());
        };
        let ctx = cc.egui_ctx.clone();
        let status = MenuItem::new("EarFun Studio", false, None);
        let modes = MODES.map(|(key, name, _)| MenuItem::with_id(key, name, false, None));
        let game = MenuItem::with_id("game", "Chế độ chơi game", false, None);
        let eq = MenuItem::new("EQ", false, None);
        let disconnect = MenuItem::with_id("disconnect", "Ngắt kết nối điều khiển", false, None);
        let menu = Menu::with_items(&[
            &MenuItem::with_id("open", "Mở EarFun Studio", true, None),
            &status,
            &PredefinedMenuItem::separator(),
            &modes[0],
            &modes[1],
            &modes[2],
            &game,
            &eq,
            &PredefinedMenuItem::separator(),
            &disconnect,
            &MenuItem::with_id("quit", "Thoát", true, None),
        ])?;
        let data = build_app_icon();
        let icon = TrayIconBuilder::new()
            .with_icon(Icon::from_rgba(data.rgba, data.width, data.height)?)
            .with_tooltip(APP)
            .with_menu(Box::new(menu))
            .build()?;
        let (tx, events) = mpsc::channel();
        MenuEvent::set_event_handler(Some(move |event| {
            let _ = tx.send(event);
            ctx.request_repaint();
        }));
        Ok(Self {
            hwnd: HWND(window.hwnd.get() as *mut _),
            hidden: Cell::new(false),
            icon,
            events,
            status,
            modes,
            game,
            eq,
            disconnect,
        })
    }

    fn sync(&self, app: &StudioApp) {
        let connected = app.is_connected();
        let enabled = app.is_enabled() && app.confirm_modal.is_none() && app.find_until.is_none();
        let state = &app.state;
        let status = if connected {
            let pct = |n: Option<u8>| n.map_or_else(|| "--".into(), |v| format!("{v}%"));
            format!(
                "Trái {} · Phải {} · Hộp {}",
                pct(state.bat_l),
                pct(state.bat_r),
                pct(state.bat_box)
            )
        } else {
            "Chưa kết nối".into()
        };
        if self.status.text() != status
            && self
                .icon
                .set_tooltip(Some(format!("{APP} · {status}")))
                .is_ok()
        {
            self.status.set_text(&status);
        }
        for (button, (key, name, _)) in self.modes.iter().zip(MODES) {
            let active = connected && StudioApp::noise_group(state.noise.as_deref()) == Some(key);
            let mark = if active { " (đang bật)" } else { "" };
            item(button, &format!("{name}{mark}"), enabled && !active);
        }
        let game = match state.game.filter(|_| connected) {
            Some(true) => "Tắt chế độ chơi game",
            Some(false) => "Bật chế độ chơi game",
            None => "Chế độ chơi game",
        };
        item(&self.game, game, enabled && state.game.is_some());
        let preset = app
            .preset_options
            .get(app.selected_preset_idx)
            .filter(|p| p.levels.as_ref() == Some(&app.eq_levels))
            .map_or("Tùy chỉnh", |p| p.label.as_str());
        item(
            &self.eq,
            &format!(
                "EQ đang chọn: {}",
                preset
                    .replace(['\t', '\n', '\r', '\0'], " ")
                    .replace('&', "&&")
            ),
            false,
        );
        if self.disconnect.is_enabled() != enabled {
            self.disconnect.set_enabled(enabled);
        }
    }
}

impl StudioApp {
    pub(super) fn init_tray(&mut self, cc: &eframe::CreationContext<'_>) {
        self.startup = startup_enabled().map_err(|e| e.to_string());
        match Tray::new(cc) {
            Ok(tray) => self.tray = Some(tray),
            Err(e) => self.show_notice(format!("Không mở được khay hệ thống: {e}"), true),
        }
    }

    pub(super) fn update_tray(&mut self, ctx: &Context) {
        let Some(tray) = self.tray.as_ref() else {
            return;
        };
        tray.sync(self);
        while let Ok(event) = tray.events.try_recv() {
            match event.id.0.as_str() {
                "open" => {
                    if tray.hidden.replace(false) {
                        // SAFETY: remove only the timer installed by hide on this window.
                        let _ = unsafe { KillTimer(Some(tray.hwnd), TRAY_TIMER) };
                    }
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    return;
                }
                "quit" => {
                    self.request_exit(ctx);
                    return;
                }
                _ if !self.is_enabled()
                    || self.confirm_modal.is_some()
                    || self.find_until.is_some() =>
                {
                    continue
                }
                "disconnect" => {
                    self.toggle_connect();
                    return;
                }
                "game" => {
                    if let Some(on) = self.state.game {
                        self.set_game(!on);
                    }
                    return;
                }
                id => {
                    if let Some((key, _, code)) = MODES.into_iter().find(|m| m.0 == id) {
                        self.set_noise(key, code);
                    }
                    return;
                }
            }
        }
    }
}
