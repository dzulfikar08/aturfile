//! Remote folders: the Connect to Server sheet, connecting to saved servers
//! from the sidebar, disconnecting, and keeping folders on a share current.
//!
//! macOS mounts the share (af_mac::network), so once connected a server is
//! just another volume under `/Volumes`: every view, preview and file
//! operation works on it unchanged. FSEvents doesn't report changes made on
//! the server itself, so folders on a share are re-listed every few seconds.

use std::path::{Path, PathBuf};
use std::time::Duration;

use af_mac::network::{self, Server};
use af_ui::components::section_label;
use af_ui::metrics::*;
use af_ui::tokens;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{Select, Workspace, sheet::Sheet};
use crate::tab::Page;

/// How long the sheet looks for Macs on the network.
const SCAN: Duration = Duration::from_secs(3);
/// How often folders on a share are re-listed.
const REMOTE_REFRESH: Duration = Duration::from_secs(5);

/// The Connect to Server sheet.
pub(crate) struct Connect {
    input: Entity<InputState>,
    found: Vec<Server>,
    scanning: bool,
    /// The server being connected to.
    busy: Option<String>,
    error: Option<SharedString>,
    _scan: Option<Task<()>>,
    _subscription: Subscription,
}

impl Workspace {
    /// Open the Connect to Server sheet and look for Macs on the network.
    pub(crate) fn open_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connect.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("mac-mini.local, 100.64.0.2 or smb://host/share")
            });
            let subscription = cx.subscribe_in(&input, window, Self::on_connect_input);
            self.connect = Some(Connect {
                input,
                found: Vec::new(),
                scanning: false,
                busy: None,
                error: None,
                _scan: None,
                _subscription: subscription,
            });
        }
        let Some(c) = self.connect.as_mut() else {
            return;
        };
        c.error = None;
        c.scanning = true;
        c._scan = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async { network::discover(SCAN) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                if let Some(c) = ws.connect.as_mut() {
                    c.found = found;
                    c.scanning = false;
                    cx.notify();
                }
            });
        }));
        c.input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        self.open_sheet(Sheet::Connect, cx);
    }

    fn on_connect_input(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::PressEnter { .. } = event {
            let typed = input.read(cx).value().to_string();
            self.submit_connect(typed, cx);
        }
    }

    fn submit_connect(&mut self, typed: String, cx: &mut Context<Self>) {
        match network::parse_address(&typed) {
            Ok(url) => self.connect_to(url, cx),
            Err(e) => {
                if let Some(c) = self.connect.as_mut() {
                    c.error = Some(e.into());
                    cx.notify();
                }
            }
        }
    }

    fn connect_open(&self) -> bool {
        self.sheet == Some(Sheet::Connect)
    }

    /// Connect to `url` (an `smb://` URL) and show it: from the sheet, the
    /// sidebar or the palette. An already mounted share is just opened.
    pub(crate) fn connect_to(&mut self, url: String, cx: &mut Context<Self>) {
        if let Some(path) = self.mounted_path(&url) {
            self.finish_connect(&url, vec![path], cx);
            return;
        }
        let label = network::server_label(&url);
        if self.connect_open()
            && let Some(c) = self.connect.as_mut()
        {
            if c.busy.is_some() {
                return;
            }
            c.busy = Some(url.clone());
            c.error = None;
        } else {
            self.notice = Some(format!("Connecting to {label}\u{2026}").into());
        }
        cx.notify();
        let mount_url = url.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { network::mount(&mount_url) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                if let Some(c) = ws.connect.as_mut() {
                    c.busy = None;
                }
                match result {
                    Ok(paths) => ws.finish_connect(&url, paths, cx),
                    Err(e) if network::is_cancelled(&e) => {
                        ws.notice = None;
                    }
                    Err(e) => {
                        let msg = format!("Couldn't connect to {label}: {e}");
                        match ws.connect.as_mut() {
                            Some(c) if ws.sheet == Some(Sheet::Connect) => {
                                c.error = Some(msg.into())
                            }
                            _ => ws.notice = Some(msg.into()),
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_connect(&mut self, url: &str, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.settings.remember_server(url);
        self.save_settings();
        // A share granted before (App Store builds) is reachable again.
        self.grants.reload();
        if self.connect_open() {
            self.close_sheet(cx);
        }
        self.refresh_volumes(cx);
        if let Some(first) = paths.into_iter().next() {
            let name = crate::tab::folder_name(&first);
            self.go(first, None, cx);
            self.set_notice(format!("Connected to {name}"), cx);
        }
    }

    /// Where `url` is mounted already, if it is.
    fn mounted_path(&self, url: &str) -> Option<PathBuf> {
        self.volumes
            .iter()
            .find(|v| {
                v.remote
                    .as_deref()
                    .is_some_and(|r| network::same_server(url, r))
            })
            .map(|v| v.path.clone())
    }

    /// The mounted share holding `path`, if it is on one.
    pub(crate) fn share_of(&self, path: &Path) -> Option<&af_mac::Volume> {
        self.volumes
            .iter()
            .find(|v| v.remote.is_some() && path.starts_with(&v.path))
    }

    /// Saved servers with nothing mounted right now (the mounted ones are
    /// in Locations).
    pub(crate) fn offline_servers(&self) -> Vec<String> {
        self.settings
            .servers
            .iter()
            .filter(|s| self.mounted_path(s).is_none())
            .cloned()
            .collect()
    }

    pub(crate) fn forget_server(&mut self, url: &str, cx: &mut Context<Self>) {
        self.settings.forget_server(url);
        self.save_settings();
        cx.notify();
    }

    /// Disconnect the share mounted at `path`. Tabs showing it go Home.
    pub(crate) fn disconnect(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let name = crate::tab::folder_name(&path);
        let home = af_clean::paths::home();
        // Leave the share first so nothing on it is open while it unmounts.
        for ix in 0..self.tabs.len() {
            if self.tabs[ix].cwd.starts_with(&path) {
                self.tabs[ix].back.clear();
                self.tabs[ix].forward.clear();
                self.load(ix, home.clone(), Select::Nothing, cx);
            }
        }
        self.invalidate_preview();
        cx.spawn(async move |this, cx| {
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { network::unmount(&target) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                match result {
                    Ok(()) => ws.set_notice(format!("Disconnected {name}"), cx),
                    Err(e) => ws.set_notice(format!("Couldn't disconnect {name}: {e}"), cx),
                }
                ws.refresh_volumes(cx);
            });
        })
        .detach();
    }

    /// Disconnect the share the current folder is on (palette).
    pub(crate) fn disconnect_current(&mut self, cx: &mut Context<Self>) {
        let cwd = self.tab().cwd.clone();
        match self.share_of(&cwd).map(|v| v.path.clone()) {
            Some(path) => self.disconnect(path, cx),
            None => self.set_notice("This folder isn't on a server", cx),
        }
    }

    /// Re-list folders on shares every few seconds: the server's own
    /// changes never reach FSEvents.
    pub(crate) fn poll_remote_folders(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REMOTE_REFRESH).await;
                let alive = this.update(cx, |ws, cx| {
                    if ws.ops.renaming.is_some() {
                        return;
                    }
                    for ix in 0..ws.tabs.len() {
                        let tab = &ws.tabs[ix];
                        if tab.page != Page::Files || !tab.loaded || ws.share_of(&tab.cwd).is_none()
                        {
                            continue;
                        }
                        let keep = Select::Refresh(
                            tab.selected_paths(),
                            tab.current().map(|e| e.path.clone()),
                        );
                        let dir = tab.cwd.clone();
                        ws.load(ix, dir, keep, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
    }

    // ---- the sheet ----------------------------------------------------------

    pub(super) fn connect_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = tokens(cx);
        let recent = self.settings.servers.clone();
        let Some(c) = self.connect.as_ref() else {
            return div().into_any_element();
        };
        let busy = c.busy.clone();
        let input = c.input.clone();

        let row = |id: ElementId, label: String, url: String, cx: &mut Context<Self>| {
            let connecting = busy.as_deref() == Some(url.as_str());
            h_flex()
                .id(id)
                .h(px(30.))
                .px(SPACE_4)
                .gap(SPACE_4)
                .rounded(RADIUS_MD)
                .text_size(FONT_SMALL)
                .cursor_pointer()
                .hover(|s| s.bg(t.hover))
                .child(
                    Icon::new(IconName::Server)
                        .size(ICON_MD)
                        .text_color(t.fg_muted),
                )
                .child(div().flex_1().min_w_0().truncate().child(label))
                .when(connecting, |d| {
                    d.child(
                        div()
                            .text_size(FONT_CAPTION)
                            .text_color(t.fg_dim)
                            .child("Connecting\u{2026}"),
                    )
                })
                .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                    ws.connect_to(url.clone(), cx);
                }))
                .into_any_element()
        };

        let mut nearby: Vec<AnyElement> = Vec::new();
        for (i, s) in c.found.iter().enumerate() {
            nearby.push(row(("found", i).into(), s.name.clone(), s.url.clone(), cx));
        }
        let nearby_note = if c.found.is_empty() {
            Some(if c.scanning {
                "Looking for Macs\u{2026}"
            } else {
                "No Macs with File Sharing found on this network."
            })
        } else {
            None
        };
        let mut recents: Vec<AnyElement> = Vec::new();
        for (i, url) in recent.iter().enumerate() {
            recents.push(row(
                ("recent", i).into(),
                network::server_label(url),
                url.clone(),
                cx,
            ));
        }
        let error = c.error.clone();
        let note = |text: &'static str| {
            div()
                .px(SPACE_4)
                .text_size(FONT_SMALL)
                .text_color(t.fg_dim)
                .child(text)
        };

        v_flex()
            .w_full()
            .gap(SPACE_4)
            .child(
                div()
                    .text_size(FONT_TITLE)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Connect to Server"),
            )
            .child(div().text_size(FONT_SMALL).text_color(t.fg_muted).child(
                "Open folders on another Mac. Turn on File Sharing there first: \
                         System Settings \u{2192} General \u{2192} Sharing. A Tailscale name or \
                         IP address works too.",
            ))
            .child(
                div()
                    .key_context("Connect")
                    .on_action(cx.listener(|ws, _: &Escape, _, cx| {
                        ws.close_sheet(cx);
                    }))
                    .child(
                        Input::new(&input).small().prefix(
                            Icon::new(IconName::Server)
                                .size(ICON_SM)
                                .text_color(t.fg_dim),
                        ),
                    ),
            )
            .children(error.map(|e| div().text_size(FONT_SMALL).text_color(t.danger).child(e)))
            .child(
                div()
                    .pt(SPACE_2)
                    .child(section_label("On This Network", cx)),
            )
            .child(
                v_flex()
                    .gap(px(1.))
                    .children(nearby)
                    .children(nearby_note.map(note)),
            )
            .when(!recents.is_empty(), |d| {
                d.child(div().pt(SPACE_2).child(section_label("Recent", cx)))
                    .child(v_flex().gap(px(1.)).children(recents))
            })
            .child(
                h_flex()
                    .pt(SPACE_4)
                    .gap(SPACE_4)
                    .justify_end()
                    .child(
                        Button::new("connect-cancel")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|ws, _, _, cx| {
                                ws.close_sheet(cx);
                            })),
                    )
                    .child(
                        Button::new("connect-go")
                            .small()
                            .primary()
                            .label("Connect")
                            .loading(busy.is_some())
                            .disabled(busy.is_some())
                            .on_click(cx.listener(move |ws, _, _, cx| {
                                let typed = input.read(cx).value().to_string();
                                ws.submit_connect(typed, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
}
