//! Fenêtre Réunion (WebView2), redimensionnable.

use std::num::NonZeroIsize;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use anyhow::{Context, Result};
use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
};
use wry::{WebContext, WebView, WebViewBuilder};

use super::{PageCmd, PageMsg, HEIGHT, HTML, WIDTH};
use crate::platform::{self, AppWindow};

struct Parent(isize);

impl HasWindowHandle for Parent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = NonZeroIsize::new(self.0).ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(hwnd));
        // SAFETY : la fenêtre vit aussi longtemps que `MeetingWindow`.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

pub struct MeetingWindow {
    // Ordre de destruction : la WebView avant sa fenêtre.
    webview: WebView,
    window: AppWindow,
    _context: WebContext,
}

impl MeetingWindow {
    /// Ouvre la fenêtre ; chaque ordre de la page part sur `commands`, puis
    /// la boucle principale est réveillée.
    pub fn open(data_dir: PathBuf, commands: Sender<PageCmd>, main_thread: u32) -> Result<Self> {
        let scale = platform::system_scale();
        let window = AppWindow::new_meeting(
            (WIDTH as f32 * scale).round() as i32,
            (HEIGHT as f32 * scale).round() as i32,
        )?;
        let mut context = WebContext::new(Some(data_dir));
        let webview = WebViewBuilder::new_with_web_context(&mut context)
            .with_html(HTML)
            .with_background_color((0x1B, 0x1B, 0x21, 0xFF))
            .with_devtools(cfg!(debug_assertions))
            .with_navigation_handler(|url| !url.starts_with("http"))
            .with_ipc_handler(move |request| match PageCmd::parse(request.body()) {
                Some(command) => {
                    let _ = commands.send(command);
                    platform::post_wake(main_thread);
                }
                None => log::warn!("message de la page Réunion ignoré : {}", request.body()),
            })
            .build(&Parent(window.raw()))
            .context(
                "impossible d'afficher la fenêtre Réunion : le composant Microsoft Edge \
                 WebView2 est-il installé ?",
            )?;
        window.show();
        let _ = webview.focus();
        Ok(Self {
            webview,
            window,
            _context: context,
        })
    }

    pub fn send(&self, message: &PageMsg) {
        if let Err(e) = self.webview.evaluate_script(&message.to_script()) {
            log::warn!("envoi à la page Réunion impossible : {e}");
        }
    }

    pub fn show(&self) {
        self.window.show();
        let _ = self.webview.focus();
    }
}
