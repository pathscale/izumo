//! Tauri integration for a single native Blitz application window.
//!
//! Tauri owns command dispatch, plugins and application events. The shared
//! Izumo runtime owns document polling, rendering and the control protocol.

mod ipc;
mod webview;
mod window;
mod window_builder;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{ThreadId, current};

use blitz_shell::BlitzShellProxy;
use tauri_runtime::dpi::PhysicalPosition;
use tauri_runtime::monitor::Monitor;
use tauri_runtime::webview::{DetachedWebview, PendingWebview};
use tauri_runtime::window::{
    DetachedWindow, DetachedWindowWebview, PendingWindow, RawWindow, WindowEvent, WindowId,
};
use tauri_runtime::{
    DeviceEventFilter, Error, EventLoopProxy, ExitRequestedEventAction, RunEvent, Runtime,
    RuntimeHandle, RuntimeInitArgs, UserEvent,
};
use tauri_utils::Theme;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent as WinitWindowEvent;
use winit::event_loop::ActiveEventLoop;
#[cfg(target_os = "macos")]
use winit::platform::macos::{ApplicationHandlerExtMacOS, EventLoopBuilderExtMacOS};
#[cfg(windows)]
use winit::platform::windows::EventLoopBuilderExtWindows;

use self::webview::{BlitzWebviewDispatcher, prepare_pending_webview};
use self::window::{BlitzWindowDispatcher, NativeWindowState};
use super::{RuntimeApplication, create_document, new_runtime, runtime_trace};
use crate::WindowSpec;

thread_local! {
    static CURRENT_RUNTIME: RefCell<Weak<RefCell<RuntimeApplication>>> =
        const { RefCell::new(Weak::new()) };
}

struct CurrentRuntimeGuard(Weak<RefCell<RuntimeApplication>>);

impl Drop for CurrentRuntimeGuard {
    fn drop(&mut self) {
        CURRENT_RUNTIME.with(|current| {
            current.replace(std::mem::take(&mut self.0));
        });
    }
}

struct TauriApplication<T: UserEvent> {
    inner: Rc<RefCell<RuntimeApplication>>,
    receiver: Receiver<RuntimeMessage<T>>,
    context: BlitzRuntimeContext<T>,
    callback: Option<Box<dyn FnMut(RunEvent<T>)>>,
    ready: bool,
    exited: bool,
}

impl<T: UserEvent> TauriApplication<T> {
    fn emit(&mut self, event: RunEvent<T>) {
        if let Some(callback) = &mut self.callback {
            let previous =
                CURRENT_RUNTIME.with(|current| current.replace(Rc::downgrade(&self.inner)));
            let _guard = CurrentRuntimeGuard(previous);
            callback(event);
        }
    }

    fn finish_exit(&mut self, event_loop: &dyn ActiveEventLoop) {
        if event_loop.exiting() && !self.exited {
            self.exited = true;
            self.emit(RunEvent::Exit);
        }
    }

    fn request_exit(&mut self, event_loop: &dyn ActiveEventLoop, code: Option<i32>) {
        let (tx, rx) = channel();
        self.emit(RunEvent::ExitRequested { code, tx });
        if !matches!(rx.try_recv(), Ok(ExitRequestedEventAction::Prevent)) {
            self.context
                .exit_code
                .store(code.unwrap_or_default(), Ordering::Relaxed);
            event_loop.exit();
            self.finish_exit(event_loop);
        }
    }

    fn notify_window(&mut self, window: &NativeWindowState, event: WindowEvent) {
        let handlers = window
            .event_handlers
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for handler in handlers {
            handler.lock().unwrap()(&event);
        }
        self.emit(RunEvent::WindowEvent {
            label: window.label.clone(),
            event,
        });
    }

    fn close_window(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window: &NativeWindowState,
        force: bool,
    ) {
        if !force {
            let (signal_tx, rx) = channel();
            self.notify_window(window, WindowEvent::CloseRequested { signal_tx });
            if rx.try_iter().any(|prevent| prevent) {
                return;
            }
        }
        self.request_exit(event_loop, None);
    }

    fn drain(&mut self, event_loop: &dyn ActiveEventLoop) {
        while !event_loop.exiting() {
            let Ok(message) = self.receiver.try_recv() else {
                break;
            };
            match message {
                RuntimeMessage::Task(task) => task(),
                RuntimeMessage::UserEvent(event) => self.emit(RunEvent::UserEvent(event)),
                RuntimeMessage::RequestExit(code) => self.request_exit(event_loop, Some(code)),
                RuntimeMessage::CloseWindow { id, force } => {
                    let window = self.context.windows.lock().unwrap().get(&id).cloned();
                    if let Some(window) = window {
                        self.close_window(event_loop, &window, force);
                    }
                }
            }
        }
    }
}

impl<T: UserEvent> Drop for TauriApplication<T> {
    fn drop(&mut self) {
        for window in self.context.windows.lock().unwrap().values() {
            let _ = window.native.lock().unwrap().take();
        }
    }
}

impl<T: UserEvent> ApplicationHandler for TauriApplication<T> {
    #[cfg(target_os = "macos")]
    fn macos_handler(&mut self) -> Option<&mut dyn ApplicationHandlerExtMacOS> {
        Some(self)
    }

    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        if !self.ready {
            self.ready = true;
            self.emit(RunEvent::Ready);
        }
        self.inner.borrow_mut().can_create_surfaces(event_loop);
        self.finish_exit(event_loop);
    }

    fn destroy_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.inner.borrow_mut().destroy_surfaces(event_loop);
    }

    fn resumed(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.inner.borrow_mut().resumed(event_loop);
        self.emit(RunEvent::Resumed);
    }

    fn suspended(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.inner.borrow_mut().suspended(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: winit::window::WindowId,
        event: WinitWindowEvent,
    ) {
        let window = self
            .context
            .windows
            .lock()
            .unwrap()
            .values()
            .find(|window| {
                window
                    .native
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|native| native.id() == window_id)
            })
            .cloned();
        if let Some(window) = &window {
            let translated = match &event {
                WinitWindowEvent::CloseRequested => {
                    self.close_window(event_loop, window, false);
                    return;
                }
                WinitWindowEvent::SurfaceResized(size) => Some(WindowEvent::Resized(*size)),
                WinitWindowEvent::Moved(position) => Some(WindowEvent::Moved(*position)),
                WinitWindowEvent::Focused(focused) => Some(WindowEvent::Focused(*focused)),
                WinitWindowEvent::Destroyed => Some(WindowEvent::Destroyed),
                _ => None,
            };
            if let Some(translated) = translated {
                self.notify_window(window, translated);
            }
        }
        self.inner
            .borrow_mut()
            .window_event(event_loop, window_id, event);
        self.finish_exit(event_loop);
    }

    fn proxy_wake_up(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.drain(event_loop);
        if !event_loop.exiting() {
            self.inner.borrow_mut().proxy_wake_up(event_loop);
        }
        self.finish_exit(event_loop);
    }

    fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
        self.drain(event_loop);
        if !event_loop.exiting() {
            self.inner.borrow_mut().about_to_wait(event_loop);
        }
        self.finish_exit(event_loop);
        if !event_loop.exiting() {
            self.emit(RunEvent::MainEventsCleared);
        }
    }
}

#[cfg(target_os = "macos")]
impl<T: UserEvent> ApplicationHandlerExtMacOS for TauriApplication<T> {
    fn standard_key_binding(
        &mut self,
        event_loop: &dyn ActiveEventLoop,
        window_id: winit::window::WindowId,
        action: &str,
    ) {
        self.inner
            .borrow_mut()
            .standard_key_binding(event_loop, window_id, action);
    }
}

fn register_window<T: UserEvent, F: Fn(RawWindow) + Send + 'static>(
    context: &BlitzRuntimeContext<T>,
    application: &mut RuntimeApplication,
    pending: PendingWindow<T, BlitzRuntime<T>>,
    after_window_creation: Option<F>,
) -> tauri_runtime::Result<DetachedWindow<T, BlitzRuntime<T>>> {
    let id = context.next_window_id();
    let label = pending.label;
    let config = pending.window_builder.config;
    let pending = pending.webview.ok_or(Error::CreateWindow)?;
    let document = create_document(&pending.url).map_err(Error::CreateWebview)?;
    let prepared = prepare_pending_webview(pending, document)?;
    let use_https_scheme = prepared.pending.webview_attributes.use_https_scheme;
    let spec = WindowSpec {
        label: label.clone(),
        url: prepared.pending.url.clone(),
        title: config.title.clone(),
        width: config.width,
        height: config.height,
        min_width: config.min_width,
        min_height: config.min_height,
        max_width: config.max_width,
        max_height: config.max_height,
        x: config.x,
        y: config.y,
        resizable: config.resizable,
        maximizable: config.maximizable,
        minimizable: config.minimizable,
        closable: config.closable,
        fullscreen: config.fullscreen,
        focus: config.focus,
        focusable: config.focusable,
        maximized: config.maximized,
        visible: config.visible,
        transparent: config.transparent,
        decorations: config.decorations,
        always_on_bottom: config.always_on_bottom,
        always_on_top: config.always_on_top,
        content_protected: config.content_protected,
        background_color: config
            .background_color
            .as_ref()
            .map(|color| [color.0, color.1, color.2, color.3]),
        theme: config.theme.as_ref().map(|theme| match theme {
            Theme::Dark => crate::Theme::Dark,
            _ => crate::Theme::Light,
        }),
        title_bar_style: match &config.title_bar_style {
            tauri_utils::TitleBarStyle::Transparent => crate::TitleBarStyle::Transparent,
            tauri_utils::TitleBarStyle::Overlay => crate::TitleBarStyle::Overlay,
            _ => crate::TitleBarStyle::Visible,
        },
        hidden_title: config.hidden_title,
        ..Default::default()
    };
    let state = Arc::new(NativeWindowState {
        label: label.clone(),
        config: Mutex::new(config),
        native: Mutex::new(None),
        pending_position: Mutex::new(None),
        event_handlers: Mutex::new(HashMap::new()),
    });
    let state_for_creation = Arc::clone(&state);
    application
        .mount_window(spec, prepared.document, move |native| {
            let mut native_slot = state_for_creation.native.lock().unwrap();
            let visible = state_for_creation.config.lock().unwrap().visible;
            native.set_visible(visible);
            if let Some(position) = state_for_creation.pending_position.lock().unwrap().take() {
                native.set_outer_position(position);
            }
            *native_slot = Some(Arc::clone(&native));
            drop(native_slot);
            if let Some(callback) = after_window_creation {
                #[cfg(windows)]
                {
                    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                    let hwnd = native
                        .window_handle()
                        .ok()
                        .and_then(|handle| match handle.as_raw() {
                            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                            _ => None,
                        })
                        .unwrap_or(0);
                    callback(RawWindow {
                        hwnd,
                        _marker: &PhantomData,
                    });
                }
                #[cfg(target_os = "macos")]
                callback(RawWindow {
                    _marker: &PhantomData,
                });
                #[cfg(not(any(target_os = "macos", windows)))]
                let _ = (callback, &native);
            }
        })
        .map_err(Error::CreateWebview)?;
    context
        .windows
        .lock()
        .unwrap()
        .insert(id, Arc::clone(&state));

    Ok(DetachedWindow {
        id,
        label,
        dispatcher: BlitzWindowDispatcher {
            id,
            context: context.clone(),
            state,
        },
        webview: Some(DetachedWindowWebview {
            webview: prepared.detached,
            use_https_scheme,
        }),
    })
}

/// Create a Tauri builder using the shared native Blitz runtime.
pub fn builder() -> tauri::Builder<BlitzRuntime> {
    tauri::Builder::new().enable_macos_default_menu(false)
}

type Task = Box<dyn FnOnce() + Send + 'static>;

enum RuntimeMessage<T: UserEvent> {
    Task(Task),
    UserEvent(T),
    RequestExit(i32),
    CloseWindow { id: WindowId, force: bool },
}

pub(crate) struct BlitzRuntimeContext<T: UserEvent> {
    sender: Sender<RuntimeMessage<T>>,
    proxy: BlitzShellProxy,
    next_window_id: Arc<AtomicU32>,
    next_window_event_id: Arc<AtomicU32>,
    windows: Arc<Mutex<HashMap<WindowId, Arc<NativeWindowState>>>>,
    main_thread_id: ThreadId,
    exit_code: Arc<AtomicI32>,
}

impl<T: UserEvent> Clone for BlitzRuntimeContext<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            proxy: self.proxy.clone(),
            next_window_id: Arc::clone(&self.next_window_id),
            next_window_event_id: Arc::clone(&self.next_window_event_id),
            windows: Arc::clone(&self.windows),
            main_thread_id: self.main_thread_id,
            exit_code: Arc::clone(&self.exit_code),
        }
    }
}

impl<T: UserEvent> fmt::Debug for BlitzRuntimeContext<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BlitzRuntimeContext")
            .field("window_count", &self.windows.lock().unwrap().len())
            .finish()
    }
}

impl<T: UserEvent> BlitzRuntimeContext<T> {
    pub(crate) fn next_window_event_id(&self) -> tauri_runtime::WindowEventId {
        self.next_window_event_id.fetch_add(1, Ordering::Relaxed)
    }

    fn next_window_id(&self) -> WindowId {
        self.next_window_id.fetch_add(1, Ordering::Relaxed).into()
    }

    fn send(&self, message: RuntimeMessage<T>) -> tauri_runtime::Result<()> {
        self.sender
            .send(message)
            .map_err(|_| Error::FailedToSendMessage)?;
        self.proxy.wake_up();
        Ok(())
    }

    /// Queued tasks only run when the event loop next drains them, so a caller
    /// already on the main thread that waits for its task would wait forever:
    /// the drain is that thread's own job. Tauri does exactly that. Menu
    /// construction posts the work here and blocks on the reply, and `setup`
    /// runs on the main thread inside `can_create_surfaces`, so queuing there
    /// hangs the app before the first window. Running inline is what
    /// tauri-runtime-wry does, for the same reason.
    pub(crate) fn run_on_main_thread(
        &self,
        task: impl FnOnce() + Send + 'static,
    ) -> tauri_runtime::Result<()> {
        if current().id() == self.main_thread_id {
            task();
            return Ok(());
        }
        self.send(RuntimeMessage::Task(Box::new(task)))
    }

    fn close_window(&self, id: WindowId, force: bool) -> tauri_runtime::Result<()> {
        self.send(RuntimeMessage::CloseWindow { id, force })
    }

    pub(crate) fn create_window<F: Fn(RawWindow) + Send + 'static>(
        &self,
        pending: PendingWindow<T, BlitzRuntime<T>>,
        after_window_creation: Option<F>,
    ) -> tauri_runtime::Result<DetachedWindow<T, BlitzRuntime<T>>> {
        if current().id() != self.main_thread_id {
            return Err(Error::FailedToSendMessage);
        }
        CURRENT_RUNTIME.with(|current| {
            let application = current.borrow().upgrade().ok_or(Error::EventLoopClosed)?;
            let mut application = application
                .try_borrow_mut()
                .map_err(|_| Error::FailedToSendMessage)?;
            register_window(self, &mut application, pending, after_window_creation)
        })
    }

    pub(crate) fn create_webview(
        &self,
        _window_id: WindowId,
        _pending: PendingWebview<T, BlitzRuntime<T>>,
    ) -> tauri_runtime::Result<DetachedWebview<T, BlitzRuntime<T>>> {
        Err(Error::CreateWindow)
    }
}

#[derive(Debug, Clone)]
pub struct BlitzEventLoopProxy<T: UserEvent> {
    context: BlitzRuntimeContext<T>,
}

impl<T: UserEvent> EventLoopProxy<T> for BlitzEventLoopProxy<T> {
    fn send_event(&self, event: T) -> tauri_runtime::Result<()> {
        self.context.send(RuntimeMessage::UserEvent(event))
    }
}

#[derive(Debug, Clone)]
pub struct BlitzRuntimeHandle<T: UserEvent> {
    context: BlitzRuntimeContext<T>,
}

impl<T: UserEvent> RuntimeHandle<T> for BlitzRuntimeHandle<T> {
    type Runtime = BlitzRuntime<T>;

    fn create_proxy(&self) -> BlitzEventLoopProxy<T> {
        BlitzEventLoopProxy {
            context: self.context.clone(),
        }
    }

    #[cfg(target_os = "macos")]
    fn set_activation_policy(
        &self,
        activation_policy: tauri_runtime::ActivationPolicy,
    ) -> tauri_runtime::Result<()> {
        self.context
            .run_on_main_thread(move || set_activation_policy(activation_policy))
    }

    #[cfg(target_os = "macos")]
    fn set_dock_visibility(&self, _visible: bool) -> tauri_runtime::Result<()> {
        Ok(())
    }

    fn request_exit(&self, code: i32) -> tauri_runtime::Result<()> {
        runtime_trace("runtime exit requested");
        let result = self.context.send(RuntimeMessage::RequestExit(code));
        runtime_trace("runtime exit request enqueued");
        result
    }

    fn create_window<F: Fn(RawWindow) + Send + 'static>(
        &self,
        pending: PendingWindow<T, Self::Runtime>,
        after_window_creation: Option<F>,
    ) -> tauri_runtime::Result<DetachedWindow<T, Self::Runtime>> {
        self.context.create_window(pending, after_window_creation)
    }

    fn create_webview(
        &self,
        window_id: WindowId,
        pending: PendingWebview<T, Self::Runtime>,
    ) -> tauri_runtime::Result<DetachedWebview<T, Self::Runtime>> {
        self.context.create_webview(window_id, pending)
    }

    fn run_on_main_thread<F: FnOnce() + Send + 'static>(
        &self,
        task: F,
    ) -> tauri_runtime::Result<()> {
        self.context.run_on_main_thread(task)
    }

    fn display_handle(
        &self,
    ) -> std::result::Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError>
    {
        Err(raw_window_handle::HandleError::NotSupported)
    }

    fn primary_monitor(&self) -> tauri_runtime::Result<Option<Monitor>> {
        Ok(None)
    }

    fn monitor_from_point(&self, _x: f64, _y: f64) -> tauri_runtime::Result<Option<Monitor>> {
        Ok(None)
    }

    fn available_monitors(&self) -> tauri_runtime::Result<Vec<Monitor>> {
        Ok(Vec::new())
    }

    fn cursor_position(&self) -> tauri_runtime::Result<PhysicalPosition<f64>> {
        Err(Error::FailedToGetCursorPosition)
    }

    fn set_theme(&self, _theme: Option<Theme>) {}

    #[cfg(target_os = "macos")]
    fn show(&self) -> tauri_runtime::Result<()> {
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn hide(&self) -> tauri_runtime::Result<()> {
        Ok(())
    }

    fn set_device_event_filter(&self, _filter: DeviceEventFilter) {}

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn fetch_data_store_identifiers<F: FnOnce(Vec<[u8; 16]>) + Send + 'static>(
        &self,
        callback: F,
    ) -> tauri_runtime::Result<()> {
        callback(Vec::new());
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn remove_data_store<F: FnOnce(tauri_runtime::Result<()>) + Send + 'static>(
        &self,
        _uuid: [u8; 16],
        callback: F,
    ) -> tauri_runtime::Result<()> {
        callback(Ok(()));
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "ios", windows))]
    fn fetch_profile_identifiers<F: FnOnce(Vec<[u8; 16]>) + Send + 'static>(
        &self,
        _data_directories: Vec<std::path::PathBuf>,
        callback: F,
    ) -> tauri_runtime::Result<()> {
        callback(Vec::new());
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "ios", windows))]
    fn remove_profile<F: FnOnce(tauri_runtime::Result<()>) + Send + 'static>(
        &self,
        _data_directories: Vec<std::path::PathBuf>,
        _profile_identifier: [u8; 16],
        callback: F,
    ) -> tauri_runtime::Result<()> {
        callback(Ok(()));
        Ok(())
    }
}

pub struct BlitzRuntime<T: UserEvent = tauri::EventLoopMessage> {
    event_loop: winit::event_loop::EventLoop,
    application: RefCell<Option<TauriApplication<T>>>,
    context: BlitzRuntimeContext<T>,
}

impl<T: UserEvent> fmt::Debug for BlitzRuntime<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BlitzRuntime")
            .field("context", &self.context)
            .finish()
    }
}

impl<T: UserEvent> BlitzRuntime<T> {
    fn new_with_any_thread(_args: RuntimeInitArgs, any_thread: bool) -> tauri_runtime::Result<Self> {
        let (event_loop, proxy, inner) = new_runtime(|| {
            #[cfg_attr(not(any(target_os = "macos", windows)), allow(unused_mut))]
            let mut builder = winit::event_loop::EventLoop::builder();
            #[cfg(target_os = "macos")]
            {
                let _ = any_thread;
                builder.with_default_menu(false);
                let offscreen = std::env::args_os().any(|arg| arg == "--offscreen");
                builder.with_activate_ignoring_other_apps(!offscreen);
            }
            #[cfg(windows)]
            if any_thread {
                EventLoopBuilderExtWindows::with_any_thread(&mut builder, true);
            }
            let event_loop = builder.build()?;
            event_loop.set_control_flow(winit::event_loop::ControlFlow::Wait);
            Ok(event_loop)
        })
        .map_err(Error::CreateWebview)?;
        #[cfg(feature = "agent-control")]
        if std::env::args_os().any(|arg| arg == "--blitz-control") {
            super::set_agent_control_enabled(true)
                .map_err(|error| Error::CreateWebview(Box::new(error)))?;
        }
        let (sender, receiver) = channel();
        let context = BlitzRuntimeContext {
            sender,
            proxy,
            next_window_id: Arc::new(AtomicU32::new(1)),
            next_window_event_id: Arc::new(AtomicU32::new(1)),
            windows: Arc::new(Mutex::new(HashMap::new())),
            main_thread_id: current().id(),
            exit_code: Arc::new(AtomicI32::new(0)),
        };
        let application = TauriApplication {
            inner: Rc::new(RefCell::new(inner)),
            receiver,
            context: context.clone(),
            callback: None,
            ready: false,
            exited: false,
        };
        Ok(Self {
            event_loop,
            application: RefCell::new(Some(application)),
            context,
        })
    }
}

impl<T: UserEvent> Runtime<T> for BlitzRuntime<T> {
    type WindowDispatcher = BlitzWindowDispatcher<T>;
    type WebviewDispatcher = BlitzWebviewDispatcher<T, Self>;
    type Handle = BlitzRuntimeHandle<T>;
    type EventLoopProxy = BlitzEventLoopProxy<T>;

    fn new(args: RuntimeInitArgs) -> tauri_runtime::Result<Self> {
        Self::new_with_any_thread(args, false)
    }

    #[cfg(any(
        windows,
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    fn new_any_thread(args: RuntimeInitArgs) -> tauri_runtime::Result<Self> {
        Self::new_with_any_thread(args, true)
    }

    fn create_proxy(&self) -> Self::EventLoopProxy {
        BlitzEventLoopProxy {
            context: self.context.clone(),
        }
    }

    fn handle(&self) -> Self::Handle {
        BlitzRuntimeHandle {
            context: self.context.clone(),
        }
    }

    fn create_window<F: Fn(RawWindow) + Send + 'static>(
        &self,
        pending: PendingWindow<T, Self>,
        after_window_creation: Option<F>,
    ) -> tauri_runtime::Result<DetachedWindow<T, Self>> {
        let mut application = self.application.borrow_mut();
        let application = application.as_mut().ok_or(Error::EventLoopClosed)?;
        register_window(
            &self.context,
            &mut application.inner.borrow_mut(),
            pending,
            after_window_creation,
        )
    }

    fn create_webview(
        &self,
        _window_id: WindowId,
        _pending: PendingWebview<T, Self>,
    ) -> tauri_runtime::Result<DetachedWebview<T, Self>> {
        Err(Error::CreateWindow)
    }

    fn primary_monitor(&self) -> Option<Monitor> {
        None
    }

    fn monitor_from_point(&self, _x: f64, _y: f64) -> Option<Monitor> {
        None
    }

    fn available_monitors(&self) -> Vec<Monitor> {
        Vec::new()
    }

    fn cursor_position(&self) -> tauri_runtime::Result<PhysicalPosition<f64>> {
        Err(Error::FailedToGetCursorPosition)
    }

    fn set_theme(&self, _theme: Option<Theme>) {}

    #[cfg(target_os = "macos")]
    fn set_activation_policy(&mut self, activation_policy: tauri_runtime::ActivationPolicy) {
        set_activation_policy(activation_policy);
    }

    #[cfg(target_os = "macos")]
    fn set_activate_ignoring_other_apps(&mut self, _ignore: bool) {}

    #[cfg(target_os = "macos")]
    fn set_dock_visibility(&mut self, _visible: bool) {}

    #[cfg(target_os = "macos")]
    fn show(&self) {}

    #[cfg(target_os = "macos")]
    fn hide(&self) {}

    fn set_device_event_filter(&mut self, _filter: DeviceEventFilter) {}

    #[cfg(any(
        target_os = "macos",
        windows,
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    fn run_iteration<F: FnMut(RunEvent<T>) + 'static>(&mut self, callback: F) {
        if let Some(application) = self.application.get_mut() {
            application.callback = Some(Box::new(callback));
            if let Some(pump) = self.event_loop.pump_events_ext() {
                let _ = pump.pump_app_events(Some(std::time::Duration::ZERO), application);
            }
        }
    }

    fn run_return<F: FnMut(RunEvent<T>) + 'static>(self, callback: F) -> i32 {
        let exit_code = Arc::clone(&self.context.exit_code);
        self.run(callback);
        exit_code.load(Ordering::Relaxed)
    }

    fn run<F: FnMut(RunEvent<T>) + 'static>(self, callback: F) {
        runtime_trace("BlitzRuntime::run entered");
        let mut application = self
            .application
            .into_inner()
            .expect("Blitz runtime application already consumed");
        application.callback = Some(Box::new(callback));
        runtime_trace("native event loop run_app started");
        if let Err(error) = self.event_loop.run_app(Box::new(application)) {
            eprintln!("izumo: event loop failed: {error}");
        }
        runtime_trace("native event loop run_app returned");
    }
}

#[cfg(target_os = "macos")]
fn set_activation_policy(policy: tauri_runtime::ActivationPolicy) {
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use tauri_runtime::ActivationPolicy;

    let policy = match policy {
        ActivationPolicy::Regular => NSApplicationActivationPolicy::Regular,
        ActivationPolicy::Accessory => NSApplicationActivationPolicy::Accessory,
        ActivationPolicy::Prohibited => NSApplicationActivationPolicy::Prohibited,
        _ => return,
    };
    if let Some(main_thread) = objc2::MainThreadMarker::new() {
        NSApplication::sharedApplication(main_thread).setActivationPolicy(policy);
    }
}
