//! Native process, window and launcher lifecycle. Product routing belongs to the session UI.
mod deep_links;
pub(crate) mod explorer_layout;
#[cfg_attr(target_os = "windows", path = "instance_windows.rs")]
mod instance;
#[cfg_attr(target_os = "windows", path = "startup_windows.rs")]
mod startup;
#[cfg(target_os = "linux")]
mod tray;
#[cfg(target_os = "linux")]
mod tray_hyprland;
#[cfg(target_os = "windows")]
pub(crate) mod tray_windows;
mod window_slot;
mod window_state;

pub(crate) use deep_links::DeepLink;
pub(crate) use startup::{set_start_with_computer, starts_with_computer};

use crate::features::app::AppView;
use gpui_kit::{
    px, size, AnyWindowHandle, App, AppContext, Global, QuitMode, Styled, Task, TitlebarOptions,
    Window, WindowDecorations, WindowOptions,
};
use std::{
    cell::{Cell, RefCell},
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};
use window_slot::MainWindow;

fn update_blocks_close(cx: &App) -> bool {
    crate::features::app::updater::Updater::shared(cx).is_some_and(|updater| {
        use crate::features::app::updater::Status;
        matches!(
            updater.read(cx).status,
            Status::Downloading | Status::Verifying | Status::Installing
        )
    })
}

#[cfg(any(target_os = "linux", test))]
fn is_tiling_desktop(desktop: &str) -> bool {
    desktop.split(':').any(|name| {
        ["Hyprland", "Ryoku", "Omarchy", "sway", "niri", "i3"]
            .iter()
            .any(|tiler| name.trim().eq_ignore_ascii_case(tiler))
    })
}

fn is_tiling_session() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::sync::OnceLock;
        static PREFERENCE: OnceLock<bool> = OnceLock::new();
        *PREFERENCE.get_or_init(|| {
            [
                "XDG_CURRENT_DESKTOP",
                "XDG_SESSION_DESKTOP",
                "DESKTOP_SESSION",
            ]
            .iter()
            .filter_map(|key| std::env::var(key).ok())
            .any(|desktop| is_tiling_desktop(&desktop))
                || std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
        })
    }
    #[cfg(not(target_os = "linux"))]
    false
}

fn main_client_chrome(linux: bool, tiling: bool, decorations: gpui_kit::Decorations) -> bool {
    // GNOME Wayland can negotiate client decorations, but a tiling session
    // should own window controls even if it reports that same decoration mode.
    linux && !tiling && matches!(decorations, gpui_kit::Decorations::Client { .. })
}

fn uses_main_client_chrome(window: &Window) -> bool {
    main_client_chrome(
        cfg!(target_os = "linux"),
        is_tiling_session(),
        window.window_decorations(),
    )
}

pub(crate) fn main_window_drag_region(
    element: gpui_kit::Stateful<gpui_kit::Div>,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    if uses_main_client_chrome(window) {
        stonks_ui::components::draggable_chrome(element, window, cx)
    } else {
        element.h_full()
    }
}

pub(crate) fn main_window_controls(
    theme: &stonks_ui::Theme,
    window: &Window,
) -> Option<gpui_kit::Div> {
    uses_main_client_chrome(window).then(|| {
        stonks_ui::components::window_controls_with_close(theme, window, |_, window, cx| {
            if update_blocks_close(cx) {
                return;
            }
            #[cfg(target_os = "linux")]
            if cx
                .try_global::<DesktopLifecycle>()
                .and_then(|desktop| desktop.0.upgrade())
                .is_some_and(|desktop| desktop.hide_to_tray(window, cx))
            {
                return;
            }
            window.remove_window();
        })
    })
}

pub(crate) const APP_ID: &str = "com.rdxlabs.stonks.gpui";

/// Latest validated launch link, retained across startup and authentication.
/// Observe this global for warm launches; also check it when the session becomes ready.
pub(crate) struct PendingDeepLink(Option<DeepLink>);
impl Global for PendingDeepLink {}

impl PendingDeepLink {
    /// Take only when the active session can route the link. An empty read does not notify observers.
    pub(crate) fn take(cx: &mut App) -> Option<DeepLink> {
        cx.try_global::<Self>()?.0.as_ref()?;
        cx.global_mut::<Self>().0.take()
    }
}

pub(crate) struct Launch {
    instance: Option<instance::Instance>,
    link: Option<DeepLink>,
    persist: bool,
    pub(crate) automatic_renderer_override: bool,
}

pub(crate) fn supports_start_minimized(cx: &App) -> bool {
    cfg!(target_os = "windows") || matches!(cx.compositor_name(), "X11" | "Wayland")
}

fn should_start_minimized(saved: bool, supported: bool, has_link: bool) -> bool {
    saved && supported && !has_link
}

impl Launch {
    /// Returns None after a launcher command or successful secondary activation.
    pub(crate) fn from_environment() -> io::Result<Option<Self>> {
        let arguments: Vec<_> = env::args_os().skip(1).collect();
        if arguments.len() == 1 {
            match arguments[0].to_str() {
                Some("--enable-autostart") => return set_start_with_computer(true).map(|()| None),
                Some("--disable-autostart") => {
                    return set_start_with_computer(false).map(|()| None)
                }
                _ => {}
            }
        }
        let automatic_renderer_override = arguments.iter().any(|arg| arg == "--automatic-renderer");
        let candidate = deep_links::first_valid(&arguments);
        let persist = env::var("STONKS_ALLOW_MULTI_INSTANCE").as_deref() != Ok("1");
        let instance = if persist {
            let Some(instance) =
                instance::Instance::acquire(candidate.as_ref().map(|(raw, _)| *raw))?
            else {
                return Ok(None);
            };
            Some(instance)
        } else {
            None
        };
        Ok(Some(Self {
            instance,
            link: candidate.map(|(_, link)| link),
            persist,
            automatic_renderer_override,
        }))
    }

    /// `on_opened` records a successful first open, not just a queued request.
    pub(crate) fn run(self, cx: &mut App, on_opened: impl FnOnce() + 'static) {
        let state = window_state::WindowState::load(cx, self.persist);
        let start_minimized = should_start_minimized(
            cx.global::<crate::preferences::NativePreferences>()
                .saved
                .native_start_minimized,
            supports_start_minimized(cx),
            self.link.is_some(),
        );
        let explorer_layout = explorer_layout::ExplorerLayout::load(self.persist);
        cx.set_global(explorer_layout.clone());
        cx.set_global(PendingDeepLink(self.link));
        let lifecycle = Rc::new(Lifecycle {
            instance: self.instance,
            explorer_layout,
            minimize_on_start: Cell::new(start_minimized),
            state: RefCell::new(state),
            window: Cell::new(MainWindow::Closed),
            open_task: RefCell::new(None),
            poll_task: RefCell::new(None),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            hidden: Cell::new(false),
            #[cfg(target_os = "linux")]
            tray: RefCell::new(None),
            #[cfg(target_os = "linux")]
            hyprland_visibility: tray_hyprland::Visibility::start(cx.compositor_name()),
            #[cfg(target_os = "windows")]
            windows_tray: RefCell::new(None),
        });
        lifecycle.run(cx, on_opened);
    }
}

struct Lifecycle {
    explorer_layout: explorer_layout::ExplorerLayout,
    minimize_on_start: Cell<bool>,
    instance: Option<instance::Instance>,
    state: RefCell<window_state::WindowState>,
    window: Cell<MainWindow<AnyWindowHandle>>,
    open_task: RefCell<Option<Task<()>>>,
    poll_task: RefCell<Option<Task<()>>>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    hidden: Cell<bool>,
    #[cfg(target_os = "linux")]
    tray: RefCell<Option<tray::Tray>>,
    #[cfg(target_os = "linux")]
    hyprland_visibility: Option<tray_hyprland::Visibility>,
    #[cfg(target_os = "windows")]
    windows_tray: RefCell<Option<tray_windows::Tray>>,
}

#[cfg(target_os = "linux")]
struct DesktopLifecycle(std::rc::Weak<Lifecycle>);
#[cfg(target_os = "linux")]
impl Global for DesktopLifecycle {}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn tray_enabled(cx: &App) -> bool {
    cx.global::<crate::preferences::NativePreferences>()
        .saved
        .minimize_to_tray
}

impl Lifecycle {
    #[cfg(target_os = "linux")]
    fn sync_tray(&self, cx: &App) {
        let mut tray = self.tray.borrow_mut();
        if tray_enabled(cx) {
            tray.get_or_insert_with(tray::Tray::start);
        } else {
            tray.take();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn tray_available(&self, cx: &App) -> bool {
        if !tray_enabled(cx) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            self.tray
                .borrow()
                .as_ref()
                .is_some_and(tray::Tray::available)
        }
        #[cfg(target_os = "windows")]
        {
            self.windows_tray
                .borrow()
                .as_ref()
                .is_some_and(tray_windows::Tray::available)
        }
    }

    fn flush(&self) {
        self.state.borrow_mut().flush();
        self.explorer_layout.flush();
    }

    fn open(self: &Rc<Self>, cx: &mut App, on_opened: impl FnOnce() + 'static) {
        let mut state = self.window.get();
        if !state.begin_open() {
            return;
        }
        self.window.set(state);

        let minimized = self.minimize_on_start.get();
        let bounds = self.state.borrow().bounds(cx);
        let options = WindowOptions {
            window_decorations: Some(WindowDecorations::Server),
            titlebar: Some(TitlebarOptions {
                title: Some("Stonks Chat".into()),
                ..Default::default()
            }),
            app_id: Some(APP_ID.into()),
            window_bounds: Some(bounds),
            window_min_size: Some(size(
                px(window_state::MIN_WIDTH),
                px(window_state::MIN_HEIGHT),
            )),
            focus: !minimized,
            ..Default::default()
        };
        // The app view tree is bound to this window for the whole live session.
        let lifecycle = Rc::downgrade(self);
        let opening = gpui_kit::open_window(options, cx, move |window, cx| {
            let lifecycle = lifecycle
                .upgrade()
                .expect("desktop owns its window request");
            // GPUI has created the native window. Publish its handle before the
            // first draw so a close can be recognized before the task resolves.
            let handle = window.window_handle();
            let mut state = lifecycle.window.get();
            let _hide_requested = state.finish_open(handle);
            lifecycle.window.set(state);
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            lifecycle.hidden.set(false);
            cx.set_quit_mode(QuitMode::LastWindowClosed);

            let activate = !lifecycle.minimize_on_start.get();
            lifecycle.attach_window(window, cx);
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let lifecycle = Rc::downgrade(&lifecycle);
            // Run after GPUI has inserted the window and drawn its first frame.
            cx.defer(move |cx| {
                on_opened();
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                if let Some(lifecycle) = lifecycle.upgrade().filter(|lifecycle| {
                    _hide_requested && lifecycle.window.get().handle() == Some(handle)
                }) {
                    if lifecycle.hide(cx) {
                        return;
                    }
                }
                if activate {
                    cx.activate(true);
                    if minimized {
                        // A launcher/tray activation superseded the original unfocused request.
                        let _ = handle.update(cx, |_, window, _| window.activate_window());
                    }
                }
            });
            cx.new(|cx| AppView::new(window, cx))
        });
        let lifecycle = Rc::downgrade(self);
        self.open_task.replace(Some(cx.spawn(async move |cx| {
            let result = opening.await;
            let Some(lifecycle) = lifecycle.upgrade() else {
                return;
            };
            lifecycle.open_task.borrow_mut().take();
            cx.update(move |cx| {
                if let Err(error) = result {
                    lifecycle.window.set(MainWindow::Closed);
                    // Do not leave a windowless primary consuming launcher activations.
                    eprintln!("Could not open the Stonks window: {error}");
                    cx.quit();
                }
            });
        })));
    }

    fn attach_window(self: &Rc<Self>, window: &Window, cx: &App) {
        if self.minimize_on_start.get() {
            let lifecycle = Rc::downgrade(self);
            window.on_next_frame(move |window, _| {
                if lifecycle
                    .upgrade()
                    .is_some_and(|lifecycle| lifecycle.minimize_on_start.replace(false))
                {
                    window.minimize_window();
                }
            });
        }
        let lifecycle = Rc::downgrade(self);
        window.on_window_should_close(cx, move |window, _cx| {
            if update_blocks_close(_cx) {
                return false;
            }
            if let Some(lifecycle) = lifecycle.upgrade() {
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                if lifecycle.hide_to_tray(window, _cx) {
                    return false;
                }
                lifecycle.state.borrow_mut().capture(window.window_bounds());
            }
            true
        });
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn hide_to_tray(&self, window: &Window, cx: &App) -> bool {
        if !self.tray_available(cx) {
            return false;
        }
        if !self.hidden.get() {
            self.state.borrow_mut().capture(window.window_bounds());
        }
        #[cfg(target_os = "linux")]
        if let Some(visibility) = &self.hyprland_visibility {
            visibility.set(false);
        } else {
            // Minimize without dropping the window-bound voice and chat state.
            window.minimize_window();
        }
        #[cfg(target_os = "windows")]
        if !self.hidden.get() && !tray_windows::set_visible(window, false) {
            return false;
        }
        self.hidden.set(true);
        self.flush();
        true
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn hide(&self, cx: &mut App) -> bool {
        if !self.tray_available(cx) || update_blocks_close(cx) {
            return false;
        }
        let mut state = self.window.get();
        if let Some(handle) = state.handle() {
            handle
                .update(cx, |_, window, cx| self.hide_to_tray(window, cx))
                .unwrap_or(false)
        } else {
            state.request_visibility(false);
            self.window.set(state);
            false
        }
    }

    fn show(&self, cx: &mut App) {
        self.minimize_on_start.set(false);
        let mut state = self.window.get();
        state.request_visibility(true);
        self.window.set(state);
        if let Some(handle) = state.handle() {
            let _ = handle.update(cx, |_, window, _| {
                #[cfg(target_os = "linux")]
                {
                    self.hidden.set(false);
                    if let Some(visibility) = &self.hyprland_visibility {
                        visibility.set(true);
                        return;
                    }
                }
                #[cfg(target_os = "windows")]
                if tray_windows::set_visible(window, true) {
                    self.hidden.set(false);
                }
                window.activate_window();
            });
        }
    }

    fn quit(&self, cx: &App) {
        self.open_task.borrow_mut().take();
        cx.quit();
    }

    fn run(self: Rc<Self>, cx: &mut App, on_opened: impl FnOnce() + 'static) {
        #[cfg(target_os = "linux")]
        cx.set_global(DesktopLifecycle(Rc::downgrade(&self)));
        let lifecycle = Rc::downgrade(&self);
        cx.on_window_closed(move |_, id| {
            let Some(lifecycle) = lifecycle.upgrade() else {
                return;
            };
            // A true close ends this window's session; tray hiding never gets here.
            let mut state = lifecycle.window.get();
            if !state.close(|window| window.window_id() == id) {
                return;
            }
            lifecycle.window.set(state);
            lifecycle.minimize_on_start.set(false);
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            lifecycle.hidden.set(false);
            lifecycle.flush();
        })
        .detach();
        // Keep the lifecycle alive for the app, not for the lifetime of any window.
        let lifecycle = self.clone();
        cx.on_app_quit(move |_| {
            lifecycle.open_task.borrow_mut().take();
            lifecycle.poll_task.borrow_mut().take();
            lifecycle.flush();
            #[cfg(target_os = "linux")]
            lifecycle.tray.borrow_mut().take();
            #[cfg(target_os = "windows")]
            lifecycle.windows_tray.borrow_mut().take();
            std::future::ready(())
        })
        .detach();
        cx.set_quit_mode(QuitMode::Explicit);
        self.open(cx, on_opened);
        #[cfg(target_os = "linux")]
        self.sync_tray(cx);
        #[cfg(target_os = "windows")]
        match tray_windows::Tray::start() {
            Ok(tray) => *self.windows_tray.borrow_mut() = Some(tray),
            Err(error) => eprintln!("Windows tray unavailable: {error}"),
        }
        // Launches can arrive while the main window is opening or in the tray.
        let lifecycle = Rc::downgrade(&self);
        self.poll_task.replace(Some(cx.spawn(async move |cx| {
            let mut ticks = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let Some(this) = lifecycle.upgrade() else {
                    break;
                };
                if !cx.update(|cx| {
                    #[cfg(target_os = "linux")]
                    {
                        this.sync_tray(cx);
                    }
                    #[cfg(target_os = "linux")]
                    for action in this
                        .tray
                        .borrow()
                        .as_ref()
                        .into_iter()
                        .flat_map(tray::Tray::actions)
                    {
                        match action {
                            tray::Action::Show => this.show(cx),
                            tray::Action::Hide => {
                                this.hide(cx);
                            }
                            tray::Action::Quit => {
                                if !update_blocks_close(cx) {
                                    this.quit(cx);
                                    return false;
                                }
                            }
                        }
                    }
                    #[cfg(target_os = "windows")]
                    {
                        let action = this
                            .windows_tray
                            .borrow_mut()
                            .as_mut()
                            .and_then(tray_windows::Tray::poll);
                        match action {
                            Some(tray_windows::Action::Show) => this.show(cx),
                            Some(tray_windows::Action::Hide) => {
                                this.hide(cx);
                            }
                            Some(tray_windows::Action::Quit) => {
                                if !update_blocks_close(cx) {
                                    this.quit(cx);
                                    return false;
                                }
                            }
                            _ => {}
                        }
                    }
                    #[cfg(any(target_os = "linux", target_os = "windows"))]
                    if this.hidden.get() && !this.tray_available(cx) {
                        this.show(cx);
                    }
                    if let Some(instance) = &this.instance {
                        let mut activate = false;
                        instance.drain(|link| {
                            activate = true;
                            if let Some(link) = link {
                                cx.set_global(PendingDeepLink(Some(link)));
                            }
                        });
                        if activate {
                            this.show(cx);
                        }
                    }
                    if let Some(handle) = this.window.get().handle() {
                        let _ = handle.update(cx, |_, window, _| {
                            #[cfg(any(target_os = "linux", target_os = "windows"))]
                            if this.hidden.get() {
                                return;
                            }
                            this.state.borrow_mut().capture(window.window_bounds());
                        });
                    }
                    ticks = (ticks + 1) % 10;
                    if ticks == 0 {
                        this.flush();
                    }
                    true
                }) {
                    break;
                }
            }
        })));
    }
}

#[cfg(not(target_os = "windows"))]
fn config_home() -> io::Result<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no XDG config directory"))
}

#[cfg(target_os = "windows")]
pub(crate) fn config_home() -> io::Result<PathBuf> {
    env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no roaming AppData directory"))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_tiling_desktop, main_client_chrome, should_start_minimized};
    use gpui_kit::Decorations;

    #[test]
    fn only_non_tiling_linux_uses_client_decoration_fallback() {
        let client = Decorations::Client {
            tiling: Default::default(),
        };
        assert!(!main_client_chrome(true, true, client));
        assert!(!main_client_chrome(true, true, Decorations::Server));
        assert!(!main_client_chrome(false, false, client));
        assert!(!main_client_chrome(true, false, Decorations::Server));
        assert!(main_client_chrome(true, false, client));
    }

    #[test]
    fn recognizes_tiling_session_names() {
        for desktop in [
            "Hyprland",
            "Ryoku:Hyprland",
            "ryoku",
            "omarchy",
            "wlroots:Sway",
            "niri",
            "i3",
        ] {
            assert!(is_tiling_desktop(desktop), "{desktop}");
        }
        for desktop in ["", "GNOME", "ubuntu:GNOME", "KDE", "not-hyprland"] {
            assert!(!is_tiling_desktop(desktop), "{desktop}");
        }
    }

    #[test]
    fn startup_minimizes_only_when_requested_supported_and_not_opening_a_link() {
        assert!(should_start_minimized(true, true, false));
        assert!(!should_start_minimized(true, true, true));
        assert!(!should_start_minimized(true, false, false));
        assert!(!should_start_minimized(false, true, false));
    }
}
