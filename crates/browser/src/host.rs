//! The platform web view behind a browser tab. WebView2 on Windows; elsewhere
//! there is no embedded browser and creation fails.

use std::{cell::RefCell, rc::Rc};

use anyhow::Result;
use futures::channel::mpsc::UnboundedSender;
use gpui::{Bounds, Pixels, Window};

#[cfg(target_os = "windows")]
pub use crate::webview2::{EnvironmentConfig, ForwardedKeys, HostEvent, NewWindowRequest};

#[cfg(not(target_os = "windows"))]
mod stub {
    use std::collections::HashSet;
    use std::path::PathBuf;

    #[derive(Debug)]
    pub enum HostEvent {
        Ready,
        Failed(String),
        SourceChanged(String),
        TitleChanged(String),
        HistoryChanged {
            can_go_back: bool,
            can_go_forward: bool,
        },
        Loading(bool),
        NewWindow(NewWindowRequest),
        GotFocus,
        WebMessage(String),
        Favicon(Option<Vec<u8>>),
        ZoomChanged(f64),
        NavigationSucceeded,
        Navigating(String),
        ContentLoading,
        DevTools {
            name: String,
            params: String,
        },
        NavigationBlocked(String),
    }

    #[derive(Debug)]
    pub struct NewWindowRequest {
        pub url: String,
        pub user_initiated: bool,
    }

    #[derive(Default)]
    pub struct ForwardedKeys {
        pub keys: HashSet<(gpui::Modifiers, String)>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct EnvironmentConfig {
        pub user_data_dir: PathBuf,
        pub remote_debugging_port: Option<u16>,
    }
}
#[cfg(not(target_os = "windows"))]
pub use stub::{EnvironmentConfig, ForwardedKeys, HostEvent, NewWindowRequest};

pub type Callback = Box<dyn FnOnce(Result<String>)>;

/// Whose browsing data a tab uses: the person's, or the separate data of
/// the tabs agents open (no cookies or logins of the person's).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Profile {
    #[default]
    User,
    Agent,
}

/// Decides, in the web view's navigation callback, whether a page load (its
/// address, and whether WebView2 says the person started it) may go on
/// (`true`) or is cancelled and reported as [`HostEvent::NavigationBlocked`].
pub type NavigationGuard = Rc<dyn Fn(&str, bool) -> bool>;

/// What agents' tools need from a page: DevTools Protocol calls and
/// navigation. The web view implements it; tests supply a fake.
pub trait PageControl {
    fn call_devtools(&self, method: &str, params_json: &str, callback: Callback);
    #[cfg_attr(not(test), allow(dead_code, reason = "only the tests' fake page is told"))]
    fn navigate(&self, url: &str);
    /// The address of a download the page cancelled after
    /// [`Host::refuse_downloads`].
    fn refused_download(&self) -> Option<String>;
    /// Whether the page can cancel downloads (the web view's runtime has
    /// the event, and listening to it worked).
    fn refuses_downloads(&self) -> bool;
    /// The fake page's navigation never finishes.
    #[cfg(test)]
    fn stalls(&self) -> bool {
        false
    }
}

impl PageControl for Host {
    fn call_devtools(&self, method: &str, params_json: &str, callback: Callback) {
        Host::call_devtools(self, method, params_json, callback);
    }

    fn navigate(&self, url: &str) {
        Host::navigate(self, url);
    }

    fn refused_download(&self) -> Option<String> {
        Host::refused_download(self)
    }

    fn refuses_downloads(&self) -> bool {
        Host::can_refuse_downloads(self)
    }
}

/// Whether this computer can show web pages in Solo: `Err` explains why not.
pub fn runtime_available() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        crate::webview2::runtime_version().map(|_| ())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(anyhow::anyhow!(
            "Solo's browser is only available on Windows"
        ))
    }
}

pub struct Host {
    #[cfg(target_os = "windows")]
    inner: crate::webview2::WebViewHost,
}

impl Host {
    pub fn new(
        window: &Window,
        config: &EnvironmentConfig,
        profile: Profile,
        url: Option<String>,
        adopt: Option<NewWindowRequest>,
        events: UnboundedSender<HostEvent>,
        forwarded: Rc<RefCell<ForwardedKeys>>,
        guard: Option<NavigationGuard>,
    ) -> Result<Self> {
        #[cfg(target_os = "windows")]
        {
            use anyhow::Context as _;
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let handle = HasWindowHandle::window_handle(window)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                anyhow::bail!("not a Win32 window");
            };
            let parent = windows::Win32::Foundation::HWND(handle.hwnd.get() as *mut _);
            let inner =
                crate::webview2::WebViewHost::new(
                    parent, config, profile, url, adopt, events, forwarded, guard,
                )
                    .context("creating the web view")?;
            Ok(Self { inner })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (window, config, profile, url, adopt, events, forwarded, guard);
            Err(anyhow::anyhow!(
                "Solo's browser is only available on Windows"
            ))
        }
    }

    /// Moves the page over `bounds` (window coordinates), leaving out `holes`,
    /// or hides it.
    pub fn place(&self, placement: Option<(Bounds<Pixels>, Vec<Bounds<Pixels>>)>, scale: f32) {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::RECT;
            let to_rect = |bounds: &Bounds<Pixels>| RECT {
                left: (f32::from(bounds.origin.x) * scale).round() as i32,
                top: (f32::from(bounds.origin.y) * scale).round() as i32,
                right: (f32::from(bounds.origin.x + bounds.size.width) * scale).round() as i32,
                bottom: (f32::from(bounds.origin.y + bounds.size.height) * scale).round() as i32,
            };
            let placement = placement.and_then(|(bounds, holes)| {
                let rect = to_rect(&bounds);
                (rect.right > rect.left && rect.bottom > rect.top).then(|| {
                    crate::webview2::Placement {
                        rect,
                        holes: holes.iter().map(to_rect).collect(),
                    }
                })
            });
            self.inner.place(placement);
        }
        #[cfg(not(target_os = "windows"))]
        let _ = (placement, scale);
    }

    pub fn navigate(&self, url: &str) {
        #[cfg(target_os = "windows")]
        self.inner.navigate(url);
        #[cfg(not(target_os = "windows"))]
        let _ = url;
    }

    pub fn go_back(&self) {
        #[cfg(target_os = "windows")]
        self.inner.go_back();
    }

    pub fn go_forward(&self) {
        #[cfg(target_os = "windows")]
        self.inner.go_forward();
    }

    pub fn reload(&self, bypass_cache: bool) {
        #[cfg(target_os = "windows")]
        self.inner.reload(bypass_cache);
        #[cfg(not(target_os = "windows"))]
        let _ = bypass_cache;
    }

    pub fn clear_browsing_history(&self) {
        #[cfg(target_os = "windows")]
        self.inner.clear_browsing_history();
    }

    pub fn set_zoom(&self, factor: f64) {
        #[cfg(target_os = "windows")]
        self.inner.set_zoom(factor);
        #[cfg(not(target_os = "windows"))]
        let _ = factor;
    }

    pub fn open_devtools(&self) {
        #[cfg(target_os = "windows")]
        self.inner.open_devtools();
    }

    pub fn find(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.inner.find()
        }
        #[cfg(not(target_os = "windows"))]
        false
    }

    pub fn call_devtools(&self, method: &str, params_json: &str, callback: Callback) {
        #[cfg(target_os = "windows")]
        self.inner.call_devtools(method, params_json, callback);
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (method, params_json);
            callback(Err(anyhow::anyhow!("unsupported")));
        }
    }

    /// Reports the DevTools Protocol events `names` as [`HostEvent::DevTools`].
    pub fn subscribe_devtools_events(&self, names: &[&str]) {
        #[cfg(target_os = "windows")]
        self.inner.subscribe_devtools_events(names);
        #[cfg(not(target_os = "windows"))]
        let _ = names;
    }

    pub fn execute_script(&self, script: &str, callback: Callback) {
        #[cfg(target_os = "windows")]
        self.inner.execute_script(script, callback);
        #[cfg(not(target_os = "windows"))]
        {
            let _ = script;
            callback(Err(anyhow::anyhow!("unsupported")));
        }
    }

    pub fn parent_moved(&self) {
        #[cfg(target_os = "windows")]
        self.inner.parent_moved();
    }

    pub fn focus(&self) {
        #[cfg(target_os = "windows")]
        self.inner.focus();
    }

    pub fn release_focus(&self) {
        #[cfg(target_os = "windows")]
        self.inner.release_focus();
    }

    /// Cancels the downloads the page starts from now on, instead of saving them.
    pub fn refuse_downloads(&self) {
        #[cfg(target_os = "windows")]
        self.inner.refuse_downloads();
    }

    pub fn refused_download(&self) -> Option<String> {
        #[cfg(target_os = "windows")]
        {
            self.inner.refused_download()
        }
        #[cfg(not(target_os = "windows"))]
        None
    }

    /// Whether [`Self::refuse_downloads`] works for this page.
    pub fn can_refuse_downloads(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.inner.can_refuse_downloads()
        }
        #[cfg(not(target_os = "windows"))]
        false
    }
}
