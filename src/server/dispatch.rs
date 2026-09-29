use super::*;
use cursor_shape::{PointerCursor, SentCursor};
use hecs::{CommandBuffer, DynamicBundle};
use log::{debug, error, trace, warn};
use std::sync::{Arc, OnceLock};
use wayland_client::globals::Global;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::WpCursorShapeDeviceV1;
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1,
        linux_dmabuf::zv1::{client as c_dmabuf, server as s_dmabuf},
        linux_drm_syncobj::v1::{client as c_sync, server as s_sync},
        pointer_constraints::zv1::{
            client::zwp_confined_pointer_v1::ZwpConfinedPointerV1 as ConfinedPointerClient,
            client::zwp_locked_pointer_v1::ZwpLockedPointerV1 as LockedPointerClient,
            client::zwp_pointer_constraints_v1::ZwpPointerConstraintsV1 as PointerConstraintsClient,
            server::{
                zwp_confined_pointer_v1::{
                    self as cp, ZwpConfinedPointerV1 as ConfinedPointerServer,
                },
                zwp_locked_pointer_v1::{self as lp, ZwpLockedPointerV1 as LockedPointerServer},
                zwp_pointer_constraints_v1::{
                    self as pc, ZwpPointerConstraintsV1 as PointerConstraintsServer,
                },
            },
        },
        relative_pointer::zv1::{
            client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1 as RelativePointerManClient,
            client::zwp_relative_pointer_v1::ZwpRelativePointerV1 as RelativePointerClient,
            server::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1 as RelativePointerManServer,
            server::zwp_relative_pointer_v1::ZwpRelativePointerV1 as RelativePointerServer,
        },
        tablet::zv2::{client as c_tablet, server as s_tablet},
        viewporter::client::wp_viewport::WpViewport,
    },
    xdg::xdg_output::zv1::{
        client::zxdg_output_manager_v1::ZxdgOutputManagerV1 as OutputManClient,
        client::zxdg_output_v1::ZxdgOutputV1 as XdgOutputClient,
        server::{
            zxdg_output_manager_v1::{
                self as s_output_man, ZxdgOutputManagerV1 as OutputManServer,
            },
            zxdg_output_v1::{self as s_xdgo, ZxdgOutputV1 as XdgOutputServer},
        },
    },
    xwayland::shell::v1::server::{
        xwayland_shell_v1::{self, XwaylandShellV1},
        xwayland_surface_v1::{self, XwaylandSurfaceV1},
    },
};
use wayland_server::{
    Dispatch, DisplayHandle, GlobalDispatch, Resource,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_keyboard::WlKeyboard,
        wl_output::WlOutput,
        wl_pointer::WlPointer,
        wl_region::{self, WlRegion},
        wl_seat::WlSeat,
        wl_shm::WlShm,
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
        wl_touch::WlTouch,
    },
};

/// The cursor surface last set on a pointer or tablet tool, so a scale change
/// cannot restore a hidden or replaced cursor.
struct CurrentCursor(Option<Entity>);

/// The last frame callback Xwayland asked for on a cursor surface.
struct CursorFrame {
    callback: WlCallback,
    /// Whether the compositor was asked for the callback too.
    forwarded: bool,
}

impl<S: X11Selection> InnerServerState<S> {
    /// Record that Xwayland uses `surface` as a cursor image and return the
    /// hotspot to forward, in logical coordinates.
    ///
    /// The image is not attached yet (Xwayland attaches it right after
    /// `set_cursor`), so this uses the factor the surface's last image needed;
    /// `WlSurface::Commit` corrects it once the new image's size is known.
    fn mark_cursor_surface(
        &mut self,
        surface: Option<Entity>,
        owner: Entity,
        serial: u32,
        hotspot: (i32, i32),
    ) -> (i32, i32) {
        self.world
            .insert_one(owner, CurrentCursor(surface))
            .unwrap();
        let Some(surface) = surface else {
            return hotspot;
        };
        if let Ok(mut cursor) = self.world.get::<&mut event::CursorSurface>(surface) {
            cursor.owner = owner;
            cursor.serial = serial;
            cursor.hotspot = hotspot;
            return cursor.logical_hotspot();
        }
        let cursor = event::CursorSurface {
            size: None,
            owner,
            serial,
            hotspot,
            factor: self.global_scale,
        };
        self.world.insert_one(surface, cursor).unwrap();
        cursor.logical_hotspot()
    }

    pub(crate) fn supports_cursor_shapes(&self) -> bool {
        self.cursor_shape_manager.is_some()
    }

    /// Record the name of the X cursor now displayed (from XFixes) and resend
    /// the cursor of every pointer whose shape/image choice it changes.
    pub(crate) fn set_x_cursor_name(&mut self, name: Option<&str>) {
        let shape = name.and_then(cursor_shape::shape_for_x_cursor_name);
        debug!("x cursor name {name:?} -> shape {shape:?}");
        if shape == self.x_cursor_shape {
            return;
        }
        self.x_cursor_shape = shape;
        let pointers: Vec<Entity> = self
            .world
            .query::<&PointerCursor>()
            .iter()
            .map(|(entity, _)| entity)
            .collect();
        for pointer in pointers {
            self.apply_pointer_cursor(pointer);
        }
    }

    /// Send the compositor what the X cursor of `pointer` should look like: a
    /// cursor shape when the displayed X cursor has a known name and the
    /// compositor supports shapes, otherwise Xwayland's image.
    fn apply_pointer_cursor(&self, pointer: Entity) {
        let Ok(mut cursor) = self.world.get::<&mut PointerCursor>(pointer) else {
            return;
        };
        let device = self.world.get::<&WpCursorShapeDeviceV1>(pointer).ok();
        let wanted = cursor.wanted(self.x_cursor_shape, device.is_some());
        if cursor.sent == Some((cursor.serial, wanted)) {
            return;
        }
        let Ok(c_pointer) = self.world.get::<&client::wl_pointer::WlPointer>(pointer) else {
            return;
        };
        match wanted {
            SentCursor::Hidden => c_pointer.set_cursor(cursor.serial, None, 0, 0),
            SentCursor::Shape(shape) => device.unwrap().set_shape(cursor.serial, shape),
            SentCursor::Image { surface, hotspot } => {
                let Ok(c_surface) = self.world.get::<&client::wl_surface::WlSurface>(surface)
                else {
                    return;
                };
                c_pointer.set_cursor(cursor.serial, Some(&c_surface), hotspot.0, hotspot.1);
            }
        }
        cursor.sent = Some((cursor.serial, wanted));
    }

    /// Whether a cursor shape is shown in place of the image on `surface`.
    fn shape_replaces(&self, surface: Entity) -> bool {
        self.world
            .query::<&PointerCursor>()
            .iter()
            .any(|(_, cursor)| {
                cursor.surface == Some(surface)
                    && matches!(cursor.sent, Some((_, SentCursor::Shape(_))))
            })
    }

    /// Xwayland sends no new cursor image until the frame callback of the last
    /// one is done, and the compositor does not draw the image while a shape is
    /// shown. Answer for it, or the surface would still hold an old cursor when
    /// the image is needed again.
    pub(super) fn finish_replaced_cursor_frames(&mut self) {
        let surfaces: Vec<Entity> = self
            .world
            .query::<&CursorFrame>()
            .iter()
            .filter(|(surface, frame)| !frame.forwarded || self.shape_replaces(*surface))
            .map(|(surface, _)| surface)
            .collect();
        for surface in surfaces {
            let frame = self.world.remove_one::<CursorFrame>(surface).unwrap();
            // Milliseconds from any base, wrapping.
            let time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |time| time.as_millis() as u32);
            frame.callback.done(time);
        }
    }

    /// Xwayland need not resend a stationary cursor when the X11 scale changes.
    pub(super) fn rescale_cursors(&self) {
        for (surface, (cursor, client)) in self
            .world
            .query::<(&mut event::CursorSurface, &client::wl_surface::WlSurface)>()
            .iter()
        {
            if cursor.size.is_none() {
                continue;
            }
            let factor = cursor.image_factor(self.global_scale);
            if cursor.factor != factor {
                self.update_cursor_image(surface, cursor, factor);
                client.commit();
            }
        }
    }

    /// A new image and a change of X11 scale both affect the viewport and hotspot.
    fn update_cursor_image(&self, surface: Entity, cursor: &mut event::CursorSurface, factor: f64) {
        let sent_hotspot = cursor.logical_hotspot();
        cursor.factor = factor;
        let viewport = self.world.get::<&WpViewport>(surface).unwrap();
        let (width, height) = cursor.destination();
        viewport.set_destination(width, height);

        let hotspot = cursor.logical_hotspot();
        let is_current = self
            .world
            .get::<&CurrentCursor>(cursor.owner)
            .is_ok_and(|current| current.0 == Some(surface));
        if hotspot == sent_hotspot || !is_current {
            return;
        }
        if let Ok(mut current) = self.world.get::<&mut PointerCursor>(cursor.owner) {
            current.hotspot = hotspot;
            drop(current);
            self.apply_pointer_cursor(cursor.owner);
        } else if let Ok(tool) = self
            .world
            .get::<&c_tablet::zwp_tablet_tool_v2::ZwpTabletToolV2>(cursor.owner)
        {
            let c_surface = self
                .world
                .get::<&client::wl_surface::WlSurface>(surface)
                .unwrap();
            tool.set_cursor(cursor.serial, Some(&c_surface), hotspot.0, hotspot.1);
        }
    }
}

// noop
impl<S: X11Selection> Dispatch<WlCallback, ()> for InnerServerState<S> {
    fn request(
        _: &mut Self,
        _: &wayland_server::Client,
        _: &WlCallback,
        _: <WlCallback as Resource>::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        unreachable!();
    }
}

impl<S: X11Selection> Dispatch<WlSurface, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlSurface,
        request: <WlSurface as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let data = state.world.entity(*entity).unwrap();
        let configured = data
            .get::<&SurfaceRole>()
            .as_deref()
            .and_then(|role| role.xdg())
            .is_none_or(|xdg| xdg.configured);
        let client = data.get::<&client::wl_surface::WlSurface>().unwrap();

        let mut cmd = CommandBuffer::new();

        match request {
            Request::<WlSurface>::Attach { buffer, x, y } => {
                if buffer.is_none() {
                    trace!("xwayland attached null buffer to {client:?}");
                }
                if let Some(mut cursor) = data.get::<&mut event::CursorSurface>() {
                    cursor.size = buffer.as_ref().and_then(|buffer| {
                        let key: Entity = buffer.data().copied()?;
                        state.world.get::<&event::BufferSize>(key).ok().map(|s| *s)
                    });
                }
                let buffer = buffer.as_ref().map(|b| {
                    let entity: Entity = b.data().copied().unwrap();
                    state
                        .world
                        .get::<&client::wl_buffer::WlBuffer>(entity)
                        .unwrap()
                });

                if configured {
                    client.attach(buffer.as_deref(), x, y);
                } else {
                    let buffer = buffer.as_deref().cloned();
                    cmd.insert(*entity, (SurfaceAttach { buffer, x, y },));
                }
            }
            Request::<WlSurface>::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                if configured {
                    client.damage_buffer(x, y, width, height);
                }
            }
            Request::<WlSurface>::Frame { callback } => {
                let cb = data_init.init(callback, ());
                let mut forward = true;
                if data.has::<event::CursorSurface>() {
                    if let Some(last) = data.get::<&CursorFrame>()
                        && !last.forwarded
                    {
                        // Xwayland has dropped it, but its id is still in use.
                        last.callback.done(0);
                    }
                    forward = !state.shape_replaces(*entity);
                    let frame = CursorFrame {
                        callback: cb.clone(),
                        forwarded: forward,
                    };
                    cmd.insert_one(*entity, frame);
                }
                if !forward {
                    // Done in `finish_replaced_cursor_frames`.
                } else if configured {
                    client.frame(&state.qh, cb);
                } else {
                    cmd.insert(*entity, (cb,));
                }
            }
            Request::<WlSurface>::Commit => {
                // Satellite also commits on its own. Only Xwayland may promote pending input.
                if let Some(mut pending) = data.get::<&mut PendingInputRegion>() {
                    if let Some(ops) = pending.0.take() {
                        let active = state.scaled_region(*entity, Some(ops));
                        client.set_input_region(active.scaled().as_ref().map(|r| &r.0));
                        cmd.insert_one(*entity, active);
                    } else {
                        client.set_input_region(None);
                        cmd.remove_one::<ScaledRegion>(*entity);
                    }
                    cmd.remove_one::<PendingInputRegion>(*entity);
                }
                for (id, constraint) in state.world.query::<&mut ConstraintSurface>().iter() {
                    if constraint.surface == *entity {
                        constraint.commit(&state.world, id);
                    }
                }
                if configured {
                    if let Some(mut cursor) = data.get::<&mut event::CursorSurface>() {
                        let factor = cursor.image_factor(state.global_scale);
                        state.update_cursor_image(*entity, &mut cursor, factor);
                    }
                    client.commit();
                }
            }
            Request::<WlSurface>::Destroy => {
                for (_, (touch, focus)) in state.world.query::<(&WlTouch, &mut TouchFocus)>().iter()
                {
                    focus.surface_destroyed(*entity, touch);
                }
                if !data.has::<x::Window>() {
                    cmd.despawn(*entity);
                }

                let mut query = data.query::<(&WpViewport, Option<&WpFractionalScaleV1>)>();
                let (viewport, fractional) = query.get().unwrap();
                viewport.destroy();
                // The output anchor belongs to this surface, like the
                // EnteredOutputs the bundle takes with it. A window keeps its
                // entity after its surface is destroyed and rootless Xwayland
                // maps it again with a new surface, which set_serial hands
                // the window's components; an anchor carried over would pass
                // the sticky-anchor check in Enter for an output the new
                // surface never entered, and the window would never
                // re-anchor to the output it is really on.
                //
                // Popups keep theirs. Their X position is the one the client
                // chose relative to the parent, and create_popup hands them
                // the parent's offset without an anchor, so re-anchoring one
                // in Enter moves its X window by the difference between its
                // output and the parent's. Keeping the anchor limits that to
                // the first time a reused menu or tooltip opens, as before.
                let is_popup = data
                    .get::<&WindowData>()
                    .is_some_and(|win| win.attrs.role.is_popup());
                if !is_popup {
                    cmd.remove_one::<event::OnOutput>(*entity);
                }
                if let Some(f) = fractional {
                    f.destroy();
                    cmd.remove_one::<WpFractionalScaleV1>(*entity);
                }

                cmd.remove_one::<ScaledRegion>(*entity);
                cmd.remove_one::<PendingInputRegion>(*entity);
                for (id, constraint) in state.world.query::<&ConstraintSurface>().iter() {
                    if constraint.surface == *entity {
                        cmd.remove_one::<ConstraintSurface>(id);
                    }
                }

                if let Some(mut role) = data.get::<&mut SurfaceRole>() {
                    role.destroy();
                }
                cmd.remove_one::<SurfaceRole>(*entity);

                client.destroy();

                debug!(
                    "deleting (surface {:?})",
                    data.get::<&WlSurface>().unwrap().id().protocol_id()
                );

                cmd.remove::<event::SurfaceBundle>(*entity);
            }
            Request::<WlSurface>::SetBufferScale { scale } => {
                client.set_buffer_scale(scale);
            }
            Request::<WlSurface>::SetInputRegion { region } => {
                cmd.insert_one(*entity, PendingInputRegion(region.as_ref().map(region_ops)));
            }
            other => warn!("unhandled surface request: {other:?}"),
        }

        drop(client);

        cmd.run_on(&mut state.world);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegionOp {
    Add {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    Subtract {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
}

#[derive(Default)]
struct RegionData {
    ops: std::sync::Mutex<RegionOps>,
}

// Detailed alpha masks can span thousands of scanlines. Keep a per-region
// budget, but do not silently forward a prefix that may omit later holes.
const MAX_REGION_OPS: usize = 65_536;

#[derive(Default)]
struct RegionOps {
    snapshot: Arc<Vec<RegionOp>>,
    overflow: bool,
}

impl RegionOps {
    fn push(&mut self, op: RegionOp) {
        if self.overflow {
            return;
        }
        if self.snapshot.len() == MAX_REGION_OPS {
            warn!("region exceeds {MAX_REGION_OPS} operations; using an empty input region");
            self.overflow = true;
            self.snapshot = Arc::default();
            return;
        }
        Arc::make_mut(&mut self.snapshot).push(op);
    }
}

#[test]
fn input_region_budget_keeps_large_shapes_and_never_forwards_a_partial_mask() {
    let mut ops = RegionOps::default();
    let limit = 65_536;
    let row = |y| RegionOp::Add {
        x: y % 2,
        y,
        width: 1,
        height: 1,
    };
    for i in 0..limit {
        ops.push(row(i));
    }
    let previous = ops.snapshot.clone();
    assert_eq!(previous[4096], row(4096));
    assert_eq!(previous.len(), 65_536);
    ops.push(RegionOp::Subtract {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    });
    ops.push(row(2));
    assert!(ops.overflow);
    assert!(ops.snapshot.is_empty());
    assert_eq!(previous.len(), 65_536);
}

type RegionSnapshot = Arc<Vec<RegionOp>>;

struct PendingInputRegion(Option<RegionSnapshot>);

// Keep a snapshot even when the caller edits or destroys the wl_region before commit.
fn region_ops(region: &WlRegion) -> RegionSnapshot {
    region
        .data::<RegionData>()
        .unwrap()
        .ops
        .lock()
        .unwrap()
        .snapshot
        .clone()
}

// The compositor copies a region on receipt of the request.
struct ClientRegion(client::wl_region::WlRegion);

impl Drop for ClientRegion {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

fn region_scale(world: &hecs::World, entity: Entity, compositor_scaling: bool) -> (f64, f64) {
    let (x, y) = if compositor_scaling {
        event::get_surface_input_scales(world, entity)
    } else {
        world
            .get::<&SurfaceScaleFactor>(entity)
            .map(|s| (s.0, s.0))
            .unwrap_or((1.0, 1.0))
    };
    let valid = |s: f64| if s.is_finite() && s > 0.0 { s } else { 1.0 };
    (valid(x), valid(y))
}

fn scale_region(
    compositor: &client::wl_compositor::WlCompositor,
    qh: &QueueHandle<MyWorld>,
    ops: &[RegionOp],
    (sx, sy): (f64, f64),
) -> ClientRegion {
    let region = compositor.create_region(qh, ());
    for &op in ops {
        let (RegionOp::Add {
            x,
            y,
            width,
            height,
        }
        | RegionOp::Subtract {
            x,
            y,
            width,
            height,
        }) = op;
        let left = (x as f64 / sx).round() as i32;
        let top = (y as f64 / sy).round() as i32;
        let right = ((x as f64 + width as f64) / sx).round() as i32;
        let bottom = ((y as f64 + height as f64) / sy).round() as i32;
        let w = right.saturating_sub(left);
        let h = bottom.saturating_sub(top);
        if w > 0 && h > 0 {
            match op {
                RegionOp::Add { .. } => region.add(left, top, w, h),
                RegionOp::Subtract { .. } => region.subtract(left, top, w, h),
            }
        }
    }
    ClientRegion(region)
}

struct ScaledRegion {
    compositor: client::wl_compositor::WlCompositor,
    qh: QueueHandle<MyWorld>,
    compositor_scaling: bool,
    ops: Option<RegionSnapshot>,
    applied_scale: (f64, f64),
}

impl ScaledRegion {
    fn scaled(&self) -> Option<ClientRegion> {
        Some(scale_region(
            &self.compositor,
            &self.qh,
            self.ops.as_ref()?,
            self.applied_scale,
        ))
    }

    fn rescale(&mut self, world: &hecs::World, entity: Entity) -> bool {
        let scale = region_scale(world, entity, self.compositor_scaling);
        if self.applied_scale == scale {
            return false;
        }
        self.applied_scale = scale;
        true
    }
}

pub(super) fn refresh_input_region(world: &hecs::World, entity: Entity) {
    let mut needs_commit = false;
    if let Ok(mut active) = world.get::<&mut ScaledRegion>(entity)
        && let Ok(surface) = world.get::<&client::wl_surface::WlSurface>(entity)
        && active.rescale(world, entity)
        && let Some(region) = active.scaled()
    {
        surface.set_input_region(Some(&region.0));
        needs_commit = !active.compositor_scaling;
    }

    // Pointer constraints copy their regions separately from the input mask.
    for (id, constraint) in world.query::<&mut ConstraintSurface>().iter() {
        if constraint.surface == entity && constraint.region.rescale(world, entity) {
            constraint.apply(world, id, constraint.region.ops.is_some(), constraint.hint);
            // Compositor scaling already commits each changed viewport.
            needs_commit |= !constraint.region.compositor_scaling
                && (constraint.region.ops.is_some() || constraint.hint.is_some());
        }
    }
    if needs_commit && let Ok(surface) = world.get::<&client::wl_surface::WlSurface>(entity) {
        surface.commit();
    }
}

impl<S: X11Selection> InnerServerState<S> {
    fn scaled_region(&self, entity: Entity, ops: Option<RegionSnapshot>) -> ScaledRegion {
        ScaledRegion {
            compositor: self.compositor.clone(),
            qh: self.qh.clone(),
            compositor_scaling: self.compositor_scaling,
            ops,
            applied_scale: region_scale(&self.world, entity, self.compositor_scaling),
        }
    }
}

impl<S: X11Selection> Dispatch<WlRegion, RegionData> for InnerServerState<S> {
    fn request(
        _: &mut Self,
        _: &wayland_server::Client,
        _: &WlRegion,
        request: <WlRegion as Resource>::Request,
        data: &RegionData,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let op = match request {
            wl_region::Request::Add {
                x,
                y,
                width,
                height,
            } => RegionOp::Add {
                x,
                y,
                width,
                height,
            },
            wl_region::Request::Subtract {
                x,
                y,
                width,
                height,
            } => RegionOp::Subtract {
                x,
                y,
                width,
                height,
            },
            _ => return,
        };
        data.ops.lock().unwrap().push(op);
    }
}

impl<S: X11Selection>
    Dispatch<WlCompositor, ClientGlobalWrapper<client::wl_compositor::WlCompositor>>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlCompositor,
        request: <WlCompositor as wayland_server::Resource>::Request,
        client: &ClientGlobalWrapper<client::wl_compositor::WlCompositor>,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            Request::<WlCompositor>::CreateSurface { id } => {
                let entity = state.world.reserve_entity();
                let client = client.create_surface(&state.qh, entity);
                let server = data_init.init(id, entity);
                debug!("new surface ({})", server.id());
                let viewport = state.viewporter.get_viewport(&client, &state.qh, ());
                let fractional = state
                    .fractional_scale
                    .as_ref()
                    .map(|f| f.get_fractional_scale(&client, &state.qh, entity));

                state.world.spawn_at(
                    entity,
                    event::SurfaceBundle {
                        client,
                        server,
                        viewport,
                        scale: SurfaceScaleFactor(state.global_scale),
                        entered_outputs: event::EnteredOutputs::default(),
                    },
                );
                if let Some(f) = fractional {
                    state.world.insert(entity, (f,)).unwrap();
                }
            }
            Request::<WlCompositor>::CreateRegion { id } => {
                let region_data = RegionData::default();
                data_init.init(id, region_data);
            }
            other => {
                warn!("unhandled wlcompositor request: {other:?}");
            }
        }
    }
}

impl<S: X11Selection> Dispatch<WlBuffer, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlBuffer,
        request: <WlBuffer as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        assert!(matches!(request, Request::<WlBuffer>::Destroy));

        state
            .world
            .get::<&client::wl_buffer::WlBuffer>(*entity)
            .unwrap()
            .destroy();
        state.world.despawn(*entity).unwrap();
    }
}

impl<S: X11Selection> Dispatch<WlShmPool, client::wl_shm_pool::WlShmPool> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlShmPool,
        request: <WlShmPool as Resource>::Request,
        c_pool: &client::wl_shm_pool::WlShmPool,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            Request::<WlShmPool>::CreateBuffer {
                id,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                let entity = state.world.reserve_entity();
                let client = c_pool.create_buffer(
                    offset,
                    width,
                    height,
                    stride,
                    convert_wenum(format),
                    &state.qh,
                    entity,
                );
                let server = data_init.init(id, entity);
                state.world.spawn_at(
                    entity,
                    (client, server, event::BufferSize { width, height }),
                );
            }
            Request::<WlShmPool>::Resize { size } => {
                c_pool.resize(size);
            }
            Request::<WlShmPool>::Destroy => {
                c_pool.destroy();
                state.queue.flush().unwrap();
            }
            other => warn!("unhandled shmpool request: {other:?}"),
        }
    }
}

impl<S: X11Selection> Dispatch<WlShm, ClientGlobalWrapper<client::wl_shm::WlShm>>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlShm,
        request: <WlShm as Resource>::Request,
        client: &ClientGlobalWrapper<client::wl_shm::WlShm>,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            Request::<WlShm>::CreatePool { id, fd, size } => {
                let c_pool = client.create_pool(fd.as_fd(), size, &state.qh, ());
                data_init.init(id, c_pool);
            }
            other => {
                warn!("unhandled shm pool  request: {other:?}");
            }
        }
    }
}

impl<S: X11Selection> Dispatch<WlPointer, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlPointer,
        request: <WlPointer as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            Request::<WlPointer>::SetCursor {
                serial,
                hotspot_x,
                hotspot_y,
                surface,
            } => {
                let surf_key: Option<Entity> = surface.and_then(|s| s.data().copied());
                let hotspot =
                    state.mark_cursor_surface(surf_key, *entity, serial, (hotspot_x, hotspot_y));
                let sent = state
                    .world
                    .get::<&PointerCursor>(*entity)
                    .ok()
                    .and_then(|cursor| cursor.sent);
                state
                    .world
                    .insert_one(
                        *entity,
                        PointerCursor {
                            serial,
                            surface: surf_key,
                            hotspot,
                            sent,
                        },
                    )
                    .unwrap();
                state.apply_pointer_cursor(*entity);
            }
            Request::<WlPointer>::Release => {
                if let Ok(device) = state.world.remove_one::<WpCursorShapeDeviceV1>(*entity) {
                    device.destroy();
                }
                let _ = state
                    .world
                    .remove::<(CurrentCursor, PointerCursor)>(*entity);
                let (client, _) = state
                    .world
                    .remove::<(client::wl_pointer::WlPointer, WlPointer)>(*entity)
                    .unwrap();
                client.release();
            }
            _ => warn!("unhandled cursor request: {request:?}"),
        }
    }
}

impl<S: X11Selection> Dispatch<WlKeyboard, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlKeyboard,
        request: <WlKeyboard as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            Request::<WlKeyboard>::Release => {
                let (client, _) = state
                    .world
                    .remove::<(client::wl_keyboard::WlKeyboard, WlKeyboard)>(*entity)
                    .unwrap();
                client.release();
            }
            _ => unreachable!(),
        }
    }
}

impl<S: X11Selection> Dispatch<WlTouch, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlTouch,
        request: <WlTouch as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            Request::<WlTouch>::Release => {
                if let Ok(client) = state.world.get::<&client::wl_touch::WlTouch>(*entity) {
                    client.release();
                }
                let _ = state.world.despawn(*entity);
            }
            _ => unreachable!(),
        }
    }
}

impl<S: X11Selection> Dispatch<WlSeat, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlSeat,
        request: <WlSeat as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            Request::<WlSeat>::GetPointer { id } => {
                let client = {
                    state
                        .world
                        .get::<&client::wl_seat::WlSeat>(*entity)
                        .unwrap()
                        .get_pointer(&state.qh, *entity)
                };
                let shape_device = state
                    .cursor_shape_manager
                    .as_ref()
                    .map(|manager| manager.get_pointer(&client, &state.qh, ()));
                let server = data_init.init(id, *entity);
                state.world.insert(*entity, (client, server)).unwrap();
                if let Some(device) = shape_device {
                    state.world.insert_one(*entity, device).unwrap();
                }
            }
            Request::<WlSeat>::GetKeyboard { id } => {
                let client = {
                    state
                        .world
                        .get::<&client::wl_seat::WlSeat>(*entity)
                        .unwrap()
                        .get_keyboard(&state.qh, *entity)
                };
                let server = data_init.init(id, *entity);
                state.world.insert(*entity, (client, server)).unwrap();
            }
            Request::<WlSeat>::GetTouch { id } => {
                let key = state.world.reserve_entity();
                let seat = (*state
                    .world
                    .get::<&client::wl_seat::WlSeat>(*entity)
                    .unwrap())
                .clone();
                let client = seat.get_touch(&state.qh, key);
                let server = data_init.init(id, key);
                state
                    .world
                    .spawn_at(key, (client, server, TouchFocus::new(seat)));
            }
            other => warn!("unhandled seat request: {other:?}"),
        }
    }
}

macro_rules! only_destroy_request_impl {
    ($server:ty, $client:ty) => {
        impl<S: X11Selection> Dispatch<$server, Entity> for InnerServerState<S> {
            fn request(
                state: &mut Self,
                _: &Client,
                _: &$server,
                request: <$server as Resource>::Request,
                entity: &Entity,
                _: &DisplayHandle,
                _: &mut wayland_server::DataInit<'_, Self>,
            ) {
                if !matches!(request, <$server as Resource>::Request::Destroy) {
                    warn!(
                        "unrecognized {} request: {:?}",
                        stringify!($server),
                        request
                    );
                    return;
                }

                state.world.get::<&$client>(*entity).unwrap().destroy();
                state.world.despawn(*entity).unwrap();
            }
        }
    };
}

only_destroy_request_impl!(RelativePointerServer, RelativePointerClient);

impl<S: X11Selection>
    Dispatch<RelativePointerManServer, ClientGlobalWrapper<RelativePointerManClient>>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &RelativePointerManServer,
        request: <RelativePointerManServer as Resource>::Request,
        client: &ClientGlobalWrapper<RelativePointerManClient>,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            Request::<RelativePointerManServer>::GetRelativePointer { id, pointer } => {
                let pointer_entity: Entity = pointer.data().copied().unwrap();
                let entity = state.world.reserve_entity();
                let client = {
                    let client_pointer = state
                        .world
                        .get::<&client::wl_pointer::WlPointer>(pointer_entity)
                        .unwrap();

                    client.get_relative_pointer(&client_pointer, &state.qh, entity)
                };
                let server = data_init.init(id, entity);
                state
                    .world
                    .spawn_at(entity, (server, client, PointerEntity(pointer_entity)));
            }
            _ => warn!("unhandled relative pointer request: {request:?}"),
        }
    }
}

impl<S: X11Selection> Dispatch<WlOutput, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlOutput,
        request: <WlOutput as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            wayland_server::protocol::wl_output::Request::Release => {
                state.detach_output(*entity);
                let (client, _) = state
                    .world
                    .remove::<(client::wl_output::WlOutput, WlOutput)>(*entity)
                    .unwrap();
                client.release();
                // xdg_output has its own destroy request and may outlive wl_output.
                if state.world.get::<&XdgOutputClient>(*entity).is_err() {
                    state.world.despawn(*entity).unwrap();
                }
            }
            _ => warn!("unhandled output request {request:?}"),
        }
    }
}

impl<S: X11Selection>
    Dispatch<s_dmabuf::zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, Entity>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &s_dmabuf::zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        request: <s_dmabuf::zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1 as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use s_dmabuf::zwp_linux_dmabuf_feedback_v1::Request::*;
        match request {
            Destroy => {
                state
                    .world
                    .get::<&c_dmabuf::zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1>(
                        *entity,
                    )
                    .unwrap()
                    .destroy();
                state.world.despawn(*entity).unwrap();
            }
            _ => unreachable!(),
        }
    }
}

impl<S: X11Selection> Dispatch<s_dmabuf::zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, Entity>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &s_dmabuf::zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        request: <s_dmabuf::zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1 as Resource>::Request,
        key: &Entity,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use s_dmabuf::zwp_linux_buffer_params_v1::Request::*;
        let params = state
            .world
            .query_one_mut::<&mut DmabufParams>(*key)
            .unwrap();
        let c_params = &params.client;
        match request {
            Create {
                width,
                height,
                format,
                flags,
            } => {
                params.pending = true;
                c_params.create(width, height, format, convert_wenum(flags));
            }
            CreateImmed {
                buffer_id,
                width,
                height,
                format,
                flags,
            } => {
                let c_params = c_params.clone();
                let entity = state.world.reserve_entity();
                let client = c_params.create_immed(
                    width,
                    height,
                    format,
                    convert_wenum(flags),
                    &state.qh,
                    entity,
                );
                let server = data_init.init(buffer_id, entity);
                state.world.spawn_at(entity, (client, server));
            }
            Add {
                fd,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            } => {
                c_params.add(
                    fd.as_fd(),
                    plane_idx,
                    offset,
                    stride,
                    modifier_hi,
                    modifier_lo,
                );
            }
            Destroy => {}
            _ => warn!("unhandled params request: {request:?}"),
        }
    }

    fn destroyed(
        state: &mut Self,
        _: wayland_server::backend::ClientId,
        _: &s_dmabuf::zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        key: &Entity,
    ) {
        // Keep the proxy until we can release any buffer created after teardown.
        if let Ok(params) = state.world.query_one_mut::<&DmabufParams>(*key)
            && !params.pending
        {
            params.client.destroy();
            let _ = state.world.despawn(*key);
        }
    }
}

impl<S: X11Selection>
    Dispatch<
        s_dmabuf::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        ClientGlobalWrapper<c_dmabuf::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    > for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &s_dmabuf::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        request: <s_dmabuf::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 as Resource>::Request,
        client: &ClientGlobalWrapper<c_dmabuf::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use s_dmabuf::zwp_linux_dmabuf_v1::Request::*;
        match request {
            Destroy => {
                client.destroy();
            }
            CreateParams { params_id } => {
                let key = state.world.reserve_entity();
                let params = DmabufParams {
                    client: client.create_params(&state.qh, key),
                    server: data_init.init(params_id, key),
                    pending: false,
                };
                state.world.spawn_at(key, (params,));
            }
            GetDefaultFeedback { id } => {
                let entity = state.world.reserve_entity();
                let client = client.get_default_feedback(&state.qh, entity);
                let server = data_init.init(id, entity);
                state.world.spawn_at(entity, (client, server));
            }
            GetSurfaceFeedback { id, surface } => {
                let entity = state.world.reserve_entity();
                let surface_entity: Entity = surface.data().copied().unwrap();
                let client = {
                    let c_surface = state
                        .world
                        .get::<&client::wl_surface::WlSurface>(surface_entity)
                        .unwrap();
                    client.get_surface_feedback(&c_surface, &state.qh, entity)
                };
                let server = data_init.init(id, entity);

                state.world.spawn_at(entity, (client, server));
            }
            _ => warn!("unhandled dmabuf request: {request:?}"),
        }
    }
}

impl<S: X11Selection> Dispatch<WlDrmServer, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &WlDrmServer,
        request: <WlDrmServer as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use wl_drm::server::wl_drm::Request::*;

        type DrmFn = dyn FnOnce(
            &wl_drm::client::wl_drm::WlDrm,
            Entity,
            &QueueHandle<MyWorld>,
        ) -> client::wl_buffer::WlBuffer;

        let mut bufs: Option<(Box<DrmFn>, wayland_server::New<WlBuffer>)> = None;
        match request {
            CreateBuffer {
                id,
                name,
                width,
                height,
                stride,
                format,
            } => {
                bufs = Some((
                    Box::new(move |drm, key, qh| {
                        drm.create_buffer(name, width, height, stride, format, qh, key)
                    }),
                    id,
                ));
            }
            CreatePlanarBuffer {
                id,
                name,
                width,
                height,
                format,
                offset0,
                stride0,
                offset1,
                stride1,
                offset2,
                stride2,
            } => {
                bufs = Some((
                    Box::new(move |drm, key, qh| {
                        drm.create_planar_buffer(
                            name, width, height, format, offset0, stride0, offset1, stride1,
                            offset2, stride2, qh, key,
                        )
                    }),
                    id,
                ));
            }
            CreatePrimeBuffer {
                id,
                name,
                width,
                height,
                format,
                offset0,
                stride0,
                offset1,
                stride1,
                offset2,
                stride2,
            } => {
                bufs = Some((
                    Box::new(move |drm, key, qh| {
                        drm.create_prime_buffer(
                            name.as_fd(),
                            width,
                            height,
                            format,
                            offset0,
                            stride0,
                            offset1,
                            stride1,
                            offset2,
                            stride2,
                            qh,
                            key,
                        )
                    }),
                    id,
                ));
            }
            Authenticate { id } => {
                state
                    .world
                    .get::<&wl_drm::client::wl_drm::WlDrm>(*entity)
                    .unwrap()
                    .authenticate(id);
            }
            _ => unreachable!(),
        }

        if let Some((buf_create, id)) = bufs {
            let new_entity = state.world.reserve_entity();
            let client = {
                let drm_client = state
                    .world
                    .get::<&wl_drm::client::wl_drm::WlDrm>(*entity)
                    .unwrap();
                buf_create(&drm_client, new_entity, &state.qh)
            };
            let server = data_init.init(id, new_entity);
            state.world.spawn_at(new_entity, (client, server));
        }
    }
}

impl<S: X11Selection> Dispatch<XdgOutputServer, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &XdgOutputServer,
        request: <XdgOutputServer as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let s_xdgo::Request::Destroy = request else {
            unreachable!();
        };

        let (client, _) = state
            .world
            .remove::<(XdgOutputClient, XdgOutputServer)>(*entity)
            .unwrap();
        client.destroy();
        if state.world.get::<&WlOutput>(*entity).is_err() {
            state.world.despawn(*entity).unwrap();
        }
    }
}

impl<S: X11Selection> Dispatch<OutputManServer, ClientGlobalWrapper<OutputManClient>>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &OutputManServer,
        request: <OutputManServer as Resource>::Request,
        client: &ClientGlobalWrapper<OutputManClient>,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            s_output_man::Request::GetXdgOutput { id, output } => {
                let entity: Entity = output.data().copied().unwrap();
                let client = {
                    let c_output = state
                        .world
                        .get::<&client::wl_output::WlOutput>(entity)
                        .unwrap();
                    client.get_xdg_output(&c_output, &state.qh, entity)
                };
                let server = data_init.init(id, entity);
                state.world.insert(entity, (client, server)).unwrap();
            }
            s_output_man::Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl<S: X11Selection> Dispatch<ConfinedPointerServer, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &ConfinedPointerServer,
        request: <ConfinedPointerServer as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            cp::Request::SetRegion { region } => {
                if let Ok(mut constraint) = state.world.get::<&mut ConstraintSurface>(*entity) {
                    constraint.pending_region = Some(region.as_ref().map(region_ops));
                }
            }
            cp::Request::Destroy => {
                state
                    .world
                    .get::<&ConfinedPointerClient>(*entity)
                    .unwrap()
                    .destroy();
                state.world.despawn(*entity).unwrap();
            }
            _ => warn!("unhandled confined pointer request: {request:?}"),
        }
    }
}

struct ConstraintSurface {
    surface: Entity,
    oneshot: bool,
    region: ScaledRegion,
    pending_region: Option<Option<RegionSnapshot>>,
    hint: Option<(f64, f64)>,
    pending_hint: Option<(f64, f64)>,
}

impl ConstraintSurface {
    fn new<S: X11Selection>(
        state: &InnerServerState<S>,
        surface: Entity,
        lifetime: WEnum<pc::Lifetime>,
        region: Option<&WlRegion>,
    ) -> Self {
        Self {
            surface,
            oneshot: lifetime == WEnum::Value(pc::Lifetime::Oneshot),
            region: state.scaled_region(surface, region.map(region_ops)),
            pending_region: None,
            hint: None,
            pending_hint: None,
        }
    }

    fn commit(&mut self, world: &hecs::World, id: Entity) {
        let changed = self.pending_region.is_some();
        if let Some(ops) = self.pending_region.take() {
            self.region.ops = ops;
        }
        let hint = self.pending_hint.take();
        if hint.is_some() {
            self.hint = hint;
        }
        self.apply(world, id, changed, hint);
    }

    fn apply(
        &self,
        world: &hecs::World,
        id: Entity,
        region_changed: bool,
        hint: Option<(f64, f64)>,
    ) {
        if !region_changed && hint.is_none() {
            return;
        }
        if let Ok(lock) = world.get::<&LockedPointerClient>(id) {
            if region_changed {
                lock.set_region(self.region.scaled().as_ref().map(|r| &r.0));
            }
            if let Some((x, y)) = hint {
                let (sx, sy) = self.region.applied_scale;
                lock.set_cursor_position_hint(x / sx, y / sy);
            }
        } else if let Ok(confine) = world.get::<&ConfinedPointerClient>(id) {
            confine.set_region(self.region.scaled().as_ref().map(|r| &r.0));
        }
    }
}

pub(super) fn deactivate_constraint(world: &mut hecs::World, id: Entity) {
    if world
        .get::<&ConstraintSurface>(id)
        .is_ok_and(|constraint| constraint.oneshot)
    {
        let _ = world.remove_one::<ConstraintSurface>(id);
    }
}

impl<S: X11Selection> Dispatch<LockedPointerServer, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &LockedPointerServer,
        request: <LockedPointerServer as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        match request {
            lp::Request::SetRegion { region } => {
                if let Ok(mut constraint) = state.world.get::<&mut ConstraintSurface>(*entity) {
                    constraint.pending_region = Some(region.as_ref().map(region_ops));
                }
            }
            lp::Request::SetCursorPositionHint {
                surface_x,
                surface_y,
            } => {
                if let Ok(mut constraint) = state.world.get::<&mut ConstraintSurface>(*entity) {
                    constraint.pending_hint = Some((surface_x, surface_y));
                }
            }
            lp::Request::Destroy => {
                {
                    let client = state.world.get::<&LockedPointerClient>(*entity).unwrap();
                    client.destroy();
                }
                state.world.despawn(*entity).unwrap();
            }
            _ => warn!("unhandled locked pointer request: {request:?}"),
        }
    }
}

impl<S: X11Selection>
    Dispatch<PointerConstraintsServer, ClientGlobalWrapper<PointerConstraintsClient>>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &PointerConstraintsServer,
        request: <PointerConstraintsServer as Resource>::Request,
        client: &ClientGlobalWrapper<PointerConstraintsClient>,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use pc::Request;

        match request {
            Request::ConfinePointer {
                id,
                surface,
                pointer,
                region,
                lifetime,
            } => {
                let surf_key: Entity = surface.data().copied().unwrap();
                let ptr_key: Entity = pointer.data().copied().unwrap();
                let constraint = ConstraintSurface::new(state, surf_key, lifetime, region.as_ref());
                let region = constraint.region.scaled();

                let entity = state.world.reserve_entity();
                let client = {
                    let c_surface = state
                        .world
                        .get::<&client::wl_surface::WlSurface>(surf_key)
                        .unwrap();
                    let c_ptr = state
                        .world
                        .get::<&client::wl_pointer::WlPointer>(ptr_key)
                        .unwrap();
                    client.confine_pointer(
                        &c_surface,
                        &c_ptr,
                        region.as_ref().map(|r| &r.0),
                        convert_wenum(lifetime),
                        &state.qh,
                        entity,
                    )
                };
                let server = data_init.init(id, entity);

                state.world.spawn_at(entity, (client, server, constraint));
            }
            Request::LockPointer {
                id,
                surface,
                pointer,
                region,
                lifetime,
            } => {
                let surf_key: Entity = surface.data().copied().unwrap();
                let ptr_key: Entity = pointer.data().copied().unwrap();
                let constraint = ConstraintSurface::new(state, surf_key, lifetime, region.as_ref());
                let region = constraint.region.scaled();
                let entity = state.world.reserve_entity();

                let client = {
                    let c_surface = state
                        .world
                        .get::<&client::wl_surface::WlSurface>(surf_key)
                        .unwrap();
                    let c_ptr = state
                        .world
                        .get::<&client::wl_pointer::WlPointer>(ptr_key)
                        .unwrap();
                    client.lock_pointer(
                        &c_surface,
                        &c_ptr,
                        region.as_ref().map(|r| &r.0),
                        convert_wenum(lifetime),
                        &state.qh,
                        entity,
                    )
                };
                let server = data_init.init(id, entity);

                state.world.spawn_at(entity, (client, server, constraint));
            }
            Request::Destroy => {
                client.destroy();
            }
            _ => unreachable!("unhandled pointer constraints request"),
        }
    }
}

impl<S: X11Selection>
    Dispatch<
        s_tablet::zwp_tablet_manager_v2::ZwpTabletManagerV2,
        ClientGlobalWrapper<c_tablet::zwp_tablet_manager_v2::ZwpTabletManagerV2>,
    > for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &s_tablet::zwp_tablet_manager_v2::ZwpTabletManagerV2,
        request: <s_tablet::zwp_tablet_manager_v2::ZwpTabletManagerV2 as Resource>::Request,
        client: &ClientGlobalWrapper<c_tablet::zwp_tablet_manager_v2::ZwpTabletManagerV2>,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use s_tablet::zwp_tablet_manager_v2::Request::*;
        match request {
            GetTabletSeat { tablet_seat, seat } => {
                let seat_key: Entity = seat.data().copied().unwrap();

                let entity = state.world.reserve_entity();
                let client = {
                    let c_seat = state
                        .world
                        .get::<&client::wl_seat::WlSeat>(seat_key)
                        .unwrap();
                    client.get_tablet_seat(&c_seat, &state.qh, entity)
                };
                let server = data_init.init(tablet_seat, entity);

                state.world.spawn_at(entity, (client, server));
            }
            other => {
                warn!("unhandled tablet request: {other:?}");
            }
        }
    }
}

only_destroy_request_impl!(
    s_tablet::zwp_tablet_seat_v2::ZwpTabletSeatV2,
    c_tablet::zwp_tablet_seat_v2::ZwpTabletSeatV2
);
only_destroy_request_impl!(
    s_tablet::zwp_tablet_v2::ZwpTabletV2,
    c_tablet::zwp_tablet_v2::ZwpTabletV2
);
only_destroy_request_impl!(
    s_tablet::zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2,
    c_tablet::zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2
);

impl<S: X11Selection> Dispatch<s_tablet::zwp_tablet_pad_v2::ZwpTabletPadV2, Entity>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &Client,
        _: &s_tablet::zwp_tablet_pad_v2::ZwpTabletPadV2,
        request: <s_tablet::zwp_tablet_pad_v2::ZwpTabletPadV2 as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let client = state
            .world
            .get::<&c_tablet::zwp_tablet_pad_v2::ZwpTabletPadV2>(*entity)
            .unwrap();
        match request {
            s_tablet::zwp_tablet_pad_v2::Request::SetFeedback {
                button,
                description,
                serial,
            } => {
                client.set_feedback(button, description, serial);
            }
            s_tablet::zwp_tablet_pad_v2::Request::Destroy => {
                client.destroy();
                drop(client);
                state.world.despawn(*entity).unwrap();
            }
            other => warn!("unhandled tablet pad request: {other:?}"),
        }
    }
}

impl<S: X11Selection> Dispatch<s_tablet::zwp_tablet_tool_v2::ZwpTabletToolV2, Entity>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &Client,
        _: &s_tablet::zwp_tablet_tool_v2::ZwpTabletToolV2,
        request: <s_tablet::zwp_tablet_tool_v2::ZwpTabletToolV2 as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let client = state
            .world
            .get::<&c_tablet::zwp_tablet_tool_v2::ZwpTabletToolV2>(*entity)
            .unwrap();
        match request {
            s_tablet::zwp_tablet_tool_v2::Request::SetCursor {
                serial,
                surface,
                hotspot_x,
                hotspot_y,
            } => {
                let surf_key: Option<Entity> = surface.map(|s| s.data().copied().unwrap());
                // Release the tool borrow so the surface can be marked as a cursor.
                drop(client);
                let (hotspot_x, hotspot_y) =
                    state.mark_cursor_surface(surf_key, *entity, serial, (hotspot_x, hotspot_y));
                let client = state
                    .world
                    .get::<&c_tablet::zwp_tablet_tool_v2::ZwpTabletToolV2>(*entity)
                    .unwrap();
                let c_surface = surf_key.map(|key| {
                    state
                        .world
                        .get::<&client::wl_surface::WlSurface>(key)
                        .unwrap()
                });
                client.set_cursor(serial, c_surface.as_deref(), hotspot_x, hotspot_y);
            }
            s_tablet::zwp_tablet_tool_v2::Request::Destroy => {
                client.destroy();
                drop(client);
                state.world.despawn(*entity).unwrap();
            }
            other => warn!("unhandled tablet tool request: {other:?}"),
        }
    }
}

impl<S: X11Selection> Dispatch<s_tablet::zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2, Entity>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &Client,
        _: &s_tablet::zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
        request: <s_tablet::zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2 as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let client = state
            .world
            .get::<&c_tablet::zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2>(*entity)
            .unwrap();
        match request {
            s_tablet::zwp_tablet_pad_ring_v2::Request::SetFeedback {
                description,
                serial,
            } => {
                client.set_feedback(description, serial);
            }
            s_tablet::zwp_tablet_pad_ring_v2::Request::Destroy => {
                client.destroy();
                drop(client);
                state.world.despawn(*entity).unwrap();
            }
            other => warn!("unhandled tablet pad ring request: {other:?}"),
        }
    }
}

impl<S: X11Selection> Dispatch<s_tablet::zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2, Entity>
    for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &Client,
        _: &s_tablet::zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
        request: <s_tablet::zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2 as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let client = state
            .world
            .get::<&c_tablet::zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2>(*entity)
            .unwrap();

        match request {
            s_tablet::zwp_tablet_pad_strip_v2::Request::SetFeedback {
                description,
                serial,
            } => {
                client.set_feedback(description, serial);
            }
            s_tablet::zwp_tablet_pad_strip_v2::Request::Destroy => {
                client.destroy();
                drop(client);
                state.world.despawn(*entity).unwrap();
            }
            other => warn!("unhandled tablet pad strip request: {other:?}"),
        }
    }
}

impl<S: X11Selection>
    Dispatch<
        s_sync::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
        ClientGlobalWrapper<c_sync::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1>,
    > for InnerServerState<S>
{
    fn request(
        state: &mut Self,
        _: &Client,
        _: &s_sync::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
        request: <s_sync::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1 as Resource>::Request,
        client: &ClientGlobalWrapper<
            c_sync::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
        >,
        _: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use s_sync::wp_linux_drm_syncobj_manager_v1::Request;
        match request {
            Request::GetSurface { id, surface } => {
                let c_surface = state
                    .world
                    .get::<&client::wl_surface::WlSurface>(surface.data().copied().unwrap())
                    .unwrap();
                let client = client.get_surface(&c_surface, &state.qh, ());
                data_init.init(id, client);
            }
            Request::ImportTimeline { id, fd } => {
                let timeline = client.import_timeline(fd.as_fd(), &state.qh, ());
                data_init.init(id, timeline);
            }
            Request::Destroy => {
                client.destroy();
            }
            other => warn!("unhandled drm syncobj request: {other:?}"),
        }
    }
}

impl<S: X11Selection>
    Dispatch<
        s_sync::wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
        c_sync::wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
    > for InnerServerState<S>
{
    fn request(
        _: &mut Self,
        _: &Client,
        _: &s_sync::wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
        request: <s_sync::wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1 as Resource>::Request,
        client: &c_sync::wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use s_sync::wp_linux_drm_syncobj_surface_v1::Request;
        match request {
            Request::SetAcquirePoint {
                timeline,
                point_hi,
                point_lo,
            } => {
                let c_timeline: &c_sync::wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1 = timeline.data().unwrap();
                client.set_acquire_point(c_timeline, point_hi, point_lo);
            }
            Request::SetReleasePoint {
                timeline,
                point_hi,
                point_lo,
            } => {
                let c_timeline: &c_sync::wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1 = timeline.data().unwrap();
                client.set_release_point(c_timeline, point_hi, point_lo);
            }
            Request::Destroy => client.destroy(),
            other => warn!("unhandled drm syncobj surface request: {other:?}"),
        }
    }
}

impl<S: X11Selection>
    Dispatch<
        s_sync::wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
        c_sync::wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
    > for InnerServerState<S>
{
    fn request(
        _: &mut Self,
        _: &Client,
        _: &s_sync::wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
        request: <s_sync::wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1 as Resource>::Request,
        client: &c_sync::wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use s_sync::wp_linux_drm_syncobj_timeline_v1::Request;
        match request {
            Request::Destroy => client.destroy(),
            other => warn!("unhandled drm syncobj timeline request: {other:?}"),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ClientGlobalWrapper<T: Proxy>(Arc<OnceLock<T>>);
impl<T: Proxy> std::ops::Deref for ClientGlobalWrapper<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.0.get().unwrap()
    }
}

impl<T: Proxy> Default for ClientGlobalWrapper<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

macro_rules! global_dispatch_no_events {
    ($server:ty, $client:ty) => {
        impl<S: X11Selection> GlobalDispatch<$server, Global> for InnerServerState<S>
        where
            InnerServerState<S>: Dispatch<$server, ClientGlobalWrapper<$client>>,
            MyWorld: wayland_client::Dispatch<$client, ()>,
        {
            fn bind(
                state: &mut Self,
                _: &DisplayHandle,
                _: &wayland_server::Client,
                resource: wayland_server::New<$server>,
                data: &Global,
                data_init: &mut wayland_server::DataInit<'_, Self>,
            ) {
                let client = ClientGlobalWrapper::<$client>::default();
                let server = data_init.init(resource, client.clone());
                client
                    .0
                    .set(state.world.global_list.registry().bind::<$client, _, _>(
                        data.name,
                        server.version(),
                        &state.qh,
                        (),
                    ))
                    .unwrap();
            }
        }
    };
}

macro_rules! global_dispatch_with_events {
    ($server:ty, $client:ty) => {
        impl<S: X11Selection> GlobalDispatch<$server, Global> for InnerServerState<S>
        where
            $server: Resource,
            $client: Proxy,
            InnerServerState<S>: Dispatch<$server, Entity>,
            MyWorld: wayland_client::Dispatch<$client, Entity>,
        {
            fn bind(
                state: &mut Self,
                _: &DisplayHandle,
                _: &wayland_server::Client,
                resource: wayland_server::New<$server>,
                data: &Global,
                data_init: &mut wayland_server::DataInit<'_, Self>,
            ) {
                let entity = state.world.reserve_entity();
                let server = data_init.init(resource, entity);
                let client = state.world.global_list.registry().bind::<$client, _, _>(
                    data.name,
                    server.version(),
                    &state.qh,
                    entity,
                );
                state.world.spawn_at(entity, (server, client));
            }
        }
    };
}

global_dispatch_no_events!(WlShm, client::wl_shm::WlShm);
global_dispatch_no_events!(WlCompositor, client::wl_compositor::WlCompositor);
global_dispatch_no_events!(RelativePointerManServer, RelativePointerManClient);
global_dispatch_no_events!(
    s_dmabuf::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    c_dmabuf::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1
);
global_dispatch_no_events!(OutputManServer, OutputManClient);
global_dispatch_no_events!(PointerConstraintsServer, PointerConstraintsClient);
global_dispatch_no_events!(
    s_tablet::zwp_tablet_manager_v2::ZwpTabletManagerV2,
    c_tablet::zwp_tablet_manager_v2::ZwpTabletManagerV2
);
global_dispatch_no_events!(
    s_sync::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
    c_sync::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1
);

impl<S: X11Selection> GlobalDispatch<WlSeat, Global> for InnerServerState<S> {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &wayland_server::Client,
        resource: wayland_server::New<WlSeat>,
        data: &Global,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let entity = state.world.reserve_entity();
        let server = data_init.init(resource, entity);
        let client = state
            .world
            .global_list
            .registry()
            .bind::<client::wl_seat::WlSeat, _, _>(data.name, server.version(), &state.qh, entity);

        state
            .selection_states
            .seat_created(&state.qh, &client, &mut state.world);
        state.world.spawn_at(entity, (server, client));
    }
}

impl<S: X11Selection> GlobalDispatch<WlOutput, Global> for InnerServerState<S> {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &wayland_server::Client,
        resource: wayland_server::New<WlOutput>,
        data: &Global,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        let entity = state.world.reserve_entity();
        let server = data_init.init(resource, entity);
        let client = state
            .world
            .global_list
            .registry()
            .bind::<client::wl_output::WlOutput, _, _>(
                data.name,
                server.version(),
                &state.qh,
                entity,
            );
        state.world.spawn_at(
            entity,
            (
                server,
                client,
                event::OutputScaleFactor::Output(1),
                event::TrueOutputScaleFactor(event::OutputScaleFactor::Output(1)),
                event::OutputDimensions::default(),
                GlobalName(data.name),
            ),
        );
        state.updated_outputs.push(entity);
    }
}
global_dispatch_with_events!(WlDrmServer, WlDrmClient);

impl<S: X11Selection> GlobalDispatch<XwaylandShellV1, ()> for InnerServerState<S> {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &wayland_server::Client,
        resource: wayland_server::New<XwaylandShellV1>,
        _: &(),
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl<S: X11Selection> Dispatch<XwaylandShellV1, ()> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        client: &wayland_server::Client,
        _: &XwaylandShellV1,
        request: <XwaylandShellV1 as Resource>::Request,
        _: &(),
        dhandle: &DisplayHandle,
        data_init: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use xwayland_shell_v1::Request;
        match request {
            Request::GetXwaylandSurface { id, surface } => {
                let e: Entity = surface.data().copied().unwrap();
                if state.world.entity(e).unwrap().has::<XwaylandSurfaceV1>() {
                    error!("Surface {surface:?} already has the xwayland surface role!");
                    client.kill(
                        dhandle,
                        wayland_client::backend::protocol::ProtocolError {
                            code: 0,
                            object_id: surface.id().protocol_id(),
                            object_interface: "wl_surface".to_string(),
                            message: "Surface already has role".to_string(),
                        },
                    );
                    return;
                }

                data_init.init(id, e);
            }
            Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl<S: X11Selection> Dispatch<XwaylandSurfaceV1, Entity> for InnerServerState<S> {
    fn request(
        state: &mut Self,
        _: &wayland_server::Client,
        _: &XwaylandSurfaceV1,
        request: <XwaylandSurfaceV1 as Resource>::Request,
        entity: &Entity,
        _: &DisplayHandle,
        _: &mut wayland_server::DataInit<'_, Self>,
    ) {
        use xwayland_surface_v1::Request;
        match request {
            Request::SetSerial {
                serial_lo,
                serial_hi,
            } => {
                let surface_id = state.world.get::<&WlSurface>(*entity).unwrap().id();
                let serial = SurfaceSerial([serial_lo, serial_hi]);
                let win_entity = state
                    .world
                    .query_mut::<&SurfaceSerial>()
                    .without::<&WlSurface>()
                    .into_iter()
                    .find(|(_, surface_serial)| **surface_serial == serial)
                    .map(|i| i.0);

                if let Some(win_entity) = win_entity {
                    let bundle = state.world.take(win_entity).unwrap();
                    if !bundle.has::<x::Window>() {
                        warn!(
                            "Window with same serial ({serial:?}) as {surface_id} has been destroyed?"
                        );
                        return;
                    }
                    let mut builder = hecs::EntityBuilder::new();
                    builder.add_bundle(bundle);
                    state.world.insert(*entity, builder.build()).unwrap();
                    let _ = state.world.despawn(win_entity);
                    state.world.remove_one::<SurfaceSerial>(*entity).unwrap();
                    let data = state.world.entity(*entity).unwrap();
                    let win = data.get::<&x::Window>().as_deref().copied().unwrap();
                    state.windows.insert(win, *entity);
                    debug!("associate {surface_id} with {win:?} (serial {serial:?})");
                    if data.get::<&WindowData>().unwrap().mapped
                        && state.create_role_window(win, *entity)
                    {
                        state.activate_window(win);
                    }
                } else {
                    state.world.insert(*entity, (serial,)).unwrap();
                }
            }
            Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}
