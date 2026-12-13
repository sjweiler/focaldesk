use std::os::fd::OwnedFd;
use std::sync::OnceLock;

use smithay::utils::{Logical, Rectangle};
use smithay::wayland::compositor::with_states;
use smithay::wayland::selection::data_device::{
    clear_data_device_selection, current_data_device_selection_userdata,
    request_data_device_client_selection, set_data_device_selection,
};
use smithay::wayland::selection::primary_selection::{
    clear_primary_selection, current_primary_selection_userdata, request_primary_client_selection,
    set_primary_selection,
};
use smithay::wayland::selection::SelectionTarget;
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge as X11ResizeEdge, WmWindowProperty, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XwmHandler};
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::Resource;

use crate::core::desktop::DesktopState;
use crate::core::focus::KeyboardFocusTarget;
use crate::core::wayland::data_device::ClipboardSelectionOwner;
use focaldesk_logging::session_id;
use tracing::{debug, info_span, trace};

pub(crate) struct XwaylandColorTrace {
    pub(crate) xid: u32,
}

fn color_trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("FOCALDESK_XWAYLAND_COLOR_TRACE").as_deref() == Ok("1"))
}

fn constrained_window_geometry(
    fullscreen: bool,
    maximized: bool,
    output: Option<Rectangle<i32, Logical>>,
    work_area: Option<Rectangle<i32, Logical>>,
) -> Option<Rectangle<i32, Logical>> {
    if fullscreen {
        work_area.or(output)
    } else if maximized {
        work_area.or(output)
    } else {
        None
    }
}

impl XWaylandShellHandler for DesktopState {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, wl_surface: WlSurface, surface: X11Surface) {
        if color_trace_enabled() {
            let xid = surface.window_id();
            with_states(&wl_surface, |states| {
                states
                    .data_map
                    .insert_if_missing(|| XwaylandColorTrace { xid });
            });
            focaldesk_logging::flog(format!(
                "XWayland color trace association xid={xid:#x} root={:?} title={:?}",
                wl_surface.id(),
                surface.title()
            ));
        }
        let known_window = self.window_id_for_x11_surface(&surface);
        if let Some(window_id) = known_window {
            self.remember_xwayland_surface_association(&wl_surface, window_id);
        }
        self.sync_xwayland_window_meta(&surface);
        // Association alone is not a map request. In Smithay, `is_mapped()`
        // only means that this association now exists, so using it here maps
        // withdrawn Wine/CEF hosts as blank phantom windows. Consult the X11
        // map lifecycle tracked from MapRequest/MapNotify instead.
        if known_window.is_some_and(|window_id| self.xwayland_window_is_mapped(window_id)) {
            self.map_xwayland_window(surface);
            return;
        }
        self.mark_focused_output_full_damage(crate::core::desktop::DamageSource::Unknown);
    }
}

impl XwmHandler for DesktopState {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm
            .as_mut()
            .expect("XWayland WM not ready — Wayland clients were dispatched before X11Wm::start_wm completed")
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.map_xwayland_window(window.clone());
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.set_xwayland_window_mapped(id, true);
        }
    }

    fn map_window_notify(&mut self, _xwm: XwmId, window: X11Surface) {
        let damaged_id = self
            .windows
            .iter()
            .find(|managed| {
                managed
                    .window
                    .x11_surface()
                    .is_some_and(|x11| x11 == &window)
            })
            .map(|managed| managed.id);
        if let Some(id) = damaged_id {
            self.mark_window_id_damage(id, crate::core::desktop::DamageSource::CommitBbox);
            if let Some(managed) = self.window(id).map(|managed| managed.window.clone()) {
                managed.on_commit();
            }
        }
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let window_id = self.window_id_for_x11_surface(&window);
        let _span = info_span!(
            "xwayland_override_redirect_mapped",
            session_id = session_id(),
            window_id = ?window_id,
            title = ?window.title(),
            class = ?window.class(),
            geometry = ?window.geometry()
        )
        .entered();
        trace!(target: "focaldesk", "xwayland override-redirect mapped");
        self.map_xwayland_window(window.clone());
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.set_xwayland_window_mapped(id, true);
        }
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let window_id = self.window_id_for_x11_surface(&window);
        let _span = info_span!(
            "xwayland_window_unmapped",
            session_id = session_id(),
            window_id = ?window_id,
            override_redirect = window.is_override_redirect(),
            title = ?window.title(),
            class = ?window.class(),
            geometry = ?window.geometry()
        )
        .entered();
        debug!(target: "focaldesk", "xwayland window unmapped");
        let Some(id) = window_id else {
            return;
        };
        self.mark_window_id_damage(id, crate::core::desktop::DamageSource::CommitBbox);
        if let Some(idx) = self.windows.iter().position(|managed| managed.id == id) {
            let managed = self.windows.remove(idx);
            self.space.unmap_elem(&managed.window);
        }
        self.forget_xwayland_surface_associations(id);
        self.set_xwayland_window_mapped(id, false);
        if !window.is_override_redirect() {
            let _ = window.set_mapped(false);
        }
        if self.focused_window == Some(id) {
            self.focused_window = None;
            self.focus_top_window_on_focused_output(self.focused_workspace());
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let window_id = self.window_id_for_x11_surface(&window);
        let _span = info_span!(
            "xwayland_window_destroyed",
            session_id = session_id(),
            window_id = ?window_id,
            override_redirect = window.is_override_redirect(),
            title = ?window.title(),
            class = ?window.class(),
            geometry = ?window.geometry()
        )
        .entered();
        let Some(id) = window_id else {
            return;
        };
        self.mark_window_id_damage(id, crate::core::desktop::DamageSource::CommitBbox);
        if let Some(idx) = self.windows.iter().position(|managed| managed.id == id) {
            let managed = self.windows.remove(idx);
            self.space.unmap_elem(&managed.window);
        }
        self.forget_xwayland_surface_associations(id);
        self.set_xwayland_window_mapped(id, false);
        if self.focused_window == Some(id) {
            self.focused_window = None;
            self.focus_top_window_on_focused_output(self.focused_workspace());
        }
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let mut geometry = window.geometry();
        if let Some(w) = w {
            geometry.size.w = w as i32;
        }
        if let Some(h) = h {
            geometry.size.h = h as i32;
        }

        if window.is_override_redirect() {
            if let Some(x) = x {
                geometry.loc.x = x;
            }
            if let Some(y) = y {
                geometry.loc.y = y;
            }
            let output_id = self
                .window_id_for_x11_surface(&window)
                .map(|window_id| self.xwayland_output_id_for_window(window_id))
                .unwrap_or_else(|| {
                    self.output_under_pointer(self.input.pointer_pos.into())
                        .unwrap_or(self.primary_output)
                });
            geometry = self.xwayland_clamp_to_output_geometry(output_id, geometry);
            let _ = window.configure(geometry);
            return;
        }

        if let Some(id) = self.window_id_for_x11_surface(&window) {
            let output_id = self.xwayland_output_id_for_window(id);
            let constrained_geometry = self.window(id).and_then(|managed| {
                constrained_window_geometry(
                    managed.fullscreen,
                    managed.maximized,
                    self.output_logical_rect(output_id),
                    self.work_recess_for_output(output_id),
                )
            });
            if let Some(geometry) = constrained_geometry {
                // A window manager must answer ConfigureRequest even when the
                // requested size is denied. Wine/DXGI waits for this reply while
                // rebuilding a swapchain; returning without it can hang or abort
                // an in-game resolution change.
                let _ = window.configure(geometry);
                return;
            }
            if self.window(id).is_some_and(|managed| managed.floating) {
                if let Some(x) = x {
                    geometry.loc.x = x;
                }
                if let Some(y) = y {
                    geometry.loc.y = y;
                }
                geometry = self.xwayland_clamp_to_output_geometry(output_id, geometry);
                let _ = window.configure(geometry);
                return;
            }
            if self.xwayland_request_fills_output(output_id, geometry.size) {
                self.set_window_maximized(id, true);
                return;
            }
            geometry = self.xwayland_clamp_toplevel_geometry(output_id, geometry, Some(id));
            let _ = window.configure(geometry);
            return;
        }

        let output_id = self
            .output_under_pointer(self.input.pointer_pos.into())
            .unwrap_or(self.primary_output);
        if self.xwayland_request_fills_output(output_id, geometry.size) {
            if let Some(work) = self.work_recess_for_output(output_id) {
                let _ = window.configure(work);
                return;
            }
        }
        geometry = self.xwayland_clamp_toplevel_geometry(output_id, geometry, None);
        let _ = window.configure(geometry);
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        let window_id = self.window_id_for_x11_surface(&window);
        let Some(id) = window_id else {
            return;
        };
        let _span = info_span!(
            "xwayland_configure_notify",
            session_id = session_id(),
            window_id = ?window_id,
            geometry = ?geometry
        )
        .entered();
        let Some(managed) = self.window(id).map(|managed| managed.window.clone()) else {
            return;
        };
        self.mark_window_id_damage(id, crate::core::desktop::DamageSource::WindowResize);
        if window.is_override_redirect() {
            let compositor_loc = self.xwayland_or_compositor_loc(&window, geometry.loc);
            let rect = self.xwayland_clamp_override_redirect_geometry(
                self.xwayland_output_id_for_window(id),
                Rectangle::from_loc_and_size(compositor_loc, geometry.size),
            );
            if let Some(state) = self.window_mut(id) {
                state.float_rect = Some(rect);
            }
            self.map_window_bbox_location(managed, rect.loc, false);
        } else {
            let output_id = self.xwayland_output_id_for_window(id);
            let (fullscreen, maximized) = self
                .window(id)
                .map(|state| (state.fullscreen, state.maximized))
                .unwrap_or_default();
            let constrained_geometry = constrained_window_geometry(
                fullscreen,
                maximized,
                self.output_logical_rect(output_id),
                self.work_recess_for_output(output_id),
            );
            let fills_output = self.xwayland_request_fills_output(output_id, geometry.size);

            if fills_output && !fullscreen && !maximized {
                self.set_window_maximized(id, true);
                return;
            }

            let rect = constrained_geometry.unwrap_or_else(|| {
                let current_loc = self.xwayland_compositor_loc_for_window(id);
                Rectangle::from_loc_and_size(current_loc, geometry.size)
            });
            if let Some(state) = self.window_mut(id) {
                state.float_rect = Some(rect);
            }
            self.map_window_bbox_location(managed, rect.loc, false);
            if constrained_geometry.is_some() && geometry != rect {
                let _ = window.configure(rect);
            }
        }
        self.space.refresh();
        self.mark_window_id_damage(id, crate::core::desktop::DamageSource::WindowResize);
    }

    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, _property: WmWindowProperty) {
        self.sync_xwayland_window_meta(&window);
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.mark_window_id_damage(id, crate::core::desktop::DamageSource::Unknown);
        }
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.request_maximize(id);
            let _ = window.set_maximized(true);
        }
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.set_window_maximized(id, false);
        }
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.set_window_fullscreen(id, true, None);
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.request_unfullscreen(id);
        }
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _button: u32,
        edge: X11ResizeEdge,
    ) {
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.request_resize(id, x11_resize_edge_to_xdg(edge));
        }
    }

    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, _button: u32) {
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.queue_deferred_move(id);
        }
    }

    fn active_window_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _timestamp: u32,
        _currently_active_window: Option<X11Surface>,
    ) {
        if let Some(id) = self.window_id_for_x11_surface(&window) {
            self.focus_xwayland_active_window(id);
        }
    }

    fn allow_selection_access(&mut self, xwm: XwmId, selection: SelectionTarget) -> bool {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let Some(KeyboardFocusTarget::Window(window)) = keyboard.current_focus() else {
            return false;
        };
        let Some(surface) = window.x11_surface() else {
            return false;
        };
        matches!(
            selection,
            SelectionTarget::Clipboard | SelectionTarget::Primary
        ) && surface.xwm_id().map(|id| id == xwm).unwrap_or(false)
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        match selection {
            SelectionTarget::Clipboard => {
                if let Err(err) = request_data_device_client_selection(&self.seat, mime_type, fd) {
                    focaldesk_logging::flog(&format!(
                        "failed to request Wayland clipboard for XWayland: {err}"
                    ));
                }
            }
            SelectionTarget::Primary => {
                if let Err(err) = request_primary_client_selection(&self.seat, mime_type, fd) {
                    focaldesk_logging::flog(&format!(
                        "failed to request Wayland primary selection for XWayland: {err}"
                    ));
                }
            }
        }
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        match selection {
            SelectionTarget::Clipboard => {
                set_data_device_selection(
                    &self.display_handle,
                    &self.seat,
                    mime_types,
                    ClipboardSelectionOwner::XWayland,
                );
            }
            SelectionTarget::Primary => {
                set_primary_selection(
                    &self.display_handle,
                    &self.seat,
                    mime_types,
                    ClipboardSelectionOwner::XWayland,
                );
            }
        }
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        match selection {
            SelectionTarget::Clipboard => {
                if current_data_device_selection_userdata(&self.seat).is_some() {
                    clear_data_device_selection(&self.display_handle, &self.seat);
                }
            }
            SelectionTarget::Primary => {
                if current_primary_selection_userdata(&self.seat).is_some() {
                    clear_primary_selection(&self.display_handle, &self.seat);
                }
            }
        }
    }

    fn disconnected(&mut self, _xwm: XwmId) {
        self.disable_xwayland();
    }
}

fn x11_resize_edge_to_xdg(
    edge: X11ResizeEdge,
) -> wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge {
    use wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge;

    match edge {
        X11ResizeEdge::Top => ResizeEdge::Top,
        X11ResizeEdge::Bottom => ResizeEdge::Bottom,
        X11ResizeEdge::Left => ResizeEdge::Left,
        X11ResizeEdge::Right => ResizeEdge::Right,
        X11ResizeEdge::TopLeft => ResizeEdge::TopLeft,
        X11ResizeEdge::TopRight => ResizeEdge::TopRight,
        X11ResizeEdge::BottomLeft => ResizeEdge::BottomLeft,
        X11ResizeEdge::BottomRight => ResizeEdge::BottomRight,
    }
}

#[cfg(test)]
mod tests {
    use super::constrained_window_geometry;
    use smithay::utils::Rectangle;

    #[test]
    fn fullscreen_geometry_respects_reserved_work_area() {
        let output = Rectangle::from_loc_and_size((0, 0), (3840, 2160));
        let work_area = Rectangle::from_loc_and_size((0, 40), (3840, 2120));

        assert_eq!(
            constrained_window_geometry(true, true, Some(output), Some(work_area)),
            Some(work_area)
        );
    }

    #[test]
    fn maximized_geometry_uses_work_area() {
        let output = Rectangle::from_loc_and_size((0, 0), (3840, 2160));
        let work_area = Rectangle::from_loc_and_size((0, 40), (3840, 2120));

        assert_eq!(
            constrained_window_geometry(false, true, Some(output), Some(work_area)),
            Some(work_area)
        );
    }

    #[test]
    fn unconstrained_window_accepts_client_geometry() {
        let output = Rectangle::from_loc_and_size((0, 0), (3840, 2160));

        assert_eq!(
            constrained_window_geometry(false, false, Some(output), None),
            None
        );
    }
}
