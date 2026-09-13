use super::PendingWindowConfigure;
use super::clientside::LateInitObjectKey;
use super::decoration::DecorationMarker;
use super::*;
use hecs::{CommandBuffer, World};
use log::{debug, error, trace, warn};
use macros::simple_event_shunt;
use std::os::fd::AsFd;
use wayland_client::{Proxy, protocol as client};
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::wp_fractional_scale_v1,
        pointer_constraints::zv1::server::{
            zwp_confined_pointer_v1::ZwpConfinedPointerV1 as ConfinedPointerServer,
            zwp_locked_pointer_v1::ZwpLockedPointerV1 as LockedPointerServer,
        },
        relative_pointer::zv1::{
            client::zwp_relative_pointer_v1,
            server::zwp_relative_pointer_v1::ZwpRelativePointerV1 as RelativePointerServer,
        },
        tablet::zv2::{
            client::{
                zwp_tablet_pad_group_v2, zwp_tablet_pad_ring_v2, zwp_tablet_pad_strip_v2,
                zwp_tablet_pad_v2, zwp_tablet_seat_v2, zwp_tablet_tool_v2,
                zwp_tablet_v2::{self, ZwpTabletV2 as TabletClient},
            },
            server::{
                zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2 as TabletPadGroupServer,
                zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2 as TabletPadRingServer,
                zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2 as TabletPadStripServer,
                zwp_tablet_pad_v2::ZwpTabletPadV2 as TabletPadServer,
                zwp_tablet_seat_v2::ZwpTabletSeatV2 as TabletSeatServer,
                zwp_tablet_tool_v2::ZwpTabletToolV2 as TabletToolServer,
                zwp_tablet_v2::ZwpTabletV2 as TabletServer,
            },
        },
        viewporter::client::wp_viewport::WpViewport,
    },
    xdg::{
        decoration::zv1::client::zxdg_toplevel_decoration_v1,
        shell::client::{xdg_popup, xdg_surface, xdg_toplevel},
        xdg_output::zv1::{
            client::zxdg_output_v1, server::zxdg_output_v1::ZxdgOutputV1 as XdgOutputServer,
        },
    },
};
use wayland_server::protocol::{
    wl_buffer::WlBuffer, wl_keyboard::WlKeyboard, wl_output::WlOutput, wl_pointer::WlPointer,
    wl_seat::WlSeat, wl_touch::WlTouch,
};

#[derive(Copy, Clone)]
pub(super) struct SurfaceScaleFactor(pub(super) f64);

/// Outputs in enter order. OnOutput holds the positioning anchor.
#[derive(Default)]
pub(super) struct EnteredOutputs {
    pub(super) outputs: Vec<Entity>,
    pending_scale: Option<f64>,
}

/// Pixel size of a buffer, recorded when Xwayland creates it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct BufferSize {
    pub width: i32,
    pub height: i32,
}

/// Nominal cursor size in logical pixels: `XCURSOR_SIZE`, or 24, the usual
/// nominal size of cursor themes.
pub(super) fn cursor_base_size() -> i32 {
    static SIZE: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        std::env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|size| size.trim().parse().ok())
            .filter(|&size: &i32| size > 0)
            .unwrap_or(24)
    })
}

/// A surface Xwayland has handed to `wl_pointer.set_cursor` or
/// `zwp_tablet_tool_v2.set_cursor`.
///
/// X clients that follow `Xft.dpi` draw their cursors scaled by the same factor
/// as their windows, and those cursors have to be shrunk back to logical size
/// like the windows are (with a viewport). Clients that ignore the DPI, or read
/// a fixed `XCURSOR_SIZE`, draw the nominal size instead, and shrinking those
/// makes them tiny. Both can happen inside one application (a GTK part and a
/// self-drawn part, e.g. the Unity editor), so the factor is chosen per cursor
/// image: `scale` or 1, whichever brings the image closer to the nominal size.
///
/// Only the size is known, so images that are not meant to have the nominal
/// size are misjudged. With a nominal 24, a 30px brush outline at 2x stays 30
/// logical pixels wide while the window under it is halved, and below about
/// 1.8x a 32px image from a client that ignores the DPI is shrunk.
///
/// Xwayland sends `set_cursor` before it attaches the image, so the hotspot is
/// first forwarded with the factor used last and sent again, corrected, when
/// the image turns out to need the other one.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(super) struct CursorSurface {
    /// Copied from the buffer, which Xwayland destroys once the compositor
    /// releases it.
    pub size: Option<BufferSize>,
    /// The pointer or tablet tool it was set on.
    pub owner: Entity,
    pub serial: u32,
    /// Hotspot in X pixels, as Xwayland sent it.
    pub hotspot: (i32, i32),
    /// Factor the forwarded hotspot and viewport are currently divided by.
    pub factor: f64,
}

impl CursorSurface {
    pub fn image_factor(&self, scale: f64) -> f64 {
        self.size.map_or(1.0, |size| {
            Self::factor_for(scale, cursor_base_size(), size)
        })
    }

    /// Divide by `scale` or by 1, whichever lands closer to `base` in ratio
    /// terms. Ties go to `scale`, i.e. to trusting the DPI.
    pub fn factor_for(scale: f64, base: i32, size: BufferSize) -> f64 {
        let longest = size.width.max(size.height);
        if scale == 1.0 || longest <= 0 || base <= 0 {
            return 1.0;
        }
        let distance = |factor: f64| (longest as f64 / factor / base as f64).ln().abs();
        if distance(scale) <= distance(1.0) {
            scale
        } else {
            1.0
        }
    }

    /// The viewport destination for the image: (-1, -1), which unsets it, when
    /// nothing is scaled.
    pub fn destination(&self) -> (i32, i32) {
        match self.size {
            Some(size) if self.factor != 1.0 => (
                ((size.width as f64 / self.factor).round() as i32).max(1),
                ((size.height as f64 / self.factor).round() as i32).max(1),
            ),
            _ => (-1, -1),
        }
    }

    /// The hotspot in logical coordinates under the current factor.
    pub fn logical_hotspot(&self) -> (i32, i32) {
        (
            (self.hotspot.0 as f64 / self.factor).round() as i32,
            (self.hotspot.1 as f64 / self.factor).round() as i32,
        )
    }
}

#[derive(Copy, Clone)]
pub(super) struct PointerEntity(pub Entity);

#[derive(hecs::Bundle)]
pub(super) struct SurfaceBundle {
    pub(super) client: client::wl_surface::WlSurface,
    pub(super) server: WlSurface,
    pub(super) viewport: WpViewport,
    pub(super) scale: SurfaceScaleFactor,
    pub(super) entered_outputs: EnteredOutputs,
}

#[derive(Debug)]
pub(crate) enum SurfaceEvents {
    WlSurface(client::wl_surface::Event),
    XdgSurface(xdg_surface::Event),
    Toplevel(xdg_toplevel::Event),
    Popup(xdg_popup::Event),
    FractionalScale(wp_fractional_scale_v1::Event),
    DecorationEvent(zxdg_toplevel_decoration_v1::Event),
}
macro_rules! impl_from {
    ($type:ty, $variant:ident) => {
        impl From<$type> for ObjectEvent {
            fn from(value: $type) -> Self {
                Self::Surface(SurfaceEvents::$variant(value))
            }
        }
    };
}
impl_from!(client::wl_surface::Event, WlSurface);
impl_from!(xdg_surface::Event, XdgSurface);
impl_from!(xdg_toplevel::Event, Toplevel);
impl_from!(xdg_popup::Event, Popup);
impl_from!(wp_fractional_scale_v1::Event, FractionalScale);
impl_from!(zxdg_toplevel_decoration_v1::Event, DecorationEvent);

impl Event for SurfaceEvents {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        match self {
            SurfaceEvents::WlSurface(event) => Self::surface_event(event, target, state),
            SurfaceEvents::XdgSurface(event) => Self::xdg_event(event, target, state),
            SurfaceEvents::Toplevel(event) => Self::toplevel_event(event, target, state),
            SurfaceEvents::Popup(event) => Self::popup_event(event, target, state),
            SurfaceEvents::FractionalScale(event) => match event {
                wp_fractional_scale_v1::Event::PreferredScale { scale } => {
                    let state = state.deref_mut();
                    let entity = state.world.entity(target).unwrap();
                    if scale == 0 {
                        return;
                    }
                    let factor = scale as f64 / 120.0;
                    if state.compositor_scaling {
                        let Some(mut entered) = entity.get::<&mut EnteredOutputs>() else {
                            return;
                        };
                        match entered.outputs.as_slice() {
                            [] => entered.pending_scale = Some(factor),
                            [output]
                                if apply_surface_preference(
                                    &state.world,
                                    *output,
                                    factor,
                                    state.global_scale,
                                ) =>
                            {
                                state.updated_outputs.push(*output);
                            }
                            _ => {}
                        }
                        return;
                    }
                    debug!(
                        "{} scale factor: {}",
                        entity.get::<&WlSurface>().unwrap().id(),
                        factor
                    );

                    entity.get::<&mut SurfaceScaleFactor>().unwrap().0 = factor;

                    if entity.has::<WindowData>() {
                        update_surface_viewport(
                            &state.world,
                            state.world.query_one(target).unwrap(),
                        );
                    }
                }
                _ => unreachable!(),
            },
            SurfaceEvents::DecorationEvent(event) => {
                use zxdg_toplevel_decoration_v1::{Event, Mode};
                let Event::Configure { mode } = event else {
                    error!("unhandled toplevel decoration event: {event:?}");
                    return;
                };

                let entity = state.world.entity(target).unwrap();
                let Some(window_data) = entity.get::<&WindowData>() else {
                    return;
                };
                let Ok(mode) = mode.into_result() else {
                    warn!("unknown decoration mode: {mode:?}");
                    return;
                };

                let needs_server_side_decorations = window_data
                    .attrs
                    .decorations
                    .is_none_or(|d| d.is_serverside());

                if mode == Mode::ServerSide || !needs_server_side_decorations {
                    let mut role = entity.get::<&mut SurfaceRole>().unwrap();
                    if let SurfaceRole::Toplevel(Some(toplevel)) = &mut *role {
                        toplevel.decoration.satellite.take();
                    }
                    return;
                }

                let Some((sat_decoration, buf)) = entity
                    .get::<&client::wl_surface::WlSurface>()
                    .and_then(|surface| {
                        DecorationsDataSatellite::try_new(
                            state,
                            &surface,
                            window_data.attrs.title.as_ref().map(WmName::name),
                        )
                    })
                else {
                    warn!("Needed to create decorations for window, but couldn't create them!");
                    return;
                };

                let mut role = entity.get::<&mut SurfaceRole>().unwrap();
                // This should always be the case, but, you never know.
                if let SurfaceRole::Toplevel(Some(toplevel)) = &mut *role {
                    toplevel.decoration.satellite = Some(sat_decoration);
                } else {
                    warn!("Created a decoration for a surface that isn't a toplevel?");
                }

                drop(window_data);
                drop(role);
                if let Some(mut buf) = buf {
                    buf.run_on(&mut state.world);
                }
            }
        }
    }
}

impl SurfaceEvents {
    fn surface_event(
        event: client::wl_surface::Event,
        target: Entity,
        state: &mut ServerState<impl XConnection>,
    ) {
        use client::wl_surface::Event;
        let connection = &mut state.connection;
        let state = &mut state.inner;

        let data = state.world.entity(target).unwrap();
        let surface = data.get::<&WlSurface>().unwrap();
        let mut cmd = CommandBuffer::new();
        match event {
            Event::Enter { output } => {
                let output_entity = output.data().copied().unwrap();
                let Ok(output_data) = state.world.entity(output_entity) else {
                    return;
                };
                let Some(output) = output_data.get::<&WlOutput>() else {
                    return;
                };
                if !output_data.has::<OutputDimensions>() {
                    return;
                }

                surface.enter(&output);

                debug!("{} entered {}", surface.id(), output.id());

                // SurfaceBundle already provides EnteredOutputs. Track overlaps
                // without moving the X11 anchor until its output actually leaves.
                if let Ok(mut entered) = state.world.get::<&mut EnteredOutputs>(target) {
                    entered.outputs.retain(|&e| e != output_entity);
                    entered.outputs.push(output_entity);
                    if let Some(scale) = entered.pending_scale.take()
                        && apply_surface_preference(
                            &state.world,
                            output_entity,
                            scale,
                            state.global_scale,
                        )
                    {
                        state.updated_outputs.push(output_entity);
                    }
                }

                let anchor_is_valid = data.get::<&OnOutput>().is_some_and(|o| {
                    state
                        .world
                        .entity(o.0)
                        .is_ok_and(|e| e.has::<OutputDimensions>())
                });

                let mut query = data.query::<(&x::Window, &mut WindowData)>();
                if let Some((window, win_data)) = query.get() {
                    if !anchor_is_valid
                        && anchor_window_to_output(
                            state,
                            *window,
                            win_data,
                            data.get::<&SurfaceRole>().as_deref(),
                            output_entity,
                            connection,
                        )
                    {
                        cmd.insert_one(target, OnOutput(output_entity));
                    }

                    if state.fractional_scale.is_none() {
                        let output_scale = if state.compositor_scaling {
                            state.global_scale
                        } else {
                            output_data.get::<&OutputScaleFactor>().unwrap().get()
                        };
                        data.get::<&mut SurfaceScaleFactor>().unwrap().0 = output_scale;
                        drop(query);
                        update_surface_viewport(
                            &state.world,
                            state.world.query_one(target).unwrap(),
                        );
                    }
                } else {
                    // No X11 window on this surface: either it has not been
                    // associated with one yet (that happens later, when the
                    // Xwayland serial handshake pairs them), or its window has
                    // since been destroyed. Nothing has an X11 position to keep
                    // stable, so just track the most recent output.
                    cmd.insert_one(target, OnOutput(output_entity));
                }
            }
            Event::Leave { output } => {
                let output_entity = output.data().copied().unwrap();
                let Ok(output) = state.world.get::<&WlOutput>(output_entity) else {
                    return;
                };
                surface.leave(&output);

                if let Some(mut entered) = data.get::<&mut EnteredOutputs>() {
                    entered.outputs.retain(|e| *e != output_entity);
                }

                let anchored_here = data
                    .get::<&OnOutput>()
                    .is_some_and(|o| o.0 == output_entity);
                if anchored_here {
                    // The anchor output is gone for real: re-anchor to the
                    // most recently entered output the surface is still on.
                    let next = data.get::<&EnteredOutputs>().and_then(|entered| {
                        entered.outputs.iter().rev().copied().find(|e| {
                            state
                                .world
                                .entity(*e)
                                .is_ok_and(|en| en.has::<OutputDimensions>())
                        })
                    });
                    match next {
                        Some(next_output) => {
                            let mut query = data.query::<(&x::Window, &mut WindowData)>();
                            if let Some((window, win_data)) = query.get() {
                                anchor_window_to_output(
                                    state,
                                    *window,
                                    win_data,
                                    data.get::<&SurfaceRole>().as_deref(),
                                    next_output,
                                    connection,
                                );
                            }
                            cmd.insert_one(target, OnOutput(next_output));
                            if !state.compositor_scaling && state.fractional_scale.is_none() {
                                state.updated_outputs.push(next_output);
                            }
                        }
                        None => {
                            cmd.remove_one::<OnOutput>(target);
                        }
                    }
                }
            }
            Event::PreferredBufferScale { .. } => {}
            other => warn!("unhandled surface request: {other:?}"),
        }

        drop(surface);
        cmd.run_on(&mut state.world);
    }

    fn xdg_event<C: XConnection>(
        event: xdg_surface::Event,
        target: Entity,
        state: &mut ServerState<C>,
    ) {
        let state = &mut state.inner;
        let xdg_surface::Event::Configure { serial } = event else {
            unreachable!();
        };

        let data = state.world.entity(target).unwrap();
        let mut xdg = hecs::RefMut::map(data.get::<&mut SurfaceRole>().unwrap(), |r| {
            r.xdg_mut().unwrap()
        });
        xdg.surface.ack_configure(serial);
        xdg.configured = true;

        let pending = xdg.pending.take();
        drop(xdg);

        if let Some(pending) = pending {
            let mut query = data.query::<(
                &SurfaceScaleFactor,
                &x::Window,
                &mut WindowData,
                &mut SurfaceRole,
            )>();
            let (scale_factor, window, window_data, role) = query.get().unwrap();

            let window = *window;
            let (x, y, width, height) = if let SurfaceRole::Popup(Some(popup)) = role {
                // Resolve positions after output and parent changes from this batch.
                popup.position.configured = Some((pending.x, pending.y));
                let dims = window_data.attrs.dims;
                (
                    i32::from(dims.x),
                    i32::from(dims.y),
                    dims.width,
                    dims.height,
                )
            } else {
                let x = scaled_output_edge(i64::from(pending.x), scale_factor.0)
                    .saturating_add(window_data.output_offset.x);
                let y = scaled_output_edge(i64::from(pending.y), scale_factor.0)
                    .saturating_add(window_data.output_offset.y);
                let width = if pending.width > 0 {
                    configured_dimension(pending.width, scale_factor.0)
                } else {
                    window_data.attrs.dims.width
                };
                let mut logical_height = pending.height;
                if let SurfaceRole::Toplevel(Some(toplevel)) = role {
                    if let Some(d) = &toplevel.decoration.satellite {
                        let surface_width = viewport_dimension(width, scale_factor.0);
                        if logical_height > 0 && d.will_draw_decorations(surface_width) {
                            let bar_h = DecorationsDataSatellite::TITLEBAR_HEIGHT;
                            logical_height = (logical_height - bar_h).max(bar_h);
                        }
                    }
                    toplevel.constrained_size = ((toplevel.maximized || toplevel.fullscreen)
                        && pending.width > 0
                        && logical_height > 0)
                        .then_some((pending.width, logical_height));
                }
                let height = if logical_height > 0 {
                    configured_dimension(logical_height, scale_factor.0)
                } else {
                    window_data.attrs.dims.height
                };
                (x, y, width, height)
            };

            debug!(
                "configuring {} ({window:?}): {x}x{y}, {width}x{height}",
                data.get::<&WlSurface>().unwrap().id(),
            );

            window_data.attrs.dims = WindowDims {
                x: x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                y: y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                width: width.clamp(1, u16::MAX),
                height: height.clamp(1, u16::MAX),
            };
            // Use the latest dimensions if another event moves the window in this batch.
            drop(query);
            state
                .world
                .insert_one(target, PendingWindowConfigure)
                .unwrap();
            update_surface_viewport(&state.world, state.world.query_one(target).unwrap());
        }

        let (surface, attach, callback) = state
            .world
            .query_one_mut::<(
                &client::wl_surface::WlSurface,
                Option<&SurfaceAttach>,
                Option<&WlCallback>,
            )>(target)
            .unwrap();

        let mut cmd = CommandBuffer::new();

        if let Some(SurfaceAttach { buffer, x, y }) = attach {
            surface.attach(buffer.as_ref(), *x, *y);
            cmd.remove_one::<SurfaceAttach>(target);
        }
        if let Some(cb) = callback {
            surface.frame(&state.qh, cb.clone());
            cmd.remove_one::<client::wl_callback::WlCallback>(target);
        }
        surface.commit();
        cmd.run_on(&mut state.world);
    }

    fn toplevel_event<C: XConnection>(
        event: xdg_toplevel::Event,
        target: Entity,
        state: &mut ServerState<C>,
    ) {
        let data = state.inner.world.entity(target).unwrap();
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                debug!(
                    "configuring toplevel {} {width}x{height}, {states:?}",
                    data.get::<&WlSurface>().unwrap().id()
                );

                let mut role = data.get::<&mut SurfaceRole>().unwrap();
                if let SurfaceRole::Toplevel(Some(toplevel)) = &mut *role {
                    let Some(mut window_data) = data.get::<&mut WindowData>() else {
                        return;
                    };
                    let attrs = &mut window_data.attrs;
                    let first = !toplevel.xdg.configured;
                    let (states, _) = states.as_chunks::<4>();
                    let has_state = |state: xdg_toplevel::State| {
                        states.contains(&u32::from(state).to_ne_bytes())
                    };
                    let prev_fs = toplevel.fullscreen;
                    toplevel.fullscreen = has_state(xdg_toplevel::State::Fullscreen);
                    if toplevel.fullscreen != prev_fs || (first && attrs.fullscreen) {
                        state.connection.set_fullscreen(
                            *data.get::<&x::Window>().unwrap(),
                            toplevel.fullscreen,
                        );
                        if let Some(decorations) = toplevel.decoration.satellite.as_mut() {
                            decorations.handle_fullscreen(toplevel.fullscreen);
                        }
                    }

                    attrs.fullscreen = toplevel.fullscreen;

                    let prev_max = toplevel.maximized;
                    toplevel.maximized = has_state(xdg_toplevel::State::Maximized);
                    if toplevel.maximized != prev_max || (first && attrs.maximized) {
                        state
                            .connection
                            .set_maximized(*data.get::<&x::Window>().unwrap(), toplevel.maximized);
                    }
                    attrs.maximized = toplevel.maximized;
                };

                role.xdg_mut().unwrap().pending = Some(PendingSurfaceState {
                    width,
                    height,
                    ..Default::default()
                });
            }
            xdg_toplevel::Event::Close => {
                let window = *data.get::<&x::Window>().unwrap();
                state.close_x_window(window);
            }
            xdg_toplevel::Event::WmCapabilities { .. } => {}
            xdg_toplevel::Event::ConfigureBounds { .. } => {}
            ref other => warn!("unhandled xdgtoplevel event: {other:?}"),
        }
    }

    fn popup_event<C: XConnection>(
        event: xdg_popup::Event,
        target: Entity,
        state: &mut ServerState<C>,
    ) {
        let data = state.inner.world.entity(target).unwrap();
        match event {
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => {
                trace!(
                    "popup configure {}: {x}x{y}, {width}x{height}",
                    data.get::<&WlSurface>().unwrap().id()
                );

                let mut role = data.get::<&mut SurfaceRole>().unwrap();
                let xdg = role.xdg_mut().unwrap();
                let first_configure = !xdg.configured;
                xdg.pending = Some(PendingSurfaceState {
                    x,
                    y,
                    width,
                    height,
                });

                if first_configure {
                    let window_data = data.get::<&WindowData>().unwrap();
                    // Moving focus off the parent dismisses Chromium and Steam menus.
                    if window_data.attrs.require_wm_focus() && !window_data.attrs.is_menu {
                        let window = *data.get::<&x::Window>().unwrap();
                        state.inner.to_focus = Some(FocusData {
                            window,
                            output_name: None,
                            is_popup: true,
                            has_take_focus: window_data.attrs.has_take_focus,
                        });
                    }
                }
            }
            xdg_popup::Event::Repositioned { .. } => {}
            xdg_popup::Event::PopupDone => {
                let window = *data.get::<&x::Window>().unwrap();
                debug!("xdg_popup::PopupDone received for {window:?}");
                state.connection.unmap_window(window);
            }
            other => warn!("unhandled xdg popup event: {other:?}"),
        }
    }
}

// Round both ways: truncating the buffer size can lose a logical pixel at 125%.
pub(super) fn configured_dimension(logical: i32, scale: f64) -> u16 {
    ((logical as f64 * scale).round() as u16).max(1)
}

pub(super) fn viewport_dimension(physical: u16, scale: f64) -> i32 {
    if physical == 0 {
        return 0;
    }
    ((physical as f64 / scale).round() as i32).max(1)
}

pub(super) fn update_surface_viewport(
    world: &World,
    mut surface_query: hecs::QueryOne<(
        &WindowData,
        &WpViewport,
        &SurfaceScaleFactor,
        Option<&mut SurfaceRole>,
        &WlSurface,
    )>,
) {
    let (window_data, viewport, scale_factor, mut role, surface) = surface_query.get().unwrap();
    let dims = &window_data.attrs.dims;
    let size_hints = &window_data.attrs.size_hints;

    let width = viewport_dimension(dims.width, scale_factor.0);
    let height = viewport_dimension(dims.height, scale_factor.0);
    if width > 0 && height > 0 {
        viewport.set_destination(width, height);
    }

    let mut toplevel_data = match &mut role {
        Some(SurfaceRole::Toplevel(Some(data))) => Some(data),
        _ => None,
    };
    if let Some(d) = toplevel_data
        .as_mut()
        .and_then(|d| d.decoration.satellite.as_deref_mut())
    {
        d.draw_decorations(world, width, scale_factor.0 as f32);
    }
    debug!("{} viewport: {width}x{height}", surface.id());

    if let Some(hints) = size_hints
        && let Some(data) = toplevel_data
    {
        update_size_hints(data, hints, scale_factor.0);
    }

    // Release the mutable role borrow before querying the surface's input transform.
    let entity = surface.data::<Entity>().copied();
    drop(surface_query);
    if let Some(entity) = entity {
        dispatch::refresh_input_region(world, entity);
    }
}

pub(super) fn update_size_hints(data: &ToplevelData, hints: &WmNormalHints, scale: f64) {
    let decorations_height = if data.decoration.satellite.is_some() {
        DecorationsDataSatellite::TITLEBAR_HEIGHT
    } else {
        0
    };
    if let Some(min_size) = &hints.min_size {
        data.toplevel.set_min_size(
            (min_size.width as f64 / scale) as i32,
            ((min_size.height as f64 / scale) as i32).saturating_add(decorations_height),
        );
    } else {
        data.toplevel.set_min_size(0, 0);
    }
    if let Some(max_size) = &hints.max_size {
        data.toplevel.set_max_size(
            (max_size.width as f64 / scale) as i32,
            ((max_size.height as f64 / scale) as i32).saturating_add(decorations_height),
        );
    } else {
        data.toplevel.set_max_size(0, 0);
    }
}

impl Event for client::wl_buffer::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        // The only event from a buffer would be the release.
        state.world.get::<&WlBuffer>(target).unwrap().release();
    }
}

impl Event for client::wl_seat::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let server = state.world.get::<&WlSeat>(target).unwrap();
        simple_event_shunt! {
            server, self => [
                Capabilities { |capabilities| convert_wenum(capabilities) },
                Name { name }
            ]
        }
    }
}

struct PendingEnter(client::wl_pointer::Event);
#[derive(Clone, Copy)]
enum CurrentSurface {
    Xwayland(Entity),
    Decoration(Entity),
}

impl CurrentSurface {
    fn is_decoration(&self) -> bool {
        matches!(self, Self::Decoration(..))
    }
}
pub(super) struct LastClickSerial(pub(super) client::wl_seat::WlSeat, pub(super) u32);

impl Event for client::wl_pointer::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        // Workaround GTK (stupidly) autoclosing popups if it receives an wl_pointer.enter
        // event shortly after creation.
        // When Niri creates a popup, it immediately sends wl_pointer.enter on the new surface,
        // generating an EnterNotify event, and Xwayland will send a release button event.
        // In its menu implementation, GTK treats EnterNotify "this menu is now active" and will
        // destroy the menu if this occurs within a 500 ms interval (which it always does with
        // Niri). Other compositors do not run into this problem because they appear to not send
        // wl_pointer.enter until the user actually moves the mouse in the popup.

        fn handle_pending_enter<C: XConnection>(
            target: Entity,
            state: &mut ServerState<C>,
            event_str: &str,
        ) -> bool {
            loop {
                let Ok(pe) = state.world.get::<&PendingEnter>(target) else {
                    return true;
                };
                let PendingEnter(client::wl_pointer::Event::Enter {
                    serial,
                    surface,
                    surface_x,
                    surface_y,
                }) = pe.deref()
                else {
                    unreachable!();
                };
                if surface
                    .data()
                    .copied()
                    .is_some_and(|key| state.world.contains(key))
                {
                    trace!("resending enter ({serial}) before {event_str}");
                    let enter_event = client::wl_pointer::Event::Enter {
                        serial: *serial,
                        surface: surface.clone(),
                        surface_x: *surface_x,
                        surface_y: *surface_y,
                    };

                    drop(pe);
                    Event::handle(enter_event, target, state);
                } else {
                    warn!("could not move pointer to surface: stale surface");
                    return false;
                }
            }
        }

        match self {
            Self::Enter {
                serial,
                ref surface,
                surface_x,
                surface_y,
            } => {
                let connection = &mut state.connection;
                let state = &mut state.inner;
                let mut cmd = CommandBuffer::new();
                let pending_enter = state.world.remove_one::<PendingEnter>(target).ok();
                let surface_entity = surface.data().copied();
                let mut query = surface_entity.and_then(|e| {
                    state
                        .world
                        .query_one::<(&WlSurface, &SurfaceRole, &SurfaceScaleFactor, &x::Window)>(e)
                        .ok()
                });
                let Some((surface, role, scale, window)) = query.as_mut().and_then(|q| q.get())
                else {
                    if let Some(&DecorationMarker { parent }) = surface.data() {
                        drop(query);
                        state
                            .world
                            .insert_one(target, CurrentSurface::Decoration(parent))
                            .unwrap();
                    } else {
                        warn!("could not enter surface {}: stale surface", surface.id());
                    }

                    return;
                };

                let server = state.world.get::<&WlPointer>(target).unwrap();
                cmd.insert(target, (*scale,));

                let surface_is_popup = matches!(role, SurfaceRole::Popup(_));
                let scales = if state.compositor_scaling {
                    get_surface_input_scales(&state.world, surface_entity.unwrap())
                } else {
                    (scale.0, scale.0)
                };
                let mut do_enter = || {
                    debug!("pointer entering {} ({serial} {})", surface.id(), scale.0);
                    server.enter(serial, surface, surface_x * scales.0, surface_y * scales.1);
                    connection.raise_to_top(*window);
                    if !surface_is_popup {
                        state.last_hovered = Some(*window);
                    }
                    cmd.insert_one(target, CurrentSurface::Xwayland(surface_entity.unwrap()));
                };

                if !surface_is_popup {
                    do_enter();
                } else {
                    match pending_enter {
                        Some(e) => {
                            let PendingEnter(client::wl_pointer::Event::Enter {
                                serial: pending_serial,
                                ..
                            }) = e
                            else {
                                unreachable!();
                            };
                            if serial == pending_serial {
                                do_enter();
                            } else {
                                cmd.insert(target, (PendingEnter(self),));
                            }
                        }
                        None => {
                            cmd.insert(target, (PendingEnter(self),));
                        }
                    }
                }
                drop(query);
                drop(server);
                cmd.run_on(&mut state.world);
            }
            Self::Leave { serial, surface } => {
                let _ = state.world.remove_one::<PendingEnter>(target);
                if !surface.is_alive() {
                    return;
                }
                debug!("leaving surface ({})", surface.id());
                if let Ok(CurrentSurface::Decoration(parent)) =
                    state.world.remove_one::<CurrentSurface>(target)
                {
                    decoration::handle_pointer_leave(state, parent);
                    return;
                }

                if let Some(surface) = surface
                    .data()
                    .copied()
                    .and_then(|key| state.world.get::<&WlSurface>(key).ok())
                {
                    state
                        .world
                        .get::<&WlPointer>(target)
                        .unwrap()
                        .leave(serial, &surface);
                } else {
                    warn!("could not leave surface: stale surface");
                }
            }
            Self::Motion {
                time,
                surface_x,
                surface_y,
            } => {
                if !handle_pending_enter(target, state, "motion") {
                    return;
                }
                {
                    let Ok(surface) = state.world.get::<&CurrentSurface>(target) else {
                        warn!("could not motion on surface: stale surface");
                        return;
                    };
                    if let CurrentSurface::Decoration(parent) = &*surface {
                        decoration::handle_pointer_motion(state, *parent, surface_x, surface_y);
                        return;
                    }
                }
                let scale_factor = state
                    .world
                    .get::<&CurrentSurface>(target)
                    .ok()
                    .and_then(|surf| match &*surf {
                        CurrentSurface::Xwayland(e) => {
                            if state.compositor_scaling {
                                Some(get_surface_input_scales(&state.world, *e))
                            } else {
                                state
                                    .world
                                    .get::<&SurfaceScaleFactor>(*e)
                                    .ok()
                                    .map(|s| (s.0, s.0))
                            }
                        }
                        _ => None,
                    })
                    .unwrap_or((1.0, 1.0));
                let server = state.world.get::<&WlPointer>(target).unwrap();
                trace!(
                    target: "pointer_position",
                    "pointer motion {} {}",
                    surface_x * scale_factor.0,
                    surface_y * scale_factor.1
                );
                server.motion(time, surface_x * scale_factor.0, surface_y * scale_factor.1);
            }
            Self::Button {
                serial,
                time,
                button,
                state: button_state,
            } => {
                if !handle_pending_enter(target, state, "click") {
                    return;
                }
                let Ok((server, seat, current_surface)) =
                    state
                        .world
                        .query_one_mut::<(&WlPointer, &client::wl_seat::WlSeat, &CurrentSurface)>(
                            target,
                        )
                else {
                    warn!("could not click on surface: stale surface");
                    return;
                };

                let mut cmd = CommandBuffer::new();

                // from linux/input-event-codes.h
                const BTN_LEFT: u32 = 0x110;

                if button_state == WEnum::Value(client::wl_pointer::ButtonState::Pressed)
                    && button == BTN_LEFT
                {
                    match current_surface {
                        CurrentSurface::Xwayland(entity) => {
                            cmd.insert(*entity, (LastClickSerial(seat.clone(), serial),));
                        }
                        CurrentSurface::Decoration(parent) => {
                            let seat = seat.clone();
                            let parent = *parent;
                            decoration::handle_pointer_click(state, parent, &seat, serial);
                            return;
                        }
                    }
                }

                server.button(serial, time, button, convert_wenum(button_state));
                cmd.run_on(&mut state.world);
            }
            _ => {
                let (server, current_surface) = state
                    .world
                    .query_one_mut::<(&WlPointer, Option<&CurrentSurface>)>(target)
                    .unwrap();

                if current_surface.is_some_and(CurrentSurface::is_decoration) {
                    return;
                }
                simple_event_shunt! {
                    server, self => [
                        Frame,
                        Axis {
                            time,
                            |axis| convert_wenum(axis),
                            value
                        },
                        AxisSource {
                            |axis_source| convert_wenum(axis_source)
                        },
                        AxisStop {
                            time,
                            |axis| convert_wenum(axis)
                        },
                        AxisDiscrete {
                            |axis| convert_wenum(axis),
                            discrete
                        },
                        AxisValue120 {
                            |axis| convert_wenum(axis),
                            value120
                        },
                        AxisRelativeDirection {
                            |axis| convert_wenum(axis),
                            |direction| convert_wenum(direction)
                        }
                    ]
                }
            }
        }
    }
}

impl Event for client::wl_keyboard::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let state = state.deref_mut();
        let data = state.world.entity(target).unwrap();
        let keyboard = data.get::<&WlKeyboard>().unwrap();
        match self {
            client::wl_keyboard::Event::Enter {
                serial,
                surface,
                keys,
            } => {
                let mut query = surface.data().copied().and_then(|key| {
                    state
                        .world
                        .query_one::<(&x::Window, &WindowData, &WlSurface, Option<&OnOutput>)>(key)
                        .ok()
                });
                let Some((window, window_data, surface, output)) =
                    query.as_mut().and_then(|q| q.get())
                else {
                    return;
                };
                state.last_kb_serial = Some((
                    data.get::<&client::wl_seat::WlSeat>()
                        .as_deref()
                        .unwrap()
                        .clone(),
                    serial,
                ));
                let output_name = get_output_name(output, &state.world);
                state.to_focus = Some(FocusData {
                    window: *window,
                    output_name,
                    is_popup: false,
                    has_take_focus: window_data.attrs.has_take_focus,
                });
                keyboard.enter(serial, surface, keys);
            }
            client::wl_keyboard::Event::Leave { serial, surface } => {
                if !surface.is_alive() {
                    return;
                }
                let mut query = surface
                    .data()
                    .copied()
                    .and_then(|key| state.world.query_one::<(&x::Window, &WlSurface)>(key).ok());
                let Some((window, surface)) = query.as_mut().and_then(|q| q.get()) else {
                    return;
                };
                if state.to_focus.as_ref().map(|d| d.window) == Some(*window) {
                    state.to_focus.take();
                } else {
                    state.unfocus = true;
                }
                keyboard.leave(serial, surface);
            }
            client::wl_keyboard::Event::Key {
                serial,
                time,
                key,
                state: key_state,
            } => {
                state.last_kb_serial = Some((
                    data.get::<&client::wl_seat::WlSeat>()
                        .as_deref()
                        .unwrap()
                        .clone(),
                    serial,
                ));
                keyboard.key(serial, time, key, convert_wenum(key_state));
            }
            _ => simple_event_shunt! {
                keyboard, self => [
                    Keymap {
                        |format| convert_wenum(format),
                        |fd| fd.as_fd(),
                        size
                    },
                    Modifiers {
                        serial,
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group
                    },
                    RepeatInfo {
                        rate,
                        delay
                    }
                ]
            },
        }
    }
}

// Touch points are independent of the seat's pointer focus and of one another.
pub(super) struct TouchFocus {
    seat: client::wl_seat::WlSeat,
    surfaces: HashMap<i32, Entity>,
    frame_pending: bool,
}

impl TouchFocus {
    pub(super) fn new(seat: client::wl_seat::WlSeat) -> Self {
        Self {
            seat,
            surfaces: HashMap::new(),
            frame_pending: false,
        }
    }

    fn cancel(&mut self, touch: &WlTouch) {
        if !self.surfaces.is_empty() {
            self.surfaces.clear();
            self.frame_pending = false;
            touch.cancel();
        }
    }

    pub(super) fn surface_destroyed(&mut self, surface: Entity, touch: &WlTouch) {
        // wl_touch.cancel ends the whole gesture, even if only one surface disappeared.
        if self.surfaces.values().any(|&key| key == surface) {
            self.cancel(touch);
        }
    }
}

impl Event for client::wl_touch::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let world = &state.inner.world;
        let Ok(mut query) = world.query_one::<(&WlTouch, &mut TouchFocus)>(target) else {
            return;
        };
        let Some((touch, focus)) = query.get() else {
            return;
        };
        let scales = |key| {
            if state.inner.compositor_scaling {
                get_surface_input_scales(world, key)
            } else {
                world
                    .get::<&SurfaceScaleFactor>(key)
                    .map(|s| (s.0, s.0))
                    .unwrap_or((1.0, 1.0))
            }
        };
        match self {
            Self::Down {
                serial,
                time,
                surface,
                id,
                x,
                y,
            } => {
                if let Some(&key) = surface.data::<Entity>() {
                    let Ok(mut surface_query) = world.query_one::<(&WlSurface, &x::Window)>(key)
                    else {
                        return;
                    };
                    let Some((s_surface, window)) = surface_query.get() else {
                        return;
                    };
                    focus.surfaces.insert(id, key);
                    state.connection.raise_to_top(*window);
                    let (sx, sy) = scales(key);
                    touch.down(serial, time, s_surface, id, x * sx, y * sy);
                    focus.frame_pending = true;
                } else if let Some(&DecorationMarker { parent }) = surface.data() {
                    let seat = focus.seat.clone();
                    drop(query);
                    decoration::handle_pointer_motion(state, parent, x, y);
                    decoration::handle_pointer_click(state, parent, &seat, serial);
                }
            }
            Self::Motion { time, id, x, y } => {
                let Some(&key) = focus.surfaces.get(&id) else {
                    return;
                };
                if world.get::<&WlSurface>(key).is_err() {
                    return;
                }
                let (sx, sy) = scales(key);
                touch.motion(time, id, x * sx, y * sy);
                focus.frame_pending = true;
            }
            Self::Up { serial, time, id } => {
                if focus.surfaces.remove(&id).is_some() {
                    touch.up(serial, time, id);
                    focus.frame_pending = true;
                }
            }
            Self::Cancel => focus.cancel(touch),
            Self::Frame => {
                if std::mem::take(&mut focus.frame_pending) {
                    touch.frame();
                }
            }
            Self::Shape { id, major, minor } => {
                if let Some(&key) = focus.surfaces.get(&id)
                    && let Ok(scale) = world.get::<&SurfaceScaleFactor>(key)
                {
                    touch.shape(id, major * scale.0, minor * scale.0);
                    focus.frame_pending = true;
                }
            }
            Self::Orientation { id, orientation } => {
                if focus.surfaces.contains_key(&id) {
                    touch.orientation(id, orientation);
                    focus.frame_pending = true;
                }
            }
            other => warn!("unhandled wl_touch event: {other:?}"),
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub(super) struct OnOutput(pub(super) Entity);
struct OutputName(String);
fn get_output_name(output: Option<&OnOutput>, world: &World) -> Option<String> {
    let name = world.get::<&OutputName>(output?.0).ok()?;
    Some(name.0.clone())
}

impl<S: X11Selection> InnerServerState<S> {
    pub(crate) fn window_output_name(&self, window: x::Window) -> Option<String> {
        let entity = self.windows.get(&window)?;
        let output = self.world.get::<&OnOutput>(*entity).ok()?;
        get_output_name(Some(&output), &self.world)
    }
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub(super) enum OutputScaleFactor {
    Output(i32),
    Preferred(f64),
    Fractional(f64),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct TrueOutputScaleFactor(pub(super) OutputScaleFactor);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct X11OutputPosition {
    pub(super) x: i32,
    pub(super) y: i32,
}

pub(super) fn recalculate_x11_output_positions(
    world: &mut World,
    compositor_scaling: bool,
    global_scale: f64,
) {
    if !compositor_scaling {
        return;
    }

    let mut positions: Vec<_> = world
        .query::<&OutputDimensions>()
        .iter()
        .map(|(entity, dims)| (entity, dims.x, dims.y))
        .collect();
    let Some(min_x) = positions.iter().map(|(_, x, _)| *x).min() else {
        return;
    };
    let min_y = positions.iter().map(|(_, _, y)| *y).min().unwrap();
    for (entity, x, y) in positions.drain(..) {
        let x = scaled_output_edge(i64::from(x) - i64::from(min_x), global_scale);
        let y = scaled_output_edge(i64::from(y) - i64::from(min_y), global_scale);
        world
            .insert_one(entity, X11OutputPosition { x, y })
            .unwrap();
    }
}

pub(super) fn get_surface_input_scales(world: &World, e: Entity) -> (f64, f64) {
    let scale = world
        .get::<&SurfaceScaleFactor>(e)
        .ok()
        .map(|s| s.0)
        .unwrap_or(1.0);
    let win_data = world.get::<&WindowData>(e).ok();

    let is_fullscreen = world
        .get::<&SurfaceRole>(e)
        .ok()
        .map(|r| match &*r {
            SurfaceRole::Toplevel(Some(toplevel)) => toplevel.fullscreen,
            _ => false,
        })
        .unwrap_or(false);

    // A letterboxed fullscreen window can have a smaller viewport than its output.
    if is_fullscreen && let Some(window) = win_data {
        let dims = window.attrs.dims;
        let logical_w = viewport_dimension(dims.width, scale);
        let logical_h = viewport_dimension(dims.height, scale);
        if logical_w > 0 && logical_h > 0 {
            return (
                f64::from(dims.width) / f64::from(logical_w),
                f64::from(dims.height) / f64::from(logical_h),
            );
        }
    }

    (scale, scale)
}

impl OutputScaleFactor {
    pub(super) fn get(&self) -> f64 {
        match *self {
            Self::Output(o) => o as _,
            Self::Preferred(f) | Self::Fractional(f) => f,
        }
    }
}

// A preferred scale belongs to a surface. Never let it override output geometry
// or carry a preference from a different monitor across an enter/leave pair.
fn apply_surface_preference(world: &World, output: Entity, scale: f64, global_scale: f64) -> bool {
    let Ok(data) = world.entity(output) else {
        return false;
    };
    if data.has::<XdgOutputServer>() {
        return false;
    }
    let Some(current) = data.get::<&TrueOutputScaleFactor>() else {
        return false;
    };
    // Several outputs can advertise the same rounded wl_output.scale.
    if current.0.get().ceil() != scale.ceil() {
        return false;
    }
    drop(current);
    if world
        .query::<&TrueOutputScaleFactor>()
        .iter()
        .any(|(id, other)| id != output && other.0.get().ceil() == scale.ceil())
    {
        return false;
    }
    update_output_scale(
        world.query_one(output).unwrap(),
        OutputScaleFactor::Preferred(scale),
        true,
        global_scale,
    )
}

#[must_use]
pub(super) fn update_output_scale(
    mut output: hecs::QueryOne<(&mut OutputScaleFactor, &mut TrueOutputScaleFactor)>,
    factor: OutputScaleFactor,
    compositor_scaling: bool,
    global_scale: f64,
) -> bool {
    let Some((output_scale, true_output_scale)) = output.get() else {
        return false;
    };

    match (true_output_scale.0, factor) {
        (
            OutputScaleFactor::Fractional(_),
            OutputScaleFactor::Output(_) | OutputScaleFactor::Preferred(_),
        ) => return false,
        (OutputScaleFactor::Preferred(scale), OutputScaleFactor::Output(integer))
            if scale.ceil() == f64::from(integer) =>
        {
            return false;
        }
        _ => {}
    }

    let mut changed = false;
    if true_output_scale.0 != factor {
        true_output_scale.0 = factor;
        changed = true;
    }

    let effective = if compositor_scaling {
        OutputScaleFactor::Fractional(global_scale)
    } else {
        factor
    };

    if *output_scale != effective {
        *output_scale = effective;
        changed = true;
    }

    changed
}

#[derive(PartialEq)]
pub(super) enum OutputDimensionsSource {
    // The data in this variant is the values needed for the wl_output.geometry event.
    Wl {
        physical_width: i32,
        physical_height: i32,
        subpixel: WEnum<client::wl_output::Subpixel>,
        make: String,
        model: String,
        transform: WEnum<client::wl_output::Transform>,
    },
    Xdg,
}

pub(super) struct OutputDimensions {
    pub(super) source: OutputDimensionsSource,
    pub(super) x: i32,
    pub(super) y: i32,
    // The logical size is already transformed. Keep the native mode separate
    // so either event can arrive first, including during rotation.
    pub(super) logical_size: Option<(i32, i32)>,
    pub(super) physical_mode_width: i32,
    pub(super) physical_mode_height: i32,
    pub(super) refresh: i32,
    pub(super) mode_flags: WEnum<client::wl_output::Mode>,
    pub(super) rotated_90: bool,
}

fn scaled_output_edge(edge: i64, scale: f64) -> i32 {
    (edge as f64 * scale).round() as i32
}

impl OutputDimensions {
    pub(super) fn x11_mode_size(
        &self,
        output: Entity,
        state: &InnerServerState<impl X11Selection>,
    ) -> (i32, i32) {
        // Without xdg-output, wl_output.mode supplies the only extent available to Xwayland.
        let native = (self.physical_mode_width, self.physical_mode_height);
        if !state.compositor_scaling || state.world.get::<&XdgOutputServer>(output).is_ok() {
            return native;
        }
        let Ok(scale) = state.world.get::<&TrueOutputScaleFactor>(output) else {
            return native;
        };
        let scale = scale.0.get();
        if scale <= 0.0 || scale == state.global_scale {
            return native;
        }

        // The mode describes the panel's untransformed axes.
        let mut x = i64::from(self.x) - i64::from(state.global_output_offset.x.value);
        let mut y = i64::from(self.y) - i64::from(state.global_output_offset.y.value);
        if self.rotated_90 {
            std::mem::swap(&mut x, &mut y);
        }
        let extent = |start: i64, pixels: i32| {
            let logical = (f64::from(pixels) / scale).round() as i64;
            scaled_output_edge(start + logical, state.global_scale)
                .saturating_sub(scaled_output_edge(start, state.global_scale))
                .max(1)
        };
        (extent(x, native.0), extent(y, native.1))
    }

    fn oriented_mode(&self) -> (i32, i32) {
        if self.rotated_90 {
            (self.physical_mode_height, self.physical_mode_width)
        } else {
            (self.physical_mode_width, self.physical_mode_height)
        }
    }

    pub(super) fn x11_logical_size(
        &self,
        state: &InnerServerState<impl X11Selection>,
    ) -> (i32, i32) {
        let Some((width, height)) = self.logical_size.filter(|_| state.compositor_scaling) else {
            return self.oriented_mode();
        };
        // Round shared edges, not each output's extent independently.
        let origin = &state.global_output_offset;
        let scale = state.global_scale;
        let x = i64::from(self.x) - i64::from(origin.x.value);
        let y = i64::from(self.y) - i64::from(origin.y.value);
        let width = scaled_output_edge(x + i64::from(width), scale)
            .saturating_sub(scaled_output_edge(x, scale));
        let height = scaled_output_edge(y + i64::from(height), scale)
            .saturating_sub(scaled_output_edge(y, scale));
        (width, height)
    }

    fn fractional_scale(&self) -> Option<f64> {
        let (logical_width, logical_height) = self.logical_size?;
        let (width, height) = self.oriented_mode();
        if width <= 0 || height <= 0 || logical_width <= 0 || logical_height <= 0 {
            return None;
        }
        // Logical output sizes are rounded to integers. Use the longer axis
        // and round the estimate to the fractional-scale protocol's 1/120 units.
        let scale = if logical_width >= logical_height {
            f64::from(width) / f64::from(logical_width)
        } else {
            f64::from(height) / f64::from(logical_height)
        };
        Some((scale * 120.0).round().max(1.0) / 120.0)
    }
}

impl Default for OutputDimensions {
    fn default() -> Self {
        Self {
            source: OutputDimensionsSource::Wl {
                physical_height: 0,
                physical_width: 0,
                subpixel: WEnum::Value(client::wl_output::Subpixel::Unknown),
                make: "<unknown>".to_string(),
                model: "<unknown>".to_string(),
                transform: WEnum::Value(client::wl_output::Transform::Normal),
            },
            x: 0,
            y: 0,
            physical_mode_width: 0,
            physical_mode_height: 0,
            refresh: 60000,
            mode_flags: WEnum::Value(client::wl_output::Mode::Current),
            rotated_90: false,
            logical_size: None,
        }
    }
}

/// Point a window's X11 position at `output_entity`, resetting the X11
/// primary output if the window is focused. Returns false if the output's
/// dimensions aren't known yet (no anchoring possible).
fn anchor_window_to_output<C: XConnection>(
    state: &InnerServerState<impl X11Selection>,
    window: x::Window,
    win_data: &mut WindowData,
    role: Option<&SurfaceRole>,
    output_entity: Entity,
    connection: &mut C,
) -> bool {
    let Some(offset) = output_position(output_entity, &state.global_output_offset, &state.world)
    else {
        return false;
    };
    win_data.update_output_offset(window, offset, role, connection);
    if state.last_focused_toplevel == Some(window) {
        debug!("focused window changed outputs - resetting primary output");
        let name = get_output_name(Some(&OnOutput(output_entity)), &state.world);
        connection.focus_window(window, name);
    }
    true
}

fn update_output_offset(
    output: Entity,
    source: OutputDimensionsSource,
    x: i32,
    y: i32,
    state: &mut ServerState<impl XConnection>,
) {
    let connection = &mut state.connection;
    let state = &mut state.inner;
    {
        let Ok(mut dimensions) = state.world.get::<&mut OutputDimensions>(output) else {
            return;
        };
        if matches!(source, OutputDimensionsSource::Wl { .. })
            && matches!(dimensions.source, OutputDimensionsSource::Xdg)
        {
            return;
        }

        let global_offset = &mut state.global_output_offset;
        let mut maybe_update_dimension = |value, dim: &mut GlobalOutputOffsetDimension| {
            if value < dim.value {
                *dim = GlobalOutputOffsetDimension {
                    owner: Some(output),
                    value,
                };
                state.global_offset_updated = true;
            } else if dim.owner == Some(output) && value > dim.value {
                // Another output's position could be less than the new value, so recalculate
                dim.owner = None;
                state.global_offset_updated = true;
            }
        };

        maybe_update_dimension(x, &mut global_offset.x);
        maybe_update_dimension(y, &mut global_offset.y);

        dimensions.source = source;
        dimensions.x = x;
        dimensions.y = y;
        debug!(
            "moving {} to {x}x{y}",
            state.world.get::<&WlOutput>(output).unwrap().id()
        );
    }

    recalculate_x11_output_positions(
        &mut state.world,
        state.compositor_scaling,
        state.global_scale,
    );
    update_window_output_offsets(
        output,
        &state.global_output_offset,
        &state.world,
        connection,
    );
}

fn output_position(
    output: Entity,
    origin: &GlobalOutputOffset,
    world: &World,
) -> Option<WindowOutputOffset> {
    let dimensions = world.get::<&OutputDimensions>(output).ok()?;
    if let Ok(pos) = world.get::<&X11OutputPosition>(output) {
        return Some(WindowOutputOffset { x: pos.x, y: pos.y });
    }
    Some(WindowOutputOffset {
        x: dimensions.x.saturating_sub(origin.x.value),
        y: dimensions.y.saturating_sub(origin.y.value),
    })
}

pub(super) fn update_window_output_offsets(
    output: Entity,
    global_output_offset: &GlobalOutputOffset,
    world: &World,
    connection: &mut impl XConnection,
) {
    let Some(new_offset) = output_position(output, global_output_offset, world) else {
        return;
    };

    let mut updated_windows: Vec<x::Window> = vec![];
    let mut query = world.query::<(&x::Window, &mut WindowData, &OnOutput, Option<&SurfaceRole>)>();
    for (_, (window, data, _, role)) in query
        .into_iter()
        .filter(|(_, (_, _, on_output, _))| on_output.0 == output)
    {
        data.update_output_offset(*window, new_offset, role, connection);
        updated_windows.push(*window);
    }
    drop(query);

    // A new popup may not have received wl_surface.enter yet. Its actual
    // xdg parent is not necessarily (or even usually) WM_TRANSIENT_FOR.
    if !updated_windows.is_empty() {
        let mut popup_query = world
            .query::<(&mut WindowData, &mut SurfaceScaleFactor, &SurfaceRole)>()
            .without::<&OnOutput>();
        for (_, (data, scale, role)) in popup_query.iter() {
            let SurfaceRole::Popup(Some(popup)) = role else {
                continue;
            };
            if !updated_windows.contains(&popup.parent) {
                continue;
            }
            data.output_offset = new_offset;
            if let Ok(out_scale) = world.get::<&OutputScaleFactor>(output) {
                scale.0 = out_scale.get();
            }
        }
    }
}

pub(super) fn update_global_output_offset(
    output: Entity,
    global_output_offset: &GlobalOutputOffset,
    world: &World,
    connection: &mut impl XConnection,
) {
    let entity = world.entity(output).unwrap();
    let mut query = entity.query::<(&OutputDimensions, &WlOutput)>();
    let Some((dimensions, server)) = query.get() else {
        return;
    };

    let Some(position) = output_position(output, global_output_offset, world) else {
        return;
    };
    match &dimensions.source {
        OutputDimensionsSource::Wl {
            physical_width,
            physical_height,
            subpixel,
            make,
            model,
            transform,
        } => {
            server.geometry(
                position.x,
                position.y,
                *physical_width,
                *physical_height,
                convert_wenum(*subpixel),
                make.clone(),
                model.clone(),
                convert_wenum(*transform),
            );
        }
        OutputDimensionsSource::Xdg => {
            if let Some(xdg) = entity.get::<&XdgOutputServer>() {
                xdg.logical_position(position.x, position.y);
            }
        }
    }

    server.done();
    drop(query);

    update_window_output_offsets(output, global_output_offset, world, connection);
}

#[derive(Debug)]
pub(super) enum OutputEvent {
    Wl(client::wl_output::Event),
    Xdg(zxdg_output_v1::Event),
}

impl From<client::wl_output::Event> for ObjectEvent {
    fn from(value: client::wl_output::Event) -> Self {
        Self::Output(OutputEvent::Wl(value))
    }
}

impl From<zxdg_output_v1::Event> for ObjectEvent {
    fn from(value: zxdg_output_v1::Event) -> Self {
        Self::Output(OutputEvent::Xdg(value))
    }
}

impl Event for OutputEvent {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let Ok(output) = state.world.entity(target) else {
            return;
        };
        if !output.has::<OutputDimensions>() {
            return;
        }
        match self {
            OutputEvent::Xdg(event) if output.has::<XdgOutputServer>() => {
                Self::xdg_event(event, target, state)
            }
            OutputEvent::Xdg(_) => {}
            OutputEvent::Wl(event) => Self::wl_event(event, target, state),
        }
    }
}

impl OutputEvent {
    fn update_fractional_scale<C: XConnection>(target: Entity, state: &mut ServerState<C>) {
        // Only v3 commits logical size and wl_output mode/transform together.
        // Older xdg.done batches cannot be paired reliably with wl_output.done,
        // so retain their integer output scale instead of mixing generations.
        if (!state.compositor_scaling && state.fractional_scale.is_none())
            || !state
                .world
                .get::<&zxdg_output_v1::ZxdgOutputV1>(target)
                .is_ok_and(|xdg| xdg.version() >= 3)
        {
            return;
        }
        let factor = state
            .world
            .get::<&OutputDimensions>(target)
            .ok()
            .and_then(|dimensions| dimensions.fractional_scale());
        if let Some(factor) = factor
            && update_output_scale(
                state.world.query_one(target).unwrap(),
                OutputScaleFactor::Fractional(factor),
                state.compositor_scaling,
                state.global_scale,
            )
        {
            state.updated_outputs.push(target);
        }
    }

    // Update the advertised size in either event order. Only wl_output.done
    // commits the mode, transform and logical size together for DPI.
    fn sync_xdg_size<C: XConnection>(target: Entity, state: &ServerState<C>) {
        let Ok(dimensions) = state.world.get::<&OutputDimensions>(target) else {
            return;
        };
        let Ok(xdg) = state.world.get::<&XdgOutputServer>(target) else {
            return;
        };
        let (width, height) = dimensions.x11_logical_size(&state.inner);
        if width > 0 && height > 0 {
            xdg.logical_size(width, height);
        }
    }

    fn wl_event<C: XConnection>(
        event: client::wl_output::Event,
        target: Entity,
        state: &mut ServerState<C>,
    ) {
        use client::wl_output::Event;
        match event {
            Event::Geometry {
                x,
                y,
                physical_width,
                physical_height,
                subpixel,
                make,
                model,
                transform,
            } => {
                update_output_offset(
                    target,
                    OutputDimensionsSource::Wl {
                        physical_width,
                        physical_height,
                        subpixel,
                        make: make.clone(),
                        model: model.clone(),
                        transform,
                    },
                    x,
                    y,
                    state,
                );
                let Some(position) =
                    output_position(target, &state.global_output_offset, &state.world)
                else {
                    return;
                };
                let Ok((output, dimensions)) = state
                    .world
                    .query_one_mut::<(&WlOutput, &mut OutputDimensions)>(target)
                else {
                    return;
                };

                output.geometry(
                    position.x,
                    position.y,
                    physical_width,
                    physical_height,
                    convert_wenum(subpixel),
                    make,
                    model,
                    convert_wenum(transform),
                );
                dimensions.rotated_90 = transform.into_result().is_ok_and(|t| {
                    matches!(
                        t,
                        client::wl_output::Transform::_90
                            | client::wl_output::Transform::_270
                            | client::wl_output::Transform::Flipped90
                            | client::wl_output::Transform::Flipped270
                    )
                });
                // A mode without xdg-output is rounded at both output edges.
                if state.compositor_scaling && state.world.get::<&XdgOutputServer>(target).is_err()
                {
                    state.updated_outputs.push(target);
                }
                Self::sync_xdg_size(target, state);
            }
            Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                let Ok(mut query) = state
                    .world
                    .query_one::<(&WlOutput, &mut OutputDimensions)>(target)
                else {
                    return;
                };

                let Some((output, dimensions)) = query.get() else {
                    return;
                };
                let is_current = flags
                    .into_result()
                    .is_ok_and(|f| f.contains(client::wl_output::Mode::Current));
                if is_current {
                    dimensions.physical_mode_width = width;
                    dimensions.physical_mode_height = height;
                    dimensions.refresh = refresh;
                    dimensions.mode_flags = convert_wenum(flags);
                    debug!("{} dimensions: {width}x{height}", output.id());
                }
                let (width, height) = if is_current {
                    dimensions.x11_mode_size(target, &state.inner)
                } else {
                    (width, height)
                };
                output.mode(convert_wenum(flags), width, height, refresh);
                drop(query);
                if is_current {
                    Self::sync_xdg_size(target, state);
                }
            }
            Event::Scale { factor } => {
                if factor <= 0 {
                    return;
                }
                debug!(
                    "{} scale: {factor}",
                    state.world.get::<&WlOutput>(target).unwrap().id()
                );
                if update_output_scale(
                    state.world.query_one(target).unwrap(),
                    OutputScaleFactor::Output(factor),
                    state.compositor_scaling,
                    state.global_scale,
                ) {
                    state.updated_outputs.push(target);
                }
                if state.fractional_scale.is_none() {
                    let send_factor = if state.compositor_scaling { 1 } else { factor };
                    state
                        .world
                        .get::<&WlOutput>(target)
                        .unwrap()
                        .scale(send_factor);
                }
            }
            Event::Name { name } => {
                state
                    .world
                    .get::<&WlOutput>(target)
                    .unwrap()
                    .name(name.clone());
                state.world.insert(target, (OutputName(name),)).unwrap();
            }
            Event::Done => {
                // A surface can overlap several outputs, and its preferred
                // scale need not belong to the last output it entered. Derive
                // global X11 DPI from output geometry, after its atomic batch.
                Self::update_fractional_scale(target, state);
                let Ok((output, xdg)) = state
                    .world
                    .query_one_mut::<(&WlOutput, Option<&XdgOutputServer>)>(target)
                else {
                    return;
                };
                if let Some(xdg) = xdg.filter(|xdg| xdg.version() < 3) {
                    xdg.done();
                }
                output.done();
            }
            _ => simple_event_shunt! {
                state.world.get::<&WlOutput>(target).unwrap(),
                event: client::wl_output::Event => [
                    Description { description },
                ]
            },
        }
    }

    fn xdg_event<C: XConnection>(
        event: zxdg_output_v1::Event,
        target: Entity,
        state: &mut ServerState<C>,
    ) {
        use zxdg_output_v1::Event;

        match event {
            Event::LogicalPosition { x, y } => {
                update_output_offset(target, OutputDimensionsSource::Xdg, x, y, state);
                if state.compositor_scaling {
                    state.updated_outputs.push(target);
                }
                if !state.global_offset_updated
                    && let Some(position) =
                        output_position(target, &state.global_output_offset, &state.world)
                    && let Ok(xdg) = state.world.get::<&XdgOutputServer>(target)
                {
                    xdg.logical_position(position.x, position.y);
                }
            }
            Event::LogicalSize { width, height } => {
                let Ok(mut dimensions) = state.world.get::<&mut OutputDimensions>(target) else {
                    return;
                };
                dimensions.logical_size = Some((width, height));
                drop(dimensions);
                if state.compositor_scaling {
                    state.updated_outputs.push(target);
                }
                Self::sync_xdg_size(target, state);
            }
            _ => simple_event_shunt! {
                state.world.get::<&XdgOutputServer>(target).unwrap(),
                event: zxdg_output_v1::Event => [
                    Done,
                    Name { name },
                    Description { description }
                ]
            },
        }
    }
}

impl Event for wl_drm::client::wl_drm::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let server = state.world.get::<&WlDrmServer>(target).unwrap();
        simple_event_shunt! {
            server, self => [
                Device { name },
                Format { format },
                Authenticated,
                Capabilities { value }
            ]
        }
    }
}

impl Event for c_dmabuf::zwp_linux_buffer_params_v1::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let params = state
            .world
            .query_one_mut::<&mut DmabufParams>(target)
            .unwrap();
        params.pending = false;
        if !params.server.is_alive() {
            if let Self::Created { buffer } = self {
                buffer.destroy();
            }
            params.client.destroy();
            let _ = state.world.despawn(target);
            return;
        }
        let server = params.server.clone();
        match self {
            Self::Created { buffer } => {
                let Some((id, resource)) = from_client::<WlBuffer, _, _>(&buffer, &mut state.inner)
                else {
                    buffer.destroy();
                    server.failed();
                    return;
                };
                server.created(&resource);
                state.world.spawn_at(id, (buffer, resource));
            }
            Self::Failed => server.failed(),
            other => warn!("unhandled dmabuf params event: {other:?}"),
        }
    }
}

impl Event for c_dmabuf::zwp_linux_dmabuf_feedback_v1::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let server = state
            .world
            .get::<&s_dmabuf::zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1>(target)
            .unwrap();
        simple_event_shunt! {
            server, self => [
                Done,
                FormatTable { |fd| fd.as_fd(), size },
                MainDevice { device },
                TrancheDone,
                TrancheTargetDevice { device },
                TrancheFormats { indices },
                TrancheFlags { |flags| convert_wenum(flags) }
            ]
        }
    }
}

impl Event for zwp_relative_pointer_v1::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let server = state.world.get::<&RelativePointerServer>(target).unwrap();
        let pointer_entity = state.world.get::<&PointerEntity>(target).unwrap().0;
        let scale = state
            .world
            .get::<&SurfaceScaleFactor>(pointer_entity)
            .map(|s| s.0)
            .unwrap_or(1.0);

        simple_event_shunt! {
            server, self => [
                RelativeMotion {
                    utime_hi,
                    utime_lo,
                    |dx| dx * scale,
                    |dy| dy * scale,
                    dx_unaccel,
                    dy_unaccel
                }
            ]
        }
    }
}

impl Event for zwp_locked_pointer_v1::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        if matches!(self, Self::Unlocked) {
            dispatch::deactivate_constraint(&mut state.world, target);
        }
        let server = state.world.get::<&LockedPointerServer>(target).unwrap();
        simple_event_shunt! {
            server, self => [
                Locked,
                Unlocked
            ]
        }
    }
}

impl Event for zwp_confined_pointer_v1::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        if matches!(self, Self::Unconfined) {
            dispatch::deactivate_constraint(&mut state.world, target);
        }
        let server = state.world.get::<&ConfinedPointerServer>(target).unwrap();
        simple_event_shunt! {
            server, self => [
                Confined,
                Unconfined
            ]
        }
    }
}

impl Event for zwp_tablet_seat_v2::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        match self {
            Self::TabletAdded { id } => {
                let Some((e, tab)) = from_client::<TabletServer, _, _>(&id, &mut state.inner)
                else {
                    return;
                };
                let seat = state.world.get::<&TabletSeatServer>(target).unwrap();
                seat.tablet_added(&tab);
                drop(seat);
                state.world.spawn_at(e, (tab, id));
            }
            Self::ToolAdded { id } => {
                let Some((e, tool)) = from_client::<TabletToolServer, _, _>(&id, &mut state.inner)
                else {
                    return;
                };
                let seat = state.world.get::<&TabletSeatServer>(target).unwrap();
                seat.tool_added(&tool);
                drop(seat);
                state.world.spawn_at(e, (tool, id));
            }
            Self::PadAdded { id } => {
                let Some((e, pad)) = from_client::<TabletPadServer, _, _>(&id, &mut state.inner)
                else {
                    return;
                };
                let seat = state.world.get::<&TabletSeatServer>(target).unwrap();
                seat.pad_added(&pad);
                drop(seat);
                state.world.spawn_at(e, (pad, id));
            }
            _ => log::warn!("unhandled {}: {self:?}", std::any::type_name::<Self>()),
        }
    }
}

impl Event for zwp_tablet_v2::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let tab = state.world.get::<&TabletServer>(target).unwrap();
        simple_event_shunt! {
            tab, self => [
                Name { name },
                Id { vid, pid },
                Path { path },
                Done,
                Removed
            ]
        }
    }
}

impl Event for zwp_tablet_pad_v2::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let s_surf;
        match self {
            Self::Group { pad_group } => {
                let Some((e, s_group)) =
                    from_client::<TabletPadGroupServer, _, _>(&pad_group, &mut state.inner)
                else {
                    return;
                };
                let pad = state.world.get::<&TabletPadServer>(target).unwrap();
                pad.group(&s_group);
                drop(pad);
                state.world.spawn_at(e, (pad_group, s_group));
            }
            Self::Enter {
                serial,
                tablet,
                surface,
            } => {
                let Some(surface) = surface
                    .data()
                    .copied()
                    .and_then(|key| state.world.get::<&WlSurface>(key).ok())
                else {
                    return;
                };
                let Some(s_tablet) =
                    tablet
                        .data()
                        .and_then(|key: &LateInitObjectKey<TabletClient>| {
                            state.world.get::<&TabletServer>(key.get()).ok()
                        })
                else {
                    return;
                };
                let pad = state.world.get::<&TabletPadServer>(target).unwrap();
                pad.enter(serial, &s_tablet, &surface);
            }
            _ => {
                let pad = state.world.get::<&TabletPadServer>(target).unwrap();
                simple_event_shunt! {
                    pad, self => [
                    Path { path },
                    Buttons { buttons },
                    Done,
                    Button {
                        time,
                        button,
                        |state| convert_wenum(state)
                    },
                    Leave {
                        serial,
                        |surface| {
                            s_surf = surface.data().copied().and_then(|key| state.world.get::<&WlSurface>(key).ok());
                            if let Some(s) = &s_surf { s } else { return; }
                        }
                    },
                    Removed
                    ]
                }
            }
        }
    }
}

impl Event for zwp_tablet_tool_v2::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        match self {
            Self::ProximityIn {
                serial,
                tablet,
                surface,
            } => {
                let mut cmd = CommandBuffer::new();
                {
                    let connection = &mut state.connection;
                    let world = &mut state.inner.world;

                    let Some(mut query) = surface.data().copied().and_then(|key| {
                        world
                            .query_one::<(&WlSurface, &SurfaceScaleFactor, &x::Window)>(key)
                            .ok()
                    }) else {
                        warn!("tablet tool proximity_in failed: stale surface");
                        return;
                    };
                    let s_entity = surface.data().copied().unwrap();
                    let (surface, _, window) = query.get().unwrap();
                    cmd.insert(target, (CurrentSurface::Xwayland(s_entity),));

                    let Some(s_tablet) =
                        tablet
                            .data()
                            .and_then(|key: &LateInitObjectKey<TabletClient>| {
                                world.get::<&TabletServer>(key.get()).ok()
                            })
                    else {
                        warn!("tablet tool proximity_in failed: stale tablet");
                        return;
                    };

                    world
                        .get::<&TabletToolServer>(target)
                        .unwrap()
                        .proximity_in(serial, &s_tablet, surface);

                    connection.raise_to_top(*window);
                }
                cmd.run_on(&mut state.world);
            }
            Self::Motion { x, y } => {
                let scales = state
                    .world
                    .get::<&CurrentSurface>(target)
                    .ok()
                    .and_then(|surf| match &*surf {
                        CurrentSurface::Xwayland(e) => {
                            Some(get_surface_input_scales(&state.world, *e))
                        }
                        _ => None,
                    })
                    .unwrap_or((1.0, 1.0));
                let tool = state.world.get::<&TabletToolServer>(target).unwrap();
                tool.motion(x * scales.0, y * scales.1);
            }
            Self::ProximityOut => {
                let mut cmd = CommandBuffer::new();
                cmd.remove_one::<CurrentSurface>(target);
                {
                    let tool = state.world.get::<&TabletToolServer>(target).unwrap();
                    tool.proximity_out();
                }
                cmd.run_on(&mut state.world);
            }
            other => {
                let tool = state.world.get::<&TabletToolServer>(target).unwrap();
                simple_event_shunt! {
                    tool, other: zwp_tablet_tool_v2::Event => [
                        Type { |tool_type| convert_wenum(tool_type) },
                        HardwareSerial { hardware_serial_hi, hardware_serial_lo },
                        HardwareIdWacom { hardware_id_hi, hardware_id_lo },
                        Capability { |capability| convert_wenum(capability) },
                        Done,
                        Removed,
                        Down { serial },
                        Up,
                        Distance { distance },
                        Pressure { pressure },
                        Tilt { tilt_x, tilt_y },
                        Rotation { degrees },
                        Slider { position },
                        Wheel { degrees, clicks },
                        Button { serial, button, |state| convert_wenum(state) },
                        Frame { time },
                    ]
                }
            }
        }
    }
}

#[must_use]
fn from_client<
    Server: Resource + 'static,
    Client: Proxy + Send + Sync + 'static,
    S: X11Selection + 'static,
>(
    client: &Client,
    state: &mut InnerServerState<S>,
) -> Option<(Entity, Server)>
where
    Client::Event: Send + Into<ObjectEvent>,
    InnerServerState<S>: wayland_server::Dispatch<Server, Entity>,
{
    let Some(obj_key) = client.data::<LateInitObjectKey<Client>>() else {
        warn!("could not initialize Wayland resource without client data");
        return None;
    };
    let entity = state.world.reserve_entity();
    let server = match state
        .client
        .create_resource::<_, _, InnerServerState<S>>(&state.dh, 1, entity)
    {
        Ok(server) => server,
        Err(error) => {
            let _ = state.world.despawn(entity);
            warn!("could not create resource for a closed Wayland client: {error}");
            return None;
        }
    };
    obj_key.init(entity);
    Some((entity, server))
}

impl Event for zwp_tablet_pad_group_v2::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        match self {
            Self::Buttons { buttons } => {
                let group = state.world.get::<&TabletPadGroupServer>(target).unwrap();
                group.buttons(buttons)
            }
            Self::Ring { ring } => {
                let Some((e, s_ring)) =
                    from_client::<TabletPadRingServer, _, _>(&ring, &mut state.inner)
                else {
                    return;
                };
                let group = state.world.get::<&TabletPadGroupServer>(target).unwrap();
                group.ring(&s_ring);
                drop(group);
                state.world.spawn_at(e, (s_ring, ring));
            }
            Self::Strip { strip } => {
                let Some((e, s_strip)) =
                    from_client::<TabletPadStripServer, _, _>(&strip, &mut state.inner)
                else {
                    return;
                };
                let group = state.world.get::<&TabletPadGroupServer>(target).unwrap();
                group.strip(&s_strip);
                drop(group);
                state.world.spawn_at(e, (s_strip, strip));
            }
            Self::Modes { modes } => {
                let group = state.world.get::<&TabletPadGroupServer>(target).unwrap();
                group.modes(modes)
            }
            Self::ModeSwitch { time, serial, mode } => {
                let group = state.world.get::<&TabletPadGroupServer>(target).unwrap();
                group.mode_switch(time, serial, mode)
            }
            Self::Done => {
                let group = state.world.get::<&TabletPadGroupServer>(target).unwrap();
                group.done()
            }
            _ => log::warn!(
                "unhandled {} event: {self:?}",
                std::any::type_name::<Self>()
            ),
        }
    }
}

impl Event for zwp_tablet_pad_ring_v2::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let ring = state.world.get::<&TabletPadRingServer>(target).unwrap();
        simple_event_shunt! {
            ring, self => [
                Source { |source| convert_wenum(source) },
                Angle { degrees },
                Stop,
                Frame { time }
            ]
        }
    }
}

impl Event for zwp_tablet_pad_strip_v2::Event {
    fn handle<C: XConnection>(self, target: Entity, state: &mut ServerState<C>) {
        let strip = state.world.get::<&TabletPadStripServer>(target).unwrap();
        simple_event_shunt! {
            strip, self => [
                Source { |source| convert_wenum(source) },
                Position { position },
                Stop,
                Frame { time }
            ]
        }
    }
}
