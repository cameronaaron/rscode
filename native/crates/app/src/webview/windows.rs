//! platform/webview on Windows: a WebView2 (webview2-com) in a child window of GPUI's HWND, loading upstream's host
//! page (src/vs/workbench/contrib/webview/browser/pre/index.html) as macos.rs does. A WebResourceRequested handler
//! answers what the service worker answers there (the host page files and `https://*.vscode-resource.vscode-cdn.net`
//! resources), every other request goes to the network; `chrome.webview.postMessage` stands in for the window
//! `message` event. WebView2 makes its controller asynchronously on GPUI's message loop: until it arrives, the child
//! window holds the frame and visibility the controller takes on.

use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Once;

use gpui::{Bounds, Pixels, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
pub use std::rc::Rc as Retained;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL, CreateCoreWebView2EnvironmentWithOptions,
    GetAvailableCoreWebView2BrowserVersionString, ICoreWebView2, ICoreWebView2_22, ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
    ICoreWebView2ExecuteScriptCompletedHandler, ICoreWebView2Settings3, ICoreWebView2WebResourceRequestedEventArgs,
};
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CoreWebView2CustomSchemeRegistration, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    FocusChangedEventHandler, NavigationCompletedEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{E_POINTER, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, RGN_DIFF, RGN_ERROR, RGN_OR, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_STYLE, GetParent, GetWindowLongW, IsChild, RegisterClassW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER, SetParent, SetWindowPos, ShowWindow, WINDOW_EX_STYLE, WNDCLASSW, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_VISIBLE,
};
use windows::core::{HSTRING, Interface, PCWSTR, PWSTR, w};

use super::{BRIDGE_SCRIPT, HOST_SCHEME, MESSAGE_HANDLER, RESOURCE_AUTHORITY, Resources, Response, Webview, is_host_page, is_subdomain, reason, webview_url_parts};

/// The native view of a webview, which `place` shows.
pub type View = Rc<Host>;

thread_local! {
    static SUPPORTED: OnceCell<bool> = const { OnceCell::new() };
}

/// WebView2 calls back on the thread that made it, GPUI's main thread, which unit tests do not run on; the runtime
/// ships with Windows 10 and 11 but can be missing on an older or stripped install.
pub fn supported() -> bool {
    SUPPORTED.with(|supported| *supported.get_or_init(|| std::thread::current().name() == Some("main") && runtime_installed()))
}

fn runtime_installed() -> bool {
    let mut version = PWSTR::null();
    // SAFETY: the loader writes a CoTaskMem string or nothing; `take_pwstr` frees it.
    let found = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) }.is_ok() && !version.is_null();
    if !version.is_null() {
        take_pwstr(version);
    }
    if !found {
        eprintln!("[webview] WebView2: no WebView2 runtime is installed, webviews stay empty");
    }
    found
}

/// The child window a WebView2 controller fills, and the controller once WebView2 made it.
#[derive(Default)]
pub struct Host {
    hwnd: HWND,
    /// GPUI TestWindow has no HWND. A test can still identify the window that received GotFocus.
    #[cfg(test)]
    pub(crate) test_window: Cell<Option<gpui::AnyWindowHandle>>,
    /// WebView2 gained focus since the last panel update, before the page's focus poll.
    got_focus: Rc<Cell<Option<u64>>>,
    /// Another panel in this window has since requested the keyboard.
    superseded_by: RefCell<Option<std::rc::Weak<Host>>>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    webview: RefCell<Option<ICoreWebView2>>,
    /// The frame last set, in the parent's physical pixels.
    frame: Cell<Option<RECT>>,
    menu_clip: MenuClip,
    /// Visibility requested by layout, independent of temporary menu clipping failures.
    placed: Cell<bool>,
    /// The webview was dropped: a controller arriving later is closed at once.
    closed: Cell<bool>,
}

impl Host {
    fn new(parent: HWND) -> Self {
        Self { hwnd: child_window(parent), ..Self::default() }
    }

    fn move_to(&self, frame: RECT) {
        if self.frame.get() == Some(frame) {
            return;
        }
        self.frame.set(Some(frame));
        // SAFETY: the child window is this host's, alive until the webview drops.
        let _ = unsafe { SetWindowPos(self.hwnd, None, frame.left, frame.top, frame.right - frame.left, frame.bottom - frame.top, SWP_NOACTIVATE | SWP_NOZORDER) };
        if let Some(controller) = &*self.controller.borrow() {
            fit(controller, frame);
        }
    }

    /// The child style is independent of whether an ancestor clip is currently shown.
    fn requested_visible(&self) -> bool {
        // SAFETY: the HWND is owned by this live host.
        unsafe { GetWindowLongW(self.hwnd, GWL_STYLE) & WS_VISIBLE.0 as i32 != 0 }
    }

    /// Moving an editor between GPUI windows can leave its child HWND in the original window.
    pub(crate) fn belongs_to(&self, window: &Window) -> bool {
        #[cfg(test)]
        if self.hwnd.is_invalid() {
            return self.test_window.get().is_none_or(|owner| owner == window.window_handle());
        }
        self.parent_window() == Some(gpui_hwnd(window))
    }

    fn parent_window(&self) -> Option<HWND> {
        // SAFETY: the live child and GPUI windows are on this thread.
        unsafe { GetParent(self.hwnd) }.ok()
    }

    /// WebView2 floats above GPUI. Let GPUI draw only through the menu rectangles and receive
    /// outside clicks to dismiss the menu, leaving the rest of each panel visible.
    pub(crate) fn clip_menus(&self, window: &Window, menus: &[Bounds<Pixels>]) {
        #[cfg(test)]
        if self.hwnd.is_invalid() {
            return;
        }
        if menus.is_empty() && !self.menu_clip.blocked.get() && self.menu_clip.region.borrow().is_none() {
            return;
        }
        self.clip_menus_for_hwnd(gpui_hwnd(window), window.scale_factor(), menus);
    }

    fn clip_menus_for_hwnd(&self, parent: HWND, scale: f32, menus: &[Bounds<Pixels>]) {
        let Some(frame) = self.frame.get() else { return };
        let open = !menus.is_empty() && self.parent_window() == Some(parent);
        let holes = menus.iter().filter_map(|menu| menu_cutout(frame, physical_at_scale(scale, *menu)));
        let was_hidden = self.menu_clip.hidden.get();
        self.menu_clip.update(open, frame, holes, |enabled| {
            // SAFETY: this live child belongs to the host on the window thread.
            let _ = unsafe { EnableWindow(self.hwnd, enabled) };
        }, |holes| self.apply_region(frame, holes));
        if was_hidden != self.menu_clip.hidden.get() {
            self.sync_visibility();
        }
    }

    fn clip_notification(&self, hole: Option<RECT>) -> bool {
        let Some(frame) = self.frame.get() else { return false };
        self.menu_clip.update_notification(hole, |holes| self.apply_region(frame, holes))
    }

    fn apply_region(&self, frame: RECT, holes: &[RECT]) -> bool {
        if holes.is_empty() {
            // SAFETY: remove the system-owned region from this live host's child.
            return unsafe { SetWindowRgn(self.hwnd, None, true) } != 0;
        }
        let full = RECT { left: 0, top: 0, right: frame.right - frame.left, bottom: frame.bottom - frame.top };
        set_region(self.hwnd, &[full], holes)
    }

    /// A menu command can request focus before the next paint. Retry a transient clear
    /// immediately rather than moving focus into a disabled child.
    /// `menu_return` marks the menu's own focus return, which belongs to the document that
    /// opened the menu. An explicit panel focus request belongs to the panel.
    pub(crate) fn clear_menu_for_focus(&self, window: &Window, menu_return: bool) -> bool {
        if !self.belongs_to(window) {
            return false;
        }
        // SAFETY: GetFocus queries this UI thread. The handle is only compared, never dereferenced.
        let previous = unsafe { GetFocus() };
        self.clip_menus(window, &[]);
        if self.menu_clip.blocked.get() {
            self.clip_menus(window, &[]);
        }
        let blocked = self.menu_clip.blocked.get();
        self.menu_clip.cancel_focus();
        self.menu_clip.pending_focus.set(blocked.then_some((previous, window.focus_request_generation())));
        self.menu_clip.menu_return.set(blocked && menu_return);
        !blocked
    }

    pub(crate) fn cancel_pending_focus_for(&self, target: &View) {
        if self.parent_window().is_some_and(|parent| Some(parent) == target.parent_window()) {
            self.menu_clip.cancel_focus();
            self.superseded_by.replace((self.hwnd != target.hwnd).then(|| Rc::downgrade(target)));
        }
    }

    // A sibling can lose and regain the same HWND before the next page poll. Cancel
    // its superseding request on the native transition, before a retry paint can steal focus.
    fn got_focus(&self, generation: u64) {
        self.got_focus.set(Some(generation));
        if let Some(target) = self.superseded_by.take().and_then(|host| host.upgrade())
            && !target.closed.get() && self.parent_window().is_some_and(|parent| Some(parent) == target.parent_window())
        {
            target.menu_clip.cancel_focus();
        }
    }

    /// A page report can arrive before render consumes GotFocus or after it blurred GPUI.
    /// Even a request for the already focused GPUI handle supersedes an earlier native click.
    pub(crate) fn accepts_report(&self, has_keyboard: bool, gpui_focused: bool, generation: u64) -> bool {
        has_keyboard && self.superseded_by.borrow().is_none() && self.got_focus.get().map_or(!gpui_focused, |native| native == generation)
    }

    /// Clear the original child's clip even if the panel moved. An empty clip
    /// uses no coordinates from the dispatch window and never requests focus.
    pub(crate) fn clear_menu_after_dismissal(&self) {
        self.menu_clip.cancel_menu_return();
        if !self.menu_clip.blocked.get() && self.menu_clip.region.borrow().is_none() {
            return;
        }
        let Some(parent) = self.parent_window() else { return };
        self.clip_menus_for_hwnd(parent, 1., &[]);
        if self.menu_clip.blocked.get() {
            self.clip_menus_for_hwnd(parent, 1., &[]);
        }
    }

    /// A content refresh replaced the document in this host.
    pub(crate) fn document_replaced(&self) {
        self.menu_clip.cancel_menu_return();
    }

    pub(crate) fn restore_pending_focus(&self, window: &Window, cx: &gpui::App) {
        if self.menu_clip.pending_focus.get().is_none() {
            return;
        }
        // Another editor or native child may have taken focus during the retries.
        // SAFETY: GetFocus queries the calling thread only.
        let current = unsafe { GetFocus() };
        let eligible = !self.closed.get() && self.placed.get() && window.is_window_active()
            && window.focused(cx).is_none() && self.belongs_to(window) && self.menu_clip.focus_unchanged(current, gpui_hwnd(window), window.focus_request_generation());
        self.menu_clip.restore_focus(eligible, || self.move_focus());
    }

    pub(crate) fn retry_menu_clip(&self) -> bool {
        self.menu_clip.retry_next_frame()
    }

    pub(crate) fn schedule_menu_retry(&self) -> bool {
        self.menu_clip.schedule_retry()
    }

    pub(crate) fn take_menu_retry(&self) -> bool {
        !self.closed.get() && self.menu_clip.take_retry()
    }

    fn move_focus(&self) {
        if let Some(controller) = &*self.controller.borrow() {
            // SAFETY: a live controller on its thread.
            let _ = unsafe { controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
        }
    }

    fn set_visible(&self, visible: bool) {
        self.placed.set(visible);
        self.sync_visibility();
    }

    fn sync_visibility(&self) {
        let visible = self.placed.get() && !self.menu_clip.hidden.get();
        // SAFETY: as in `move_to`.
        unsafe {
            if self.requested_visible() == visible {
                return;
            }
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
        if let Some(controller) = &*self.controller.borrow() {
            // SAFETY: a controller of this host, on its thread.
            let _ = unsafe { controller.SetIsVisible(visible) };
        }
    }
}

/// The controller over all of its host, whose origin `frame` is.
fn fit(controller: &ICoreWebView2Controller, frame: RECT) {
    // SAFETY: a live controller on its thread.
    unsafe {
        let _ = controller.SetBounds(RECT { left: 0, top: 0, right: frame.right - frame.left, bottom: frame.bottom - frame.top });
        let _ = controller.NotifyParentWindowPositionChanged();
    }
}

pub(super) struct Native {
    host: Rc<Host>,
    #[cfg(test)]
    test_keyboard: Option<Rc<Cell<bool>>>,
    /// GPUI's window, which gets the keyboard back.
    parent: HWND,
}

impl Native {
    pub(super) fn new(window: &Window, resources: Rc<Resources>, url: String) -> Self {
        let parent = gpui_hwnd(window);
        let host = Rc::new(Host::new(parent));
        create(host.clone(), resources, url, window.focus_request_generation_reader());
        Native {
            host,
            parent,
            #[cfg(test)]
            test_keyboard: None,
        }
    }

    #[cfg(test)]
    pub(super) fn for_focus_test(got_focus: Rc<Cell<Option<u64>>>, keyboard: Rc<Cell<bool>>) -> Self {
        Self { host: Rc::new(Host { got_focus, ..Host::default() }), parent: HWND::default(), test_keyboard: Some(keyboard) }
    }

    pub(super) fn take_native_focus(&self, window: &Window) -> bool {
        self.host.got_focus.take() == Some(window.focus_request_generation()) && self.host.superseded_by.borrow().is_none()
    }

    pub(super) fn menu_blocks_input(&self) -> bool {
        self.host.menu_clip.blocked.get()
    }

    pub(super) fn view(&self) -> View {
        self.host.clone()
    }

    pub(super) fn hide(&self) {
        self.release_keyboard();
        self.host.set_visible(false);
    }

    /// Gives the WebView2 the keyboard, as a click into it does.
    pub(super) fn take_keyboard(&self) {
        #[cfg(test)]
        if let Some(keyboard) = &self.test_keyboard {
            keyboard.set(true);
            return;
        }
        if self.has_keyboard() {
            return;
        }
        self.host.move_focus();
    }

    /// Gives the keyboard back to GPUI's window.
    pub(super) fn release_keyboard(&self) {
        self.host.menu_clip.cancel_focus();
        self.host.got_focus.set(None);
        #[cfg(test)]
        if let Some(keyboard) = &self.test_keyboard {
            keyboard.set(false);
            return;
        }
        if self.has_keyboard() {
            // SAFETY: GPUI's window, alive while its webviews are.
            let _ = unsafe { SetFocus(Some(self.parent)) };
        }
    }

    /// Whether the host window or a window inside it, WebView2's, has the keyboard.
    pub(super) fn has_keyboard(&self) -> bool {
        #[cfg(test)]
        if let Some(keyboard) = &self.test_keyboard {
            return keyboard.get();
        }
        // SAFETY: plain window queries.
        unsafe {
            let focused = GetFocus();
            !focused.is_invalid() && (focused == self.host.hwnd || IsChild(self.host.hwnd, focused).as_bool())
        }
    }

    /// WebView2's DevTools window.
    pub(super) fn open_inspector(&self) {
        if let Some(webview) = &*self.host.webview.borrow() {
            // SAFETY: a live webview on its thread.
            let _ = unsafe { webview.OpenDevToolsWindow() };
        }
    }

    /// Runs `script` in the host page; before WebView2 made the webview there is no page to run it in, as on macOS
    /// before the host page loaded.
    pub(super) fn evaluate(&self, script: &str) {
        if let Some(webview) = &*self.host.webview.borrow() {
            // SAFETY: a live webview on its thread.
            let _ = unsafe { webview.ExecuteScript(&HSTRING::from(script), None::<&ICoreWebView2ExecuteScriptCompletedHandler>) };
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        self.release_keyboard();
        self.host.closed.set(true);
        #[cfg(test)]
        if self.test_keyboard.is_some() {
            return;
        }
        self.host.webview.take();
        if let Some(controller) = self.host.controller.take() {
            // SAFETY: the controller is this webview's; Close releases its handlers and browser process share.
            let _ = unsafe { controller.Close() };
        }
        // SAFETY: the host window is this webview's; a clip view holding it gave it back on `remove`.
        let _ = unsafe { DestroyWindow(self.host.hwnd) };
    }
}

/// Makes the environment, then the controller in `host`, then loads `url` once the bridge script is in place.
fn create(host: Rc<Host>, resources: Rc<Resources>, url: String, focus_request_generation: impl Fn() -> u64 + 'static) {
    let folder = data_folder();
    let created = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, environment| {
        result.inspect_err(|error| eprintln!("[webview] WebView2: {error}"))?;
        let environment = environment.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        if host.closed.get() {
            return Ok(());
        }
        let hwnd = host.hwnd;
        let controller_environment = environment.clone();
        let made = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller| {
            result.inspect_err(|error| eprintln!("[webview] WebView2: {error}"))?;
            let controller = controller.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            attach(&host, &controller_environment, controller, resources, url, focus_request_generation).inspect_err(|error| eprintln!("[webview] WebView2: {error}"))
        }));
        // SAFETY: the host window is alive: `closed` is not set.
        unsafe { environment.CreateCoreWebView2Controller(hwnd, &made) }.inspect_err(|error| eprintln!("[webview] WebView2: {error}"))
    }));
    let options: ICoreWebView2EnvironmentOptions = environment_options().into();
    // SAFETY: the completion handler runs on this thread from GPUI's message loop.
    if let Err(error) = unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, Some(&options), &created) } {
        eprintln!("[webview] WebView2: {error}");
    }
}

/// All views sharing the profile register the same scheme. Each request handler checks its own authority.
fn environment_options() -> CoreWebView2EnvironmentOptions {
    let scheme = CoreWebView2CustomSchemeRegistration::new(HOST_SCHEME.to_string());
    // SAFETY: `scheme` is owned exclusively here before it is handed to `options`.
    unsafe {
        scheme.set_treat_as_secure(true);
        scheme.set_has_authority_component(true);
        scheme.set_allowed_origins(vec!["*".to_string()]);
    }
    let options = CoreWebView2EnvironmentOptions::default();
    // SAFETY: `options` is owned exclusively here before it is handed to WebView2.
    unsafe {
        options.set_scheme_registrations(vec![Some(scheme.into())]);
    }
    options
}

/// WebView2's profile, beside the app's other per-machine data: `%LOCALAPPDATA%\<nameShort>\WebView2`. Without
/// LOCALAPPDATA the empty folder is WebView2's own default, beside the executable.
fn data_folder() -> HSTRING {
    match std::env::var_os("LOCALAPPDATA") {
        Some(local) => HSTRING::from(PathBuf::from(local).join(crate::product::name_short()).join("WebView2").as_os_str()),
        None => HSTRING::new(),
    }
}

fn attach(host: &Rc<Host>, environment: &ICoreWebView2Environment, controller: ICoreWebView2Controller, resources: Rc<Resources>, url: String, focus_request_generation: impl Fn() -> u64 + 'static) -> windows::core::Result<()> {
    // SAFETY: WebView2 calls on GPUI's main thread, the thread of every object here.
    unsafe {
        if host.closed.get() {
            return controller.Close();
        }
        // The page background shows until the host page paints, as the transparent iframe does upstream.
        controller.cast::<ICoreWebView2Controller2>()?.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 })?;
        let webview = controller.CoreWebView2()?;
        let settings = webview.Settings()?;
        settings.SetIsStatusBarEnabled(false)?;
        // Chromium's own keys (Ctrl+F, Ctrl+P, F5) stay off, as in Electron's webview; editing keys still work.
        settings.cast::<ICoreWebView2Settings3>()?.SetAreBrowserAcceleratorKeysEnabled(false)?;

        // A filter's `*` matches any text, `/` included: the handler checks the scheme and host itself.
        for filter in [format!("{HOST_SCHEME}://*/*"), format!("https://*.{RESOURCE_AUTHORITY}/*")] {
            // The resources load in the host page's content iframe, which only source kinds (ICoreWebView2_22) reach.
            match webview.cast::<ICoreWebView2_22>() {
                Ok(webview) => webview.AddWebResourceRequestedFilterWithRequestSourceKinds(&HSTRING::from(filter), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL)?,
                Err(_) => webview.AddWebResourceRequestedFilter(&HSTRING::from(filter), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
            }
        }
        let mut token = 0;
        // Record the GPUI request generation and cancel an older sibling request on the
        // native transition. The host page polls focus, so its message can arrive later.
        let focus_host = Rc::downgrade(host);
        controller.add_GotFocus(
            &FocusChangedEventHandler::create(Box::new(move |_, _| {
                if let Some(host) = focus_host.upgrade() {
                    host.got_focus(focus_request_generation());
                }
                Ok(())
            })),
            &mut token,
        )?;
        let requested_environment = environment.clone();
        let requested_resources = resources.clone();
        webview.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| match args {
                Some(args) => answer(&requested_environment, &requested_resources, args).inspect_err(|error| eprintln!("[webview] WebView2: {error}")),
                None => Ok(()),
            })),
            &mut token,
        )?;
        webview.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut source = PWSTR::null();
                args.Source(&mut source)?;
                // This is the top-level WebMessageReceived event. Check which page sent it.
                if !is_host_page(&resources.host_url, &take_pwstr(source)) {
                    return Ok(());
                }
                let mut text = PWSTR::null();
                if args.TryGetWebMessageAsString(&mut text).is_err() {
                    return Ok(());
                }
                resources.receive(&take_pwstr(text));
                Ok(())
            })),
            &mut token,
        )?;

        // `window.open` gets no window, as WKWebView and WebKitGTK give none without a delegate; links go through the
        // host page's `did-click-link`.
        webview.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| match args {
                Some(args) => args.SetHandled(true),
                None => Ok(()),
            })),
            &mut token,
        )?;

        // A host page that fails to load posts nothing, so the workbench would wait on it without a word.
        webview.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut success = windows::core::BOOL::default();
                args.IsSuccess(&mut success)?;
                if !success.as_bool() {
                    let mut status = Default::default();
                    args.WebErrorStatus(&mut status)?;
                    eprintln!("[webview] WebView2: navigation failed, COREWEBVIEW2_WEB_ERROR_STATUS {}", status.0);
                }
                Ok(())
            })),
            &mut token,
        )?;

        // A crashed or killed browser or renderer process posts nothing either.
        webview.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = Default::default();
                args.ProcessFailedKind(&mut kind)?;
                eprintln!("[webview] WebView2: process failed, COREWEBVIEW2_PROCESS_FAILED_KIND {}", kind.0);
                Ok(())
            })),
            &mut token,
        )?;

        let loading = webview.clone();
        let added = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |result, _| {
            result?;
            loading.Navigate(&HSTRING::from(url)).inspect_err(|error| eprintln!("[webview] WebView2: {error}"))
        }));
        webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(bridge_script()), &added)?;

        if let Some(frame) = host.frame.get() {
            fit(&controller, frame);
        }
        controller.SetIsVisible(host.requested_visible())?;
        *host.webview.borrow_mut() = Some(webview);
        *host.controller.borrow_mut() = Some(controller);
    }
    Ok(())
}

/// BRIDGE_SCRIPT posts through WebKit's message handler. WebView2 runs document-created scripts in
/// every frame, so install the shim and the bridge only in the top frame.
fn bridge_script() -> String {
    format!("if (window === window.top) {{ window.webkit = {{ messageHandlers: {{ {MESSAGE_HANDLER}: {{ postMessage: message => window.chrome.webview.postMessage(message) }} }} }}; {BRIDGE_SCRIPT} }}")
}

/// Host files are answered immediately. A deferral holds a resource request until the file service answers.
unsafe fn answer(environment: &ICoreWebView2Environment, resources: &Resources, args: ICoreWebView2WebResourceRequestedEventArgs) -> windows::core::Result<()> {
    // SAFETY: the event's objects on WebView2's thread.
    unsafe {
        let request = args.Request()?;
        let mut uri = PWSTR::null();
        request.Uri(&mut uri)?;
        let uri = take_pwstr(uri);
        if uri.split_once(':').is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(HOST_SCHEME)) {
            let mut method = PWSTR::null();
            request.Method(&mut method)?;
            return respond(environment, &args, resources.serve_host(&take_pwstr(method), &uri));
        }
        let Some((host, path, query)) = webview_url_parts(&uri) else { return Ok(()) };
        // Another host the filter's `*` matched gets no response and goes to the network.
        if !is_subdomain(&host, RESOURCE_AUTHORITY) {
            return Ok(());
        }
        let mut range = PWSTR::null();
        let range = request.Headers()?.GetHeader(w!("Range"), &mut range).ok().map(|()| take_pwstr(range));
        let deferral = args.GetDeferral()?;
        let environment = environment.clone();
        resources.serve("https", &host, &path, &query, range, move |response| {
            let _ = respond(&environment, &args, response).inspect_err(|error| eprintln!("[webview] WebView2: {error}"));
            let _ = deferral.Complete();
        });
        Ok(())
    }
}

/// The response to a WebResourceRequested event. WebView2 never finishes a navigation whose response has an empty
/// reason phrase, so it gets the status's standard one.
fn respond(environment: &ICoreWebView2Environment, args: &ICoreWebView2WebResourceRequestedEventArgs, (status, headers, body): Response) -> windows::core::Result<()> {
    // One header per `\n`, as WebView2's samples and wry join them.
    let headers: String = headers.iter().map(|(key, value)| format!("{key}: {value}\n")).collect();
    // SAFETY: the event's objects on WebView2's thread; the stream copies `body`.
    unsafe {
        let stream = SHCreateMemStream(Some(&body));
        let response = environment.CreateWebResourceResponse(stream.as_ref(), status.into(), &HSTRING::from(reason(status)), &HSTRING::from(headers))?;
        args.SetResponse(&response)
    }
}

/// Shows `view` over `bounds`, in GPUI window coordinates.
pub fn place(view: &View, window: &Window, bounds: Bounds<Pixels>, _cx: &mut gpui::App) {
    #[cfg(test)]
    if view.hwnd.is_invalid() {
        return;
    }
    view.move_to(physical(window, bounds));
    view.set_visible(true);
}

pub(super) type PhysicalRect = RECT;

/// As for menus, round the absolute child and list independently before converting to child coordinates.
pub(super) fn notification_cutout(scale: f32, frame: Bounds<Pixels>, list: Bounds<Pixels>) -> Option<PhysicalRect> {
    // physical_at_scale gives a placed HWND at least one pixel even when there is no visible content.
    if frame.is_empty() || list.is_empty() {
        return None;
    }
    menu_cutout(physical_at_scale(scale, frame), physical_at_scale(scale, list))
}

/// Leave the WebView2 controller visible and focused. A window region excludes both painting and input.
/// For a clipped page the parent HWND owns the input region, including the notebook find widget.
pub(super) fn clip_overlay(view: &View, clip: Option<&ClipView>, hole: Option<PhysicalRect>) -> bool {
    if view.closed.get() || view.hwnd.is_invalid() {
        return true;
    }
    if let Some(clip) = clip {
        clip.update_region(hole)
    } else {
        view.clip_notification(hole)
    }
}

/// Each writer contributes holes to the same window region. A passive notification never disables
/// the child or changes menu focus. Only successful writes become the other writer's starting point.
fn with_notification(holes: &[RECT], notice: Option<RECT>, apply: impl FnOnce(&[RECT]) -> bool) -> bool {
    let Some(notice) = notice else { return apply(holes) };
    match holes {
        [] => apply(&[notice]),
        [one] => apply(&[*one, notice]),
        _ => {
            let mut combined = Vec::with_capacity(holes.len() + 1);
            combined.extend_from_slice(holes);
            combined.push(notice);
            apply(&combined)
        }
    }
}

type ClipShape = (Vec<RECT>, Option<RECT>);

#[derive(Default)]
struct ClipRegion {
    /// Hit rectangles and notebook find widget accepted by Windows, and the most recent request.
    shape: Option<ClipShape>,
    pending: Option<ClipShape>,
    notification: Option<RECT>,
}

impl ClipRegion {
    fn request(&mut self, shape: ClipShape) {
        self.pending = (self.shape.as_ref() != Some(&shape)).then_some(shape);
    }

    fn update(&mut self, notice: Option<RECT>, apply: impl FnOnce(&[RECT], &[RECT]) -> bool) -> bool {
        let Some((rects, find)) = self.pending.as_ref().or(self.shape.as_ref()) else { return false };
        if self.pending.is_none() && self.notification == notice {
            return true;
        }
        if !with_notification(find.as_slice(), notice, |holes| apply(rects, holes)) {
            return false;
        }
        if let Some(shape) = self.pending.take() {
            self.shape = Some(shape);
        }
        self.notification = notice;
        true
    }
}

/// The notebook's back layer webview (backLayerWebView.ts) lies behind the cells upstream; here it floats over GPUI's
/// layer, so a clip window holds it: it shows the webview inside the notebook list only, and over its outputs and
/// markdown previews only, where presses reach it; GPUI's cells show and take presses everywhere else. One window
/// region does both, where Linux has an input shape beside the drawn one.
pub struct ClipView {
    hwnd: HWND,
    /// GPUI's window, which gets the webview's host back on `remove`.
    parent: HWND,
    host: Rc<Host>,
    region: RefCell<ClipRegion>,
    visible: Cell<bool>,
    removed: Cell<bool>,
}

impl ClipView {
    pub(super) fn belongs_to(&self, window: &Window) -> bool {
        !self.removed.get() && self.parent == gpui_hwnd(window)
    }

    pub fn hide(&self) {
        self.visible.set(false);
        // SAFETY: the clip window is this clip view's.
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
    }

    pub fn remove(&self) {
        self.removed.set(true);
        // SAFETY: the host and clip windows are alive; the host goes back to GPUI's window so destroying the clip
        // leaves it to its webview's drop.
        unsafe {
            self.host.set_visible(false);
            let _ = SetParent(self.host.hwnd, Some(self.parent));
            let _ = DestroyWindow(self.hwnd);
        }
    }

    /// A hidden clip window over `window` holding `webview`.
    pub fn new(window: &Window, webview: &Webview) -> Retained<Self> {
        let parent = gpui_hwnd(window);
        let hwnd = child_window(parent);
        let host = &webview.native.host;
        // SAFETY: both windows are alive and of this thread.
        let _ = unsafe { SetParent(host.hwnd, Some(hwnd)) };
        host.frame.set(None);
        host.set_visible(true);
        Rc::new(ClipView { hwnd, parent, host: host.clone(), region: RefCell::default(), visible: Cell::new(false), removed: Cell::new(false) })
    }

    /// Shows the clip over `bounds` in GPUI window coordinates, its webview at `webview` (relative to the clip's
    /// origin, as `hit_rects` are).
    pub fn place(&self, webview: &View, window: &Window, bounds: Bounds<Pixels>, webview_frame: Bounds<Pixels>, hit_rects: Vec<Bounds<Pixels>>, hole: Option<Bounds<Pixels>>, _cx: &mut gpui::App) {
        self.visible.set(true);
        let frame = physical(window, bounds);
        // SAFETY: the clip window is this clip view's.
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, frame.left, frame.top, frame.right - frame.left, frame.bottom - frame.top, SWP_NOACTIVATE | SWP_NOZORDER);
        }
        webview.move_to(physical(window, webview_frame));
        let rects: Vec<RECT> = hit_rects.into_iter().map(|rect| physical(window, rect)).collect();
        let hole = hole.map(|hole| physical(window, hole));
        // Placement::update_clip applies the list shape and the current notification together.
        self.region.borrow_mut().request((rects, hole));
        if !self.pending_region() {
            // SAFETY: this clip still owns its child window and its accepted shape.
            let _ = unsafe { ShowWindow(self.hwnd, SW_SHOWNA) };
        }
    }

    pub(super) fn pending_region(&self) -> bool {
        !self.removed.get() && self.region.borrow().pending.is_some()
    }

    fn update_region(&self, notice: Option<RECT>) -> bool {
        if self.removed.get() {
            return true;
        }
        let pending = self.pending_region();
        let accepted = self.region.borrow_mut().update(notice, |rects, holes| set_region(self.hwnd, rects, holes));
        if pending && self.visible.get() {
            // SAFETY: the clip has not been removed. A failed list shape must not cover unowned rows.
            let _ = unsafe { ShowWindow(self.hwnd, if accepted { SW_SHOWNA } else { SW_HIDE }) };
        }
        accepted
    }
}

/// Input follows the menu even when Windows rejects a region change. Cache only the region
/// Windows accepted so a later paint can retry, including after dismissal.
#[derive(Default)]
struct MenuClip {
    blocked: Cell<bool>,
    hidden: Cell<bool>,
    failures: Cell<u8>,
    failed_clear: Cell<bool>,
    /// The native keyboard owner and GPUI request generation when the clear failed.
    pending_focus: Cell<Option<(HWND, u64)>>,
    /// The pending focus is the menu's return rather than an explicit panel focus request.
    menu_return: Cell<bool>,
    delayed_retry: Cell<bool>,
    region: RefCell<Option<(RECT, Vec<RECT>)>>,
    notification: Cell<Option<RECT>>,
}

impl MenuClip {
    fn focus_unchanged(&self, current: HWND, parent: HWND, generation: u64) -> bool {
        self.pending_focus.get().is_some_and(|(previous, requested)| generation == requested && (current == parent || current == previous))
    }

    fn cancel_focus(&self) {
        self.pending_focus.set(None);
        self.menu_return.set(false);
    }

    // A stale dismissal or a replacement loses only the menu's own focus return.
    fn cancel_menu_return(&self) {
        if self.menu_return.get() {
            self.cancel_focus();
        }
    }

    fn restore_focus(&self, eligible: bool, move_focus: impl FnOnce()) {
        if self.take_pending_focus(eligible) {
            move_focus();
        }
    }

    fn take_pending_focus(&self, eligible: bool) -> bool {
        if !eligible {
            self.cancel_focus();
        }
        let restore = !self.blocked.get() && self.pending_focus.take().is_some();
        if restore {
            self.menu_return.set(false);
        }
        restore
    }

    /// At most one timer is outstanding. Release its slot before the next paint so
    /// another failure can schedule a fresh retry without a tight redraw loop.
    fn schedule_retry(&self) -> bool {
        self.failures.get() > 3 && !self.delayed_retry.replace(true)
    }

    fn take_retry(&self) -> bool {
        self.delayed_retry.take() && self.hidden.get()
    }

    // Limit immediate redraws while Windows refuses the region.
    fn retry_next_frame(&self) -> bool {
        matches!(self.failures.get(), 1..=3)
    }

    fn update_notification(&self, notice: Option<RECT>, apply: impl FnOnce(&[RECT]) -> bool) -> bool {
        let region = self.region.borrow();
        let menus = region.as_ref().map_or(&[][..], |(_, holes)| holes.as_slice());
        if !with_notification(menus, notice, apply) {
            return false;
        }
        self.notification.set(notice);
        true
    }

    fn update(&self, open: bool, frame: RECT, holes: impl Iterator<Item = RECT>, enable: impl FnOnce(bool), apply: impl FnOnce(&[RECT]) -> bool) {
        if open {
            self.cancel_focus();
        }
        let next = open.then(|| (frame, holes.collect::<Vec<_>>())).filter(|(_, holes)| !holes.is_empty());
        let changed = *self.region.borrow() != next;
        let failed = changed && !with_notification(next.as_ref().map_or(&[], |(_, holes)| holes.as_slice()), self.notification.get(), apply);
        // A failed clear still leaves a native hole. Do not expose it or accept input through it.
        self.hidden.set(failed);
        let clearing = failed && next.is_none();
        if self.failed_clear.replace(clearing) != clearing || !failed {
            self.failures.set(0);
        }
        self.failures.set(if failed { self.failures.get().saturating_add(1) } else { 0 });
        let blocked = open || failed;
        if self.blocked.replace(blocked) != blocked {
            enable(!blocked);
        }
        if changed && !failed {
            self.region.replace(next);
        }
    }
}

fn menu_cutout(frame: RECT, menu: RECT) -> Option<RECT> {
    let left = frame.left.max(menu.left) - frame.left;
    let top = frame.top.max(menu.top) - frame.top;
    let right = frame.right.min(menu.right) - frame.left;
    let bottom = frame.bottom.min(menu.bottom) - frame.top;
    (left < right && top < bottom).then_some(RECT { left, top, right, bottom })
}

fn set_region(hwnd: HWND, rects: &[RECT], holes: &[RECT]) -> bool {
    // SAFETY: GDI regions this function owns until SetWindowRgn takes the combined one.
    unsafe {
        let region = CreateRectRgn(0, 0, 0, 0);
        if region.is_invalid() {
            return false;
        }
        let combine = |rect: &RECT, mode| {
            let part = CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom);
            if part.is_invalid() {
                return false;
            }
            let result = CombineRgn(Some(region), Some(region), Some(part), mode);
            let _ = DeleteObject(part.into());
            result != RGN_ERROR
        };
        if rects.iter().all(|rect| combine(rect, RGN_OR)) && holes.iter().all(|hole| combine(hole, RGN_DIFF)) && SetWindowRgn(hwnd, Some(region), true) != 0 {
            return true;
        }
        let _ = DeleteObject(region.into());
        false
    }
}

/// `bounds` in GPUI's logical pixels as the physical pixels Win32 places child windows in.
fn physical(window: &Window, bounds: Bounds<Pixels>) -> RECT {
    physical_at_scale(window.scale_factor(), bounds)
}

fn physical_at_scale(scale: f32, bounds: Bounds<Pixels>) -> RECT {
    let value = |pixels: Pixels| (f32::from(pixels) * scale).round() as i32;
    let (left, top) = (value(bounds.origin.x), value(bounds.origin.y));
    RECT { left, top, right: left + value(bounds.size.width).max(1), bottom: top + value(bounds.size.height).max(1) }
}

/// A hidden child window of `parent`.
fn child_window(parent: HWND) -> HWND {
    static REGISTER: Once = Once::new();
    let class = w!("RSCodeWebviewHost");
    // SAFETY: this module's window class with DefWindowProcW; GPUI's window is alive.
    unsafe {
        let instance = GetModuleHandleW(None).expect("the executable's module").into();
        REGISTER.call_once(|| {
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance, lpszClassName: class, ..Default::default() });
        });
        CreateWindowExW(WINDOW_EX_STYLE::default(), class, PCWSTR::null(), WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS, 0, 0, 0, 0, Some(parent), None, Some(instance), None).expect("a child window")
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: the arguments Windows passed this window procedure.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn gpui_hwnd(window: &Window) -> HWND {
    let handle = HasWindowHandle::window_handle(window).expect("an open window has a handle");
    let RawWindowHandle::Win32(handle) = handle.as_raw() else { unreachable!("GPUI on Windows has Win32 handles") };
    HWND(handle.hwnd.get() as *mut std::ffi::c_void)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};
    use windows::Win32::Graphics::Gdi::{COMPLEXREGION, GetWindowRgn, HRGN, PtInRegion};
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::WS_POPUP;

    // GPUI's TestWindow has no HWND. Supply a hidden parent and use the real host child without a controller.
    struct Fixture {
        parent: HWND,
        region: HRGN,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: this thread owns the parent (which destroys its children) and the region used for queries.
            unsafe {
                let _ = DestroyWindow(self.parent);
                let _ = DeleteObject(self.region.into());
            }
        }
    }
    fn fixture() -> Fixture {
        // SAFETY: STATIC is a system class. The fixture owns both handles on this thread until after the host drops.
        let fixture = unsafe {
            let parent = CreateWindowExW(WINDOW_EX_STYLE::default(), w!("STATIC"), PCWSTR::null(), WS_POPUP, 0, 0, 400, 300, None, None, None, None).expect("hidden parent");
            Fixture { parent, region: CreateRectRgn(0, 0, 0, 0) }
        };
        assert!(!fixture.region.is_invalid());
        fixture
    }

    #[gpui::test]
    fn notifications_round_the_child_and_list_separately_at_fractional_scale(cx: &mut gpui::TestAppContext) {
        use crate::webview::{Overlay, Placement};

        let fixture = fixture();
        let host = Rc::new(Host::new(fixture.parent));
        let cx = cx.add_empty_window();
        cx.simulate_scale_factor_change(1.25);
        cx.run_until_parked();
        let overlay = Rc::new(Overlay::default());
        let page = Placement::recorded(&overlay);
        // The same 2px logical offset yields 5 - 3 = 2, then 3 - 0 = 3 physical pixels.
        for (origin, edge) in [(2., 2), (0., 3)] {
            let frame = Bounds::new(point(px(origin), px(origin)), size(px(80.), px(80.)));
            let list = Bounds::new(point(px(origin + 2.), px(origin + 2.)), size(px(8.), px(12.)));
            let hole = cx.update(|window, cx| {
                overlay.set(window, Some(list), cx);
                page.place(window, frame, cx);
                page.applied.get().unwrap().1.physical
            });
            assert_eq!(hole, RECT { left: edge, top: edge, right: edge + 10, bottom: edge + 15 });
            host.move_to(physical_at_scale(1.25, frame));
            assert!(clip_overlay(&host, None, Some(hole)));
            // SAFETY: the fixture owns the live child and the region receiving the copy on this thread.
            unsafe {
                assert_eq!(GetWindowRgn(host.hwnd, fixture.region), COMPLEXREGION);
                assert!(PtInRegion(fixture.region, edge - 1, edge).as_bool());
                assert!(!PtInRegion(fixture.region, edge, edge).as_bool());
                assert!(!PtInRegion(fixture.region, edge + 9, edge + 14).as_bool());
                assert!(PtInRegion(fixture.region, edge + 10, edge).as_bool());
            }
        }
    }

    #[test]
    fn menu_and_notification_share_one_child_region_in_either_dismissal_order() {
        let fixture = fixture();
        let host = Host::new(fixture.parent);
        host.move_to(RECT { left: 40, top: 20, right: 240, bottom: 220 });
        let notice = RECT { left: 100, top: 120, right: 150, bottom: 180 };
        let menu = Bounds::new(point(px(30.), px(30.)), size(px(30.), px(30.)));
        // SAFETY: the fixture owns the child and the region receiving the copy on this thread.
        let check = |menu_open: bool, toast_visible: bool| unsafe {
            assert_eq!(IsWindowEnabled(host.hwnd).as_bool(), !menu_open);
            let region = GetWindowRgn(host.hwnd, fixture.region);
            if menu_open || toast_visible {
                assert_eq!(region, COMPLEXREGION);
                assert!(PtInRegion(fixture.region, 0, 0).as_bool());
                assert_eq!(PtInRegion(fixture.region, 20, 40).as_bool(), !menu_open);
                assert_eq!(PtInRegion(fixture.region, 100, 120).as_bool(), !toast_visible);
            } else {
                assert_eq!(region, RGN_ERROR, "the native region was removed");
            }
        };
        assert!(host.clip_notification(Some(notice)));
        check(false, true);
        host.clip_menus_for_hwnd(fixture.parent, 2., &[menu]);
        check(true, true);
        host.clear_menu_after_dismissal();
        check(false, true);
        assert!(host.clip_notification(None));
        check(false, false);

        host.clip_menus_for_hwnd(fixture.parent, 2., &[menu]);
        assert!(host.clip_notification(Some(notice)));
        check(true, true);
        assert!(host.clip_notification(None));
        check(true, false);
        host.clear_menu_after_dismissal();
        check(false, false);
    }

    #[test]
    fn rejected_notification_changes_preserve_the_region_used_by_the_next_menu() {
        let clip = MenuClip::default();
        let frame = RECT { right: 300, bottom: 200, ..RECT::default() };
        let menu = RECT { left: 10, top: 10, right: 100, bottom: 100 };
        let notice = RECT { left: 50, top: 60, right: 180, bottom: 190 };
        assert!(!clip.update_notification(Some(notice), |_| false));
        assert_eq!(clip.notification.get(), None);
        assert!(clip.update_notification(Some(notice), |_| true));
        assert!(!clip.update_notification(None, |holes| {
            assert!(holes.is_empty());
            false
        }));
        clip.update(true, frame, [menu].into_iter(), |_| {}, |holes| holes == [menu, notice]);
        assert!(!clip.hidden.get() && clip.blocked.get());
        assert!(!clip.update_notification(None, |holes| {
            assert_eq!(holes, [menu]);
            false
        }));
        clip.update(false, frame, std::iter::empty(), |_| {}, |holes| holes == [notice]);
        assert!(!clip.blocked.get() && !clip.hidden.get());
        assert!(clip.update_notification(None, |holes| holes.is_empty()));
        assert_eq!(clip.notification.get(), None);
    }

    #[test]
    fn rejected_notebook_regions_keep_the_accepted_shape_and_retry_with_find_and_notification() {
        let mut region = ClipRegion::default();
        let output = RECT { right: 300, bottom: 200, ..RECT::default() };
        let moved = RECT { top: 15, ..output };
        let find = RECT { left: 10, top: 10, right: 100, bottom: 100 };
        let notice = RECT { left: 50, top: 60, right: 180, bottom: 190 };
        region.request((vec![output], None));
        assert!(!region.update(None, |_, _| false));
        assert!(region.shape.is_none());
        assert!(region.update(None, |rects, holes| rects == [output] && holes.is_empty()));
        region.request((vec![moved], Some(find)));
        assert!(!region.update(Some(notice), |_, _| false));
        assert_eq!(region.shape, Some((vec![output], None)));
        assert_eq!(region.notification, None);
        assert!(region.update(Some(notice), |rects, holes| rects == [moved] && holes == [find, notice]));
        assert_eq!(region.shape, Some((vec![moved], Some(find))));
        assert!(region.pending.is_none());
        assert!(!region.update(None, |_, _| false));
        assert_eq!(region.notification, Some(notice));
        assert!(region.update(None, |rects, holes| rects == [moved] && holes == [find]));
        assert_eq!(region.notification, None);
    }

    #[test]
    fn menu_clips_and_disables_only_the_child_hwnd_until_dismissed() {
        let fixture = fixture();
        let host = Host::new(fixture.parent);
        host.move_to(RECT { left: 40, top: 20, right: 240, bottom: 220 });
        // At 2x scale this covers (20, 40)..(80, 100) in the child's physical pixels.
        let menu = Bounds::new(point(px(30.), px(30.)), size(px(30.), px(30.)));
        // SAFETY: the live child and query region belong to this thread. GetWindowRgn copies into that region.
        let region = || unsafe { GetWindowRgn(host.hwnd, fixture.region) };
        // SAFETY: this host's child lives until the fixture destroys its parent on this thread.
        let enabled = || unsafe { IsWindowEnabled(host.hwnd).as_bool() };
        assert!(enabled());
        assert_eq!(region(), RGN_ERROR, "the child starts without a custom region");

        host.clip_menus_for_hwnd(fixture.parent, 2., &[menu]);
        assert!(!enabled());
        assert_eq!(region(), COMPLEXREGION);
        // SAFETY: the fixture owns the parent and the queried region throughout these checks.
        unsafe {
            assert!(IsWindowEnabled(fixture.parent).as_bool());
            assert!(PtInRegion(fixture.region, 19, 40).as_bool());
            assert!(!PtInRegion(fixture.region, 20, 40).as_bool());
            assert!(!PtInRegion(fixture.region, 79, 99).as_bool());
            assert!(PtInRegion(fixture.region, 80, 100).as_bool());
        }

        // Dismissal can arrive from a different GPUI window after a tab move.
        host.menu_clip.pending_focus.set(Some((fixture.parent, 1)));
        host.menu_clip.menu_return.set(true);
        host.clear_menu_after_dismissal();
        assert!(host.menu_clip.pending_focus.get().is_none());
        assert!(enabled());
        assert_eq!(region(), RGN_ERROR, "dismissal removes the custom region");
    }

    #[test]
    fn a_menu_outside_the_host_window_cannot_block_input_or_cut_a_hole() {
        let clip = MenuClip::default();
        let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
        clip.update(false, frame, [frame].into_iter(), |_| panic!("unexpected input change"), |_| panic!("unexpected region change"));
    }

    #[test]
    fn a_sibling_focused_before_the_request_does_not_cancel_it() {
        let clip = MenuClip::default();
        let sibling = HWND(std::ptr::without_provenance_mut(1));
        let parent = HWND(std::ptr::without_provenance_mut(2));
        let other = HWND(std::ptr::without_provenance_mut(3));
        clip.pending_focus.set(Some((sibling, 4)));
        assert!(clip.focus_unchanged(sibling, parent, 4));
        assert!(clip.focus_unchanged(parent, parent, 4));
        assert!(!clip.focus_unchanged(other, parent, 4));
        assert!(!clip.focus_unchanged(sibling, parent, 5), "a newer GPUI request wins even before Win32 focus moves");
        assert!(!clip.focus_unchanged(parent, parent, 5));
    }

    #[test]
    fn a_delayed_sibling_focus_report_cannot_cancel_a_newer_request() {
        let fixture = fixture();
        let target = Rc::new(Host::new(fixture.parent));
        let b = Host::new(fixture.parent);
        let a = &target.menu_clip;
        for new_click in [false, true] {
            let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
            a.update(true, frame, [frame].into_iter(), |_| {}, |_| true);
            b.cancel_pending_focus_for(&target);
            for _ in 0..2 {
                a.update(false, frame, std::iter::empty(), |_| {}, |_| false);
            }
            let sibling = b.hwnd;
            a.pending_focus.set(a.blocked.get().then_some((sibling, 4)));
            assert!(!b.accepts_report(true, false, 4), "an earlier poll cannot cancel the request");
            if new_click {
                b.got_focus(4);
                assert!(b.accepts_report(true, true, 4));
                // Recovery can run before the next did-focus message.
                assert!(a.pending_focus.get().is_none());
            }
            a.update(false, frame, std::iter::empty(), |_| {}, |_| true);
            assert_eq!(a.take_pending_focus(a.focus_unchanged(sibling, HWND::default(), 4)), !new_click);
        }
    }

    #[test]
    fn a_native_click_keeps_the_keyboard_until_the_focus_poll() {
        let host = Host::default();
        host.got_focus(7);
        assert!(host.accepts_report(true, true, 7));
        assert!(!host.accepts_report(false, true, 7), "another native child has the keyboard");
        assert!(!host.accepts_report(true, true, 8), "a later GPUI request wins");
        assert!(!host.accepts_report(true, false, 8), "blurring GPUI cannot revive an earlier request");
        assert_eq!(host.got_focus.take(), Some(7));
        assert!(host.accepts_report(true, false, 7), "render already consumed GotFocus and blurred GPUI");
        assert!(!host.accepts_report(true, true, 8));
        assert!(!host.accepts_report(false, false, 7));
    }

    #[test]
    fn a_content_refresh_drops_the_menu_return_but_keeps_an_explicit_panel_focus() {
        let host = Host::default();
        let clip = &host.menu_clip;
        clip.blocked.set(true);
        // The menu's return: the refreshed document must not receive it after recovery.
        clip.pending_focus.set(Some((HWND::default(), 1)));
        clip.menu_return.set(true);
        host.document_replaced();
        clip.blocked.set(false);
        clip.restore_focus(true, || panic!("the old document's menu return reached the replacement"));

        // An explicit request to focus the panel survives.
        clip.blocked.set(true);
        clip.pending_focus.set(Some((HWND::default(), 1)));
        host.document_replaced();
        clip.blocked.set(false);
        let restored = Cell::new(false);
        clip.restore_focus(true, || restored.set(true));
        assert!(restored.get(), "the explicit panel focus is restored after recovery");
    }

    #[test]
    fn a_recovered_host_returns_focus_once_unless_focus_moved() {
        for eligible in [true, false] {
            let clip = MenuClip::default();
            let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
            clip.update(true, frame, [frame].into_iter(), |_| {}, |_| true);
            for _ in 0..2 {
                clip.update(false, frame, std::iter::empty(), |_| {}, |_| false);
            }
            clip.pending_focus.set(clip.blocked.get().then_some((HWND::default(), 1)));
            assert!(!clip.take_pending_focus(eligible));
            clip.update(false, frame, std::iter::empty(), |enabled| assert!(enabled), |_| true);
            assert!(!MenuClip::default().take_pending_focus(true));
            assert_eq!(clip.take_pending_focus(true), eligible);
            assert!(!clip.take_pending_focus(true));
        }
    }

    #[test]
    fn a_failed_menu_clear_prevents_paste_from_focusing_or_editing_the_child() {
        let keyboard = Rc::new(Cell::new(false));
        let mut page = Webview::for_focus_test("h1", Default::default(), keyboard.clone());
        // Capture posted scripts without a controller.
        page.pending = Some(Vec::new());
        let host = page.view();
        let clip = &host.menu_clip;
        let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
        clip.update(true, frame, [frame].into_iter(), |_| {}, |_| true);
        for _ in 0..2 {
            clip.update(false, frame, std::iter::empty(), |_| {}, |_| false);
        }
        clip.pending_focus.set(clip.blocked.get().then_some((HWND::default(), 1)));
        clip.menu_return.set(clip.blocked.get());
        assert!(clip.hidden.get() && clip.blocked.get());
        page.edit_from_menu("paste");
        assert!(!keyboard.get() && page.pending.as_ref().unwrap().is_empty());
        assert!(clip.pending_focus.get().is_some() && clip.menu_return.get(), "the edit leaves focus recovery alone");

        clip.update(false, frame, std::iter::empty(), |enabled| assert!(enabled), |_| true);
        assert!(clip.take_pending_focus(true));
        assert!(page.pending.as_ref().unwrap().is_empty(), "recovery must not replay the rejected edit");
        page.edit_from_menu("paste");
        assert!(keyboard.get());
        assert_eq!(page.pending.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn failed_menu_region_changes_hide_the_panel_until_recovery() {
        let clip = MenuClip::default();
        let frame = RECT { right: 100, bottom: 200, ..RECT::default() };
        let hole = RECT { right: 50, ..frame };
        let unchanged = |_| panic!("unexpected change to input");
        clip.update(true, frame, [hole].into_iter(), |enabled| assert!(!enabled), |_| false);
        assert!(clip.hidden.get());
        clip.update(true, frame, [hole].into_iter(), unchanged, |holes| holes == [hole]);
        assert!(!clip.hidden.get());
        assert!(clip.region.borrow().is_some());
        clip.update(true, frame, [hole, frame].into_iter(), unchanged, |_| false);
        assert!(clip.hidden.get());
        clip.update(true, frame, [hole].into_iter(), unchanged, |_| panic!("already installed"));
        assert!(!clip.hidden.get());
        clip.update(true, frame, [hole, frame].into_iter(), unchanged, |_| false);
        assert!(clip.retry_next_frame());
        for _ in 0..4 {
            clip.update(true, frame, [hole, frame].into_iter(), unchanged, |_| false);
        }
        assert!(!clip.retry_next_frame());
        assert!(clip.schedule_retry());
        assert!(!clip.schedule_retry());
        assert!(clip.take_retry());
        clip.update(false, frame, std::iter::empty(), unchanged, |_| false);
        assert!(clip.hidden.get() && clip.blocked.get() && clip.retry_next_frame());
        assert!(clip.region.borrow().is_some());
        for _ in 0..4 {
            clip.update(false, frame, std::iter::empty(), unchanged, |_| false);
        }
        assert!(!clip.retry_next_frame());
        assert!(clip.schedule_retry());
        assert!(!clip.schedule_retry());
        for _ in 0..3 {
            assert!(clip.take_retry());
            assert!(!clip.take_retry());
            clip.update(false, frame, std::iter::empty(), unchanged, |_| false);
            assert!(clip.schedule_retry());
            assert!(!clip.schedule_retry());
        }
        clip.update(false, frame, std::iter::empty(), |enabled| assert!(enabled), |holes| holes.is_empty());
        assert!(!clip.take_retry());
        assert!(!clip.schedule_retry());
        assert!(!clip.delayed_retry.get());
        assert!(!clip.hidden.get() && !clip.blocked.get() && !clip.retry_next_frame());
        assert!(clip.region.borrow().is_none());
    }

    #[test]
    fn menu_only_cuts_the_overlapping_part_of_each_panel() {
        let menu = RECT { left: 140, top: 90, right: 350, bottom: 160 };
        let panel = RECT { left: 300, top: 60, right: 800, bottom: 900 };
        assert_eq!(menu_cutout(panel, menu), Some(RECT { left: 0, top: 30, right: 50, bottom: 100 }));
        assert_eq!(menu_cutout(RECT { left: 350, ..panel }, menu), None);
        let submenu = RECT { left: 350, top: 125, right: 820, bottom: 950 };
        assert_eq!(menu_cutout(panel, submenu), Some(RECT { left: 50, top: 65, right: 500, bottom: 840 }));
        assert_eq!(menu_cutout(RECT { bottom: 125, ..panel }, submenu), None);
    }

    #[test]
    fn webview_scheme_has_secure_per_authority_origins() {
        let options = environment_options();
        let mut name = PWSTR::null();
        let mut secure = windows::core::BOOL::default();
        let mut authority = windows::core::BOOL::default();
        // SAFETY: the options and registration are local to this thread. The out pointers live through
        // each call and take_pwstr frees the string allocated by SchemeName.
        unsafe {
            let registrations = options.scheme_registrations();
            let [Some(scheme)] = registrations.as_slice() else { panic!("expected one webview scheme") };
            scheme.SchemeName(&mut name).unwrap();
            assert_eq!(take_pwstr(name), "vscode-webview");
            scheme.TreatAsSecure(&mut secure).unwrap();
            scheme.HasAuthorityComponent(&mut authority).unwrap();
        }
        assert!(secure.as_bool() && authority.as_bool());
    }
}
