//! System tray icon (Windows, Linux) and desktop integration.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cleanroom_core::util::{self, Flag};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Open,
    Import,
    Auto,
    Quit,
}

/// App and tray icon (the Cleanroom logo mark), with an amber dot while a task is running.
pub fn tray_image(busy: bool, size: u32) -> image::RgbaImage {
    // Raster version of docs/assets/logo-mark.svg (64×64 design grid), supersampled 4×4 for clean edges.
    const TEAL: [f32; 3] = [13.0, 110.0, 99.0];
    const PAPER: [f32; 3] = [246.0, 248.0, 247.0];
    const GLINT: [f32; 3] = [244.0, 183.0, 64.0];
    let horizon = [(10.0, 52.0), (10.0, 42.0), (24.5, 29.5), (34.0, 38.5), (40.5, 33.0), (54.0, 44.5), (54.0, 52.0)];
    let inside_polygon = |x: f32, y: f32, points: &[(f32, f32)]| {
        let mut inside = false;
        let mut j = points.len() - 1;
        for i in 0..points.len() {
            let ((xi, yi), (xj, yj)) = (points[i], points[j]);
            if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
                inside = !inside;
            }
            j = i;
        }
        inside
    };
    let rounded = |x: f32, y: f32, (x0, y0, x1, y1): (f32, f32, f32, f32), radius: f32| {
        let (cx, cy) = (x.clamp(x0 + radius, x1 - radius), y.clamp(y0 + radius, y1 - radius));
        (x0..=x1).contains(&x) && (y0..=y1).contains(&y) && (x - cx).powi(2) + (y - cy).powi(2) <= radius * radius
    };
    // Four-point sparkle: an astroid around (cx, cy).
    let sparkle = |x: f32, y: f32, cx: f32, cy: f32, r: f32| {
        (x - cx).abs().sqrt() + (y - cy).abs().sqrt() <= r.sqrt()
    };
    let colour_at = |x: f32, y: f32| -> Option<[f32; 3]> {
        if busy {
            let distance = ((x - 50.0).powi(2) + (y - 50.0).powi(2)).sqrt();
            if distance <= 12.0 {
                return Some(if distance >= 9.5 { PAPER } else { GLINT });
            }
        }
        if sparkle(x, y, 51.5, 10.5, 3.5) {
            return Some(GLINT);
        }
        if !rounded(x, y, (0.0, 0.0, 64.0, 64.0), 15.0) {
            return None;
        }
        // Photo: rounded top corners, square bottom edge.
        let photo = (12.0..=52.0).contains(&x) && (17.0..=49.0).contains(&y)
            && (y >= 23.0 || rounded(x, y, (12.0, 17.0, 52.0, 49.0), 6.0));
        if sparkle(x, y, 43.0, 24.0, 5.5) {
            return Some(GLINT);
        }
        if photo && !inside_polygon(x, y, &horizon) {
            return Some(PAPER);
        }
        Some(TEAL)
    };
    let mut image = image::RgbaImage::new(size, size);
    let scale = 64.0 / size as f32;
    for py in 0..size {
        for px in 0..size {
            let (mut sum, mut covered) = ([0.0f32; 3], 0u32);
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = (px as f32 + (sx as f32 + 0.5) / 4.0) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) / 4.0) * scale;
                    if let Some(colour) = colour_at(x, y) {
                        (0..3).for_each(|c| sum[c] += colour[c]);
                        covered += 1;
                    }
                }
            }
            if covered > 0 {
                let rgb = sum.map(|v| (v / covered as f32).round() as u8);
                image.put_pixel(px, py, image::Rgba([rgb[0], rgb[1], rgb[2], (covered * 255 / 16) as u8]));
            }
        }
    }
    image
}

// --------------------------------------------------------------------------- notifications

pub fn notify(title: &str, message: &str) {
    let mut notification = notify_rust::Notification::new();
    notification.appname("Cleanroom").summary(title).body(message);
    if let Err(error) = notification.show() {
        log::warn!("Could not show notification: {error}");
        #[cfg(target_os = "linux")]
        if let Some(program) = util::which("notify-send") {
            let _ = std::process::Command::new(program).args(["-a", "Cleanroom", title, message]).spawn();
        }
    }
}

/// Notification with buttons: `on_action` receives the identifier of the chosen button, or None if it is closed
/// without a choice. Returns false if the system can't show one (the question then stays in the window only).
///
/// On Wayland, a minimized window can't bring itself back to the front: without these buttons, a question asked
/// while Cleanroom sits in the system tray would go unnoticed.
pub fn notify_with_actions(title: &str, message: &str, actions: &[(&str, &str)],
                           on_action: impl FnOnce(Option<String>) + Send + 'static) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut notification = notify_rust::Notification::new();
        notification.appname("Cleanroom").summary(title).body(message).timeout(notify_rust::Timeout::Never);
        for (identifier, label) in actions {
            notification.action(identifier, label);
        }
        match notification.show() {
            Ok(handle) => {
                let spawned = std::thread::Builder::new().name("cleanroom-notify".into()).spawn(move || {
                    handle.wait_for_action(|action| {
                        on_action((action != "__closed").then(|| action.to_string()));
                    });
                });
                spawned.is_ok()
            }
            Err(error) => {
                log::warn!("Could not show notification: {error}");
                false
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (title, message, actions, on_action);
        false
    }
}

// --------------------------------------------------------------------------- icon

/// Forwards a click to the UI. "Quit" must work even if the hidden window no longer redraws:
/// if the UI hasn't closed Cleanroom within 3 s, the process exits on its own.
fn post(sender: &Sender<TrayEvent>, repaint: &Arc<dyn Fn() + Send + Sync>, event: TrayEvent) {
    let _ = sender.send(event);
    repaint();
    if event == TrayEvent::Quit {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(3));
            log::info!("Quitting from the tray icon");
            std::process::exit(0);
        });
    }
}

#[derive(Clone)]
struct State {
    title: String,
    busy: bool,
    auto: bool,
}

/// Tray icon. Clicks are forwarded to the UI through an event queue.
pub struct Tray {
    pub events: Receiver<TrayEvent>,
    sender: Sender<TrayEvent>,
    state: Arc<Mutex<State>>,
    pub ready: Arc<Flag>,
    #[cfg(target_os = "linux")]
    handle: Option<ksni::blocking::Handle<LinuxTray>>,
    #[cfg(windows)]
    icon: Option<windows_tray::WindowsTray>,
}

impl Tray {
    pub fn new() -> Self {
        let (sender, events) = mpsc::channel();
        Self {
            events,
            sender,
            state: Arc::new(Mutex::new(State { title: "Cleanroom".into(), busy: false, auto: false })),
            ready: Arc::new(Flag::new()),
            #[cfg(target_os = "linux")]
            handle: None,
            #[cfg(windows)]
            icon: None,
        }
    }

    /// Events to send when the user clicks (also used for the single instance).
    pub fn sender(&self) -> Sender<TrayEvent> {
        self.sender.clone()
    }

    pub fn start(&mut self, auto: bool, repaint: Arc<dyn Fn() + Send + Sync>) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).auto = auto;
        #[cfg(target_os = "linux")]
        {
            use ksni::blocking::TrayMethods;
            let tray = LinuxTray { sender: self.sender.clone(), state: self.state.clone(), repaint, ready: self.ready.clone() };
            match tray.spawn() {
                Ok(handle) => {
                    self.handle = Some(handle);
                    self.ready.set();
                    true
                }
                Err(error) => {
                    log::warn!("System tray unavailable: {error}");
                    false
                }
            }
        }
        #[cfg(windows)]
        {
            match windows_tray::WindowsTray::new(self.sender.clone(), auto, repaint) {
                Ok(icon) => {
                    self.icon = Some(icon);
                    self.ready.set();
                    true
                }
                Err(error) => {
                    log::warn!("System tray unavailable: {error}");
                    false
                }
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = repaint;
            false
        }
    }

    /// Call regularly from the UI thread (Windows: icon menus).
    pub fn pump(&mut self) {
        #[cfg(windows)]
        if let Some(icon) = &self.icon {
            icon.pump();
        }
    }

    fn refresh(&self) {
        #[cfg(target_os = "linux")]
        if let Some(handle) = &self.handle {
            handle.update(|_| {});
        }
        #[cfg(windows)]
        if let Some(icon) = &self.icon {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
            icon.update(&state.title, state.busy, state.auto);
        }
    }

    pub fn set_status(&self, title: &str, busy: bool) {
        let title: String = title.chars().take(120).collect();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.title == title && state.busy == busy {
                return;
            }
            state.title = title;
            state.busy = busy;
        }
        self.refresh();
    }

    pub fn set_auto(&self, enabled: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).auto = enabled;
        self.refresh();
    }

    pub fn notify(&self, title: &str, message: &str) {
        notify(title, message);
    }

    pub fn stop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(handle) = self.handle.take() {
            handle.shutdown().wait();
        }
        #[cfg(windows)]
        {
            self.icon = None;
        }
        self.ready.clear();
    }
}

impl Default for Tray {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
struct LinuxTray {
    sender: Sender<TrayEvent>,
    state: Arc<Mutex<State>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    ready: Arc<Flag>,
}

#[cfg(target_os = "linux")]
impl LinuxTray {
    fn post(&self, event: TrayEvent) {
        post(&self.sender, &self.repaint, event);
    }
}

#[cfg(target_os = "linux")]
impl ksni::Tray for LinuxTray {
    fn id(&self) -> String {
        "cleanroom".into()
    }

    fn title(&self) -> String {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).title.clone()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let busy = self.state.lock().unwrap_or_else(|e| e.into_inner()).busy;
        let image = tray_image(busy, 64);
        // ARGB32, bytes in network order
        let data = image.pixels().flat_map(|p| [p.0[3], p.0[0], p.0[1], p.0[2]]).collect();
        vec![ksni::Icon { width: 64, height: 64, data }]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: self.title(), ..ksni::ToolTip::default() }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.post(TrayEvent::Open);
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        self.ready.clear();
        true
    }

    fn watcher_online(&self) {
        self.ready.set();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{CheckmarkItem, StandardItem};
        let auto = self.state.lock().unwrap_or_else(|e| e.into_inner()).auto;
        vec![
            StandardItem { label: "Open Cleanroom".into(), activate: Box::new(|t: &mut Self| t.post(TrayEvent::Open)),
                           ..StandardItem::default() }.into(),
            StandardItem { label: "Import now".into(),
                           activate: Box::new(|t: &mut Self| t.post(TrayEvent::Import)), ..StandardItem::default() }
                .into(),
            CheckmarkItem { label: "Automatic watching".into(), checked: auto,
                            activate: Box::new(|t: &mut Self| t.post(TrayEvent::Auto)), ..CheckmarkItem::default() }
                .into(),
            ksni::MenuItem::Separator,
            StandardItem { label: "Quit".into(), activate: Box::new(|t: &mut Self| t.post(TrayEvent::Quit)),
                           ..StandardItem::default() }.into(),
        ]
    }
}

#[cfg(windows)]
mod windows_tray {
    use std::sync::mpsc::Sender;
    use std::sync::Arc;

    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    use super::{tray_image, TrayEvent};

    pub struct WindowsTray {
        icon: TrayIcon,
        auto: CheckMenuItem,
    }

    fn icon(busy: bool) -> Option<Icon> {
        let image = tray_image(busy, 32);
        Icon::from_rgba(image.into_raw(), 32, 32).ok()
    }

    impl WindowsTray {
        pub fn new(sender: Sender<TrayEvent>, auto: bool, repaint: Arc<dyn Fn() + Send + Sync>) -> anyhow::Result<Self> {
            let open = MenuItem::new("Open Cleanroom", true, None);
            let import = MenuItem::new("Import now", true, None);
            let automatic = CheckMenuItem::new("Automatic watching", true, auto, None);
            let quit = MenuItem::new("Quit", true, None);
            let menu = Menu::new();
            menu.append_items(&[&open, &import, &automatic, &PredefinedMenuItem::separator(), &quit])?;
            let ids = [open.id().clone(), import.id().clone(), automatic.id().clone(), quit.id().clone()];
            let mut builder = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("Cleanroom");
            if let Some(icon) = icon(false) {
                builder = builder.with_icon(icon);
            }
            // The handlers are called by the Windows message loop, even with the window hidden.
            let (menu_sender, menu_repaint) = (sender.clone(), repaint.clone());
            MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
                let mapped = match ids.iter().position(|id| *id == event.id) {
                    Some(0) => Some(TrayEvent::Open),
                    Some(1) => Some(TrayEvent::Import),
                    Some(2) => Some(TrayEvent::Auto),
                    Some(3) => Some(TrayEvent::Quit),
                    _ => None,
                };
                if let Some(mapped) = mapped {
                    super::post(&menu_sender, &menu_repaint, mapped);
                }
            }));
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                    super::post(&sender, &repaint, TrayEvent::Open);
                }
            }));
            Ok(Self { icon: builder.build()?, auto: automatic })
        }

        pub fn pump(&self) {}

        pub fn update(&self, title: &str, busy: bool, auto: bool) {
            let _ = self.icon.set_tooltip(Some(title));
            let _ = self.icon.set_icon(icon(busy));
            self.auto.set_checked(auto);
        }
    }
}

// --------------------------------------------------------------------------- single instance

pub const INSTANCE_PORT: u16 = 47613;
pub const INSTANCE_TOKEN: &[u8] = b"CLEANROOM-SHOW\n";

static INSTANCE_LOCK: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// System lock held for the whole life of the process: only one Cleanroom window at a time.
pub fn acquire_instance_lock() -> bool {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let path = match runtime {
        Some(folder) => folder.join("cleanroom-instance.lock"),
        None => util::home_dir().unwrap_or_else(std::env::temp_dir).join(".cleanroom-instance.lock"),
    };
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).read(true).open(&path) else {
        return true; // if no lock is possible, don't block startup
    };
    use fs4::fs_std::FileExt;
    match file.try_lock_exclusive() {
        Ok(true) => {
            *INSTANCE_LOCK.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
            true
        }
        _ => false,
    }
}

/// Asks an already running instance to show itself. true if it answered.
pub fn wake_existing_instance() -> bool {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], INSTANCE_PORT));
    let Ok(mut connection) = TcpStream::connect_timeout(&address, Duration::from_millis(1500)) else { return false };
    let _ = connection.set_read_timeout(Some(Duration::from_millis(1500)));
    if connection.write_all(INSTANCE_TOKEN).is_err() {
        return false;
    }
    let mut answer = [0u8; 3];
    connection.read_exact(&mut answer).is_ok() && &answer == b"OK\n"
}

/// Listens locally: launching Cleanroom again shows the existing window instead of opening a second one.
pub struct InstanceServer {
    stop: Flag,
}

impl InstanceServer {
    pub fn start(on_show: impl Fn() + Send + 'static) -> Option<Self> {
        let listener = TcpListener::bind(("127.0.0.1", INSTANCE_PORT)).ok()?;
        let _ = listener.set_nonblocking(true);
        let stop = Flag::new();
        let flag = stop.clone();
        std::thread::Builder::new()
            .name("cleanroom-instance".into())
            .spawn(move || {
                while !flag.is_set() {
                    match listener.accept() {
                        Ok((mut connection, _)) => {
                            let _ = connection.set_nonblocking(false);
                            let _ = connection.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buffer = [0u8; 64];
                            if let Ok(read) = connection.read(&mut buffer) {
                                if &buffer[..read] == INSTANCE_TOKEN {
                                    let _ = connection.write_all(b"OK\n");
                                    on_show();
                                }
                            }
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(200)),
                    }
                }
            })
            .ok()?;
        Some(Self { stop })
    }

    pub fn stop(&self) {
        self.stop.set();
    }
}

// --------------------------------------------------------------------------- session startup

pub fn autostart_supported() -> bool {
    cfg!(any(windows, target_os = "linux"))
}

fn executable() -> String {
    // The Linux launcher sets up the environment (NixOS...); otherwise, the binary itself.
    let binary = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cleanroom"));
    if cfg!(target_os = "linux") {
        for folder in [binary.parent().map(PathBuf::from), binary.parent().and_then(|p| p.parent())
                       .and_then(|p| p.parent()).map(PathBuf::from)].into_iter().flatten() {
            let launcher = folder.join("run-linux.sh");
            if launcher.is_file() {
                return util::path_string(&launcher);
            }
        }
    }
    util::path_string(&binary)
}

#[cfg(target_os = "linux")]
fn desktop_file() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| util::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(std::env::temp_dir)
        .join("autostart")
        .join("cleanroom.desktop")
}

/// Session launcher written under the former name (PhotoClair).
#[cfg(target_os = "linux")]
fn legacy_desktop_file() -> PathBuf {
    desktop_file().with_file_name("photoclair.desktop")
}

#[cfg(windows)]
mod registry {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
                                               RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
                                               KEY_SET_VALUE, REG_SZ};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    fn open(access: u32) -> Option<HKEY> {
        let mut key: HKEY = std::ptr::null_mut();
        let path = wide(RUN);
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &mut key) };
        (status == ERROR_SUCCESS).then_some(key)
    }

    /// Value written under the former name: recognized, then removed the next time the setting changes.
    const LEGACY: &str = "PhotoClair";

    pub fn exists() -> bool {
        let Some(key) = open(KEY_QUERY_VALUE) else { return false };
        let found = ["Cleanroom", LEGACY].iter().any(|name| {
            let name = wide(name);
            let status = unsafe {
                RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(),
                                 std::ptr::null_mut())
            };
            status == ERROR_SUCCESS
        });
        unsafe { RegCloseKey(key) };
        found
    }

    pub fn set(command: Option<&str>) -> std::io::Result<()> {
        let key = open(KEY_SET_VALUE).ok_or_else(std::io::Error::last_os_error)?;
        let legacy = wide(LEGACY);
        unsafe { RegDeleteValueW(key, legacy.as_ptr()) };
        let name = wide("Cleanroom");
        let status = match command {
            Some(command) => {
                let value = wide(command);
                unsafe {
                    RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, value.as_ptr() as *const u8,
                                   (value.len() * 2) as u32)
                }
            }
            None => {
                let status = unsafe { RegDeleteValueW(key, name.as_ptr()) };
                if status == 2 { ERROR_SUCCESS } else { status } // already absent
            }
        };
        unsafe { RegCloseKey(key) };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(status as i32))
        }
    }
}

pub fn autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        registry::exists()
    }
    #[cfg(target_os = "linux")]
    {
        desktop_file().is_file() || legacy_desktop_file().is_file()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        false
    }
}

pub fn set_autostart(enabled: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let command = format!("\"{}\" --minimized", executable());
        registry::set(enabled.then_some(command.as_str()))
    }
    #[cfg(target_os = "linux")]
    {
        let desktop = desktop_file();
        let _ = std::fs::remove_file(legacy_desktop_file());
        if !enabled {
            let _ = std::fs::remove_file(&desktop);
            return Ok(());
        }
        let launcher = executable().replace('\\', "\\\\").replace('"', "\\\"");
        if let Some(parent) = desktop.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&desktop, format!(
            "[Desktop Entry]\nType=Application\nName=Cleanroom\n\
             Comment=Watches and sorts photos in the background\nExec=\"{launcher}\" --minimized\n\
             Icon=folder-pictures\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = enabled;
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "not supported"))
    }
}
