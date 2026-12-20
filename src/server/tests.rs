use super::{InnerServerState, NoConnection, ServerState, WindowDims, selection::Clipboard};
use crate::server::selection::{Primary, SelectionType};
use crate::xstate::{SetState, WinSize, WmName};
use crate::{XConnection, timespec_from_millis};
use rustix::event::{PollFd, PollFlags, poll};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use testwl::{SelectionKind, SurfaceRole};
use wayland_client::{
    Connection, Proxy, WEnum,
    backend::{Backend, ObjectData, ObjectId, WaylandError, protocol::Message},
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_display::WlDisplay,
        wl_keyboard::WlKeyboard,
        wl_output::{self, WlOutput},
        wl_pointer::WlPointer,
        wl_region::WlRegion,
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
        wl_touch::{self, WlTouch},
    },
};
use wayland_protocols::wp::linux_drm_syncobj::v1::client::wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1;
use wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use wayland_protocols::{
    wp::{
        linux_dmabuf::zv1::client::{
            zwp_linux_buffer_params_v1::{self as params, ZwpLinuxBufferParamsV1},
            zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        },
        pointer_constraints::zv1::client::{
            zwp_confined_pointer_v1::ZwpConfinedPointerV1,
            zwp_locked_pointer_v1::ZwpLockedPointerV1,
            zwp_pointer_constraints_v1::{self, ZwpPointerConstraintsV1},
        },
        relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
        tablet::zv2::client::{
            zwp_tablet_manager_v2::{self, ZwpTabletManagerV2},
            zwp_tablet_pad_group_v2::{
                self, EVT_RING_OPCODE, EVT_STRIP_OPCODE, ZwpTabletPadGroupV2,
            },
            zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
            zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
            zwp_tablet_pad_v2::{self, EVT_GROUP_OPCODE, ZwpTabletPadV2},
            zwp_tablet_seat_v2::{
                self, EVT_PAD_ADDED_OPCODE, EVT_TABLET_ADDED_OPCODE, EVT_TOOL_ADDED_OPCODE,
                ZwpTabletSeatV2,
            },
            zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
            zwp_tablet_v2::{self, ZwpTabletV2},
        },
    },
    xdg::{
        shell::server::{xdg_positioner, xdg_toplevel},
        xdg_output::zv1::client::{
            zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
            zxdg_output_v1::{self, ZxdgOutputV1},
        },
    },
    xwayland::shell::v1::client::{
        xwayland_shell_v1::XwaylandShellV1, xwayland_surface_v1::XwaylandSurfaceV1,
    },
};
use wayland_server::{Display, Resource, protocol as s_proto};
use wl_drm::client::wl_drm::WlDrm;
use xcb::x::{self, Window};

use xcb::XidNew;

macro_rules! with_optional {
    (
        $( #[$attr:meta] )?
        struct $name:ident$(<$($lifetimes:lifetime),+>)? {
            $(
                $field:ident: $type:ty
            ),+$(,)?
        } => $name_optional:ident
    ) => {
        $( #[$attr] )?
        struct $name$(<$($lifetimes),+>)? {
            $(
                $field: $type
            ),+
        }

        #[derive(Default)]
        struct $name_optional {
            $(
                $field: Option<$type>
            ),+
        }

        impl From<$name_optional> for $name {
            fn from(opt: $name_optional) -> Self {
                Self {
                    $(
                        $field: opt.$field.expect(concat!("uninitialized field ", stringify!($field)))
                    ),+
                }
            }
        }
    }
}

with_optional! {

struct Compositor {
    compositor: TestObject<WlCompositor>,
    shm: TestObject<WlShm>,
    dmabuf: TestObject<ZwpLinuxDmabufV1>,
    shell: TestObject<XwaylandShellV1>,
    seat: TestObject<WlSeat>,
    tablet_man: TestObject<ZwpTabletManagerV2>,
    pointer_constraints: TestObject<ZwpPointerConstraintsV1>,
} => CompositorOptional

}

impl Compositor {
    fn create_buffer(&self, width: i32, height: i32, format: Format) -> TestObject<WlBuffer> {
        let fd = unsafe { BorrowedFd::borrow_raw(0) };
        let pool = TestObject::<WlShmPool>::from_request(
            &self.shm.obj,
            Req::<WlShm>::CreatePool { fd, size: 1024 },
        );
        TestObject::<WlBuffer>::from_request(
            &pool.obj,
            Req::<WlShmPool>::CreateBuffer {
                offset: 0,
                width,
                height,
                stride: 1,
                format: WEnum::Value(format),
            },
        )
    }

    fn create_surface(&self) -> (TestObject<WlBuffer>, TestObject<WlSurface>) {
        let buffer = self.create_buffer(10, 10, Format::Xrgb8888A8);
        let surface = TestObject::<WlSurface>::from_request(
            &self.compositor.obj,
            Req::<WlCompositor>::CreateSurface {},
        );
        surface
            .send_request(Req::<WlSurface>::Attach {
                buffer: Some(buffer.obj.clone()),
                x: 0,
                y: 0,
            })
            .unwrap();

        (buffer, surface)
    }

    fn create_region(&self) -> TestObject<WlRegion> {
        TestObject::<WlRegion>::from_request(
            &self.compositor.obj,
            Req::<WlCompositor>::CreateRegion {},
        )
    }

    /// A new surface set as the cursor of `pointer`; see [`Self::set_cursor_on`].
    fn set_cursor(
        &self,
        pointer: &TestObject<WlPointer>,
        width: i32,
        height: i32,
        hotspot: (i32, i32),
    ) -> TestObject<WlSurface> {
        let surface = TestObject::<WlSurface>::from_request(
            &self.compositor.obj,
            Req::<WlCompositor>::CreateSurface {},
        );
        self.set_cursor_on(pointer, &surface, width, height, hotspot);
        surface
    }

    /// Set `surface` as the cursor of `pointer` with the given hotspot (in X
    /// pixels), then attach a `width`x`height` shm buffer and commit, in the
    /// order Xwayland sends these requests.
    fn set_cursor_on(
        &self,
        pointer: &TestObject<WlPointer>,
        surface: &TestObject<WlSurface>,
        width: i32,
        height: i32,
        hotspot: (i32, i32),
    ) {
        let buffer = self.create_buffer(width, height, Format::Argb8888);
        pointer
            .send_request(Req::<WlPointer>::SetCursor {
                serial: 0,
                surface: Some(surface.obj.clone()),
                hotspot_x: hotspot.0,
                hotspot_y: hotspot.1,
            })
            .unwrap();
        surface
            .send_request(Req::<WlSurface>::Attach {
                buffer: Some(buffer.obj.clone()),
                x: 0,
                y: 0,
            })
            .unwrap();
        surface.send_request(Req::<WlSurface>::Commit).unwrap();
    }
}

#[derive(Debug, Default)]
struct WindowData {
    mapped: bool,
    fullscreen: bool,
    maximized: bool,
    dims: WindowDims,
}
#[derive(Default)]
struct FakeXConnection {
    focused_window: Option<Window>,
    send_take_focus_window: Option<Window>,
    windows: HashMap<Window, WindowData>,
    set_window_dims_counter: usize,
}

impl FakeXConnection {
    #[track_caller]
    fn window_mut(&mut self, window: Window) -> &mut WindowData {
        self.windows
            .get_mut(&window)
            .unwrap_or_else(|| panic!("Unknown window: {window:?}"))
    }

    #[track_caller]
    fn window(&self, window: Window) -> &WindowData {
        self.windows
            .get(&window)
            .unwrap_or_else(|| panic!("Unknown window: {window:?}"))
    }
}

type FakeX11Selection = Vec<testwl::PasteData>;
impl crate::X11Selection for Vec<testwl::PasteData> {
    fn mime_types(&self) -> Vec<&str> {
        self.iter().map(|data| data.mime_type.as_str()).collect()
    }

    fn write_to(
        &self,
        mime: &str,
        mut pipe: smithay_client_toolkit::data_device_manager::WritePipe,
    ) {
        let data = self
            .iter()
            .find(|data| data.mime_type == mime)
            .unwrap_or_else(|| panic!("Couldn't find mime type {mime}"));
        pipe.write_all(&data.data)
            .expect("Couldn't write paste data");
    }
}

impl super::XConnection for FakeXConnection {
    type X11Selection = FakeX11Selection;
    #[track_caller]
    fn close_window(&mut self, window: Window) {
        log::debug!("closing window {window:?}");
        self.window_mut(window).mapped = false;
    }

    #[track_caller]
    fn set_fullscreen(&mut self, window: xcb::x::Window, fullscreen: bool) {
        self.window_mut(window).fullscreen = fullscreen;
    }

    #[track_caller]
    fn set_maximized(&mut self, window: xcb::x::Window, maximized: bool) {
        self.window_mut(window).maximized = maximized;
    }

    #[track_caller]
    fn set_window_dims(&mut self, window: Window, state: super::PendingSurfaceState) -> bool {
        assert!(state.width > 0);
        assert!(state.height > 0);
        self.window_mut(window).dims = WindowDims {
            x: state.x as _,
            y: state.y as _,
            width: state.width as _,
            height: state.height as _,
        };
        self.set_window_dims_counter += 1;
        true
    }

    #[track_caller]
    fn focus_window(&mut self, window: Window, _output_name: Option<String>) {
        assert!(
            window == x::WINDOW_NONE || self.windows.contains_key(&window),
            "Unknown window: {window:?}"
        );
        self.focused_window = (window != x::WINDOW_NONE).then_some(window);
    }

    #[track_caller]
    fn send_take_focus(&mut self, window: x::Window) {
        assert!(
            self.windows.contains_key(&window),
            "Unknown window: {window:?}"
        );
        self.send_take_focus_window = window.into();
    }

    fn raise_to_top(&mut self, window: Window) {
        assert!(
            self.windows.contains_key(&window),
            "Unknown window: {window:?}"
        );
    }

    fn unmap_window(&mut self, window: x::Window) {
        self.window_mut(window).mapped = false;
    }
}

type EarlyTestFixture = TestFixture<NoConnection<FakeX11Selection>>;

struct TestFixture<C: XConnection> {
    testwl: testwl::Server,
    satellite: ServerState<C>,
    /// Our connection to satellite - i.e., where Xwayland sends requests to
    xwls_connection: Arc<Connection>,
    /// Satellite's display - must dispatch this for our server state to advance
    xwls_display: Display<InnerServerState<C::X11Selection>>,
    surface_serial: u64,
    registry: TestObject<WlRegistry>,
}

static INIT: std::sync::Once = std::sync::Once::new();

struct PopupBuilder {
    window: Window,
    parent_window: Window,
    parent_surface: testwl::SurfaceId,
    dims: WindowDims,
    scale: f64,
    check_size_and_pos: bool,
    transient_for: Option<Window>,
}

impl PopupBuilder {
    fn new(window: Window, parent_window: Window, parent_surface: testwl::SurfaceId) -> Self {
        Self {
            window,
            parent_window,
            parent_surface,
            dims: WindowDims {
                x: 0,
                y: 0,
                width: 50,
                height: 50,
            },
            scale: 1.0,
            check_size_and_pos: true,
            transient_for: None,
        }
    }

    fn transient_for(mut self, parent: Window) -> Self {
        self.transient_for = Some(parent);
        self
    }

    fn x(mut self, x: i16) -> Self {
        self.dims.x = x;
        self
    }

    fn y(mut self, y: i16) -> Self {
        self.dims.y = y;
        self
    }

    fn width(mut self, width: u16) -> Self {
        self.dims.width = width;
        self
    }

    fn height(mut self, height: u16) -> Self {
        self.dims.height = height;
        self
    }

    fn check_size_and_pos(mut self, check: bool) -> Self {
        self.check_size_and_pos = check;
        self
    }

    fn scale(mut self, scale: impl Into<f64>) -> Self {
        self.scale = scale.into();
        self
    }
}

trait PreConnectFn: Sized {
    fn call(self, _: &mut testwl::Server) {}
}
impl<F: FnOnce(&mut testwl::Server)> PreConnectFn for F {
    fn call(self, server: &mut testwl::Server) {
        self(server);
    }
}
impl PreConnectFn for () {}

struct SetupOptions<F> {
    pre_connect: Option<F>,
    base_scale: Option<f64>,
}

impl<F: PreConnectFn> SetupOptions<F> {
    fn pre_connect(pre_connect: F) -> Self {
        Self {
            pre_connect: Some(pre_connect),
            base_scale: None,
        }
    }
}

impl Default for SetupOptions<()> {
    fn default() -> Self {
        Self {
            pre_connect: None,
            base_scale: None,
        }
    }
}

impl EarlyTestFixture {
    fn new_early_with_options<F: PreConnectFn>(options: SetupOptions<F>) -> Self {
        INIT.call_once(|| {
            pretty_env_logger::env_logger::builder()
                .is_test(true)
                .filter_level(log::LevelFilter::Trace)
                .init()
        });

        let (client_s, server_s) = UnixStream::pair().unwrap();
        let mut testwl = testwl::Server::new(true);
        if let Some(pre_connect) = options.pre_connect {
            pre_connect.call(&mut testwl);
        }
        let display = Display::new().unwrap();
        testwl.connect(server_s);
        // Handle initial globals roundtrip setup requirement
        let thread = std::thread::spawn(move || {
            let mut pollfd = [PollFd::from_borrowed_fd(testwl.poll_fd(), PollFlags::IN)];
            let timeout = timespec_from_millis(1000);
            if poll(&mut pollfd, Some(&timeout)).unwrap() == 0 {
                panic!("Did not get events for testwl!");
            }
            testwl.dispatch();
            testwl
        });

        let (fake_client, xwls_server) = UnixStream::pair().unwrap();
        let satellite = ServerState::new(
            display.handle(),
            Some(client_s),
            xwls_server,
            options.base_scale.is_some(),
            options.base_scale,
        );
        let testwl = thread.join().unwrap();

        let xwls_connection = Connection::from_socket(fake_client).unwrap();
        let registry = TestObject::<WlRegistry>::from_request(
            &xwls_connection.display(),
            Req::<WlDisplay>::GetRegistry {},
        );

        let mut f = EarlyTestFixture {
            testwl,
            satellite,
            xwls_connection: xwls_connection.into(),
            xwls_display: display,
            surface_serial: 1,
            registry,
        };
        f.run();
        f
    }

    fn upgrade_connection(self, connection: FakeXConnection) -> TestFixture<FakeXConnection> {
        TestFixture {
            testwl: self.testwl,
            satellite: self.satellite.upgrade_connection(connection),
            xwls_connection: self.xwls_connection,
            xwls_display: self.xwls_display,
            surface_serial: self.surface_serial,
            registry: self.registry,
        }
    }
}

impl<C: XConnection> TestFixture<C> {
    fn compositor(&mut self) -> Compositor {
        let mut ret = CompositorOptional::default();
        let events = std::mem::take(&mut *self.registry.data.events.lock().unwrap());
        assert!(!events.is_empty());

        fn bind<T: Proxy + Sync + Send + 'static>(
            registry: &TestObject<WlRegistry>,
            name: u32,
            version: u32,
        ) -> TestObject<T>
        where
            T::Event: Sync + Send + std::fmt::Debug,
        {
            TestObject::from_request(
                &registry.obj,
                Req::<WlRegistry>::Bind {
                    name,
                    id: (T::interface(), version),
                },
            )
        }

        for event in events {
            if let Ev::<WlRegistry>::Global {
                name,
                interface,
                version,
            } = event
            {
                macro_rules! bind {
                    ($field:ident) => {
                        ret.$field = Some(bind(&self.registry, name, version))
                    };
                }

                match interface {
                    x if x == WlCompositor::interface().name => bind!(compositor),
                    x if x == ZwpLinuxDmabufV1::interface().name => bind!(dmabuf),
                    x if x == WlShm::interface().name => bind!(shm),
                    x if x == XwaylandShellV1::interface().name => bind!(shell),
                    x if x == WlSeat::interface().name => bind!(seat),
                    x if x == ZwpTabletManagerV2::interface().name => bind!(tablet_man),
                    x if x == ZwpPointerConstraintsV1::interface().name => {
                        bind!(pointer_constraints)
                    }
                    _ => {}
                }
            }
        }

        // Activate keyboard for focus.
        TestObject::<WlKeyboard>::from_request(
            &ret.seat.as_ref().expect("Seat global missing").obj,
            wl_seat::Request::GetKeyboard {},
        );

        ret.into()
    }

    /// Cascade our requests/events through satellite and testwl
    fn run(&mut self) {
        // Flush our requests to satellite
        self.xwls_connection.flush().unwrap();

        // Have satellite dispatch our requests
        self.xwls_display
            .dispatch_clients(&mut *self.satellite)
            .unwrap();
        self.xwls_display.flush_clients().unwrap();

        // Dispatch any clientside requests
        self.satellite.run();

        // Have testwl dispatch the clientside requests
        self.testwl.dispatch();

        // Handle clientside events
        self.satellite.handle_clientside_events();

        self.testwl.dispatch();

        // Get our events
        let res = self.xwls_connection.prepare_read().unwrap().read();
        if res.is_err()
            && matches!(res, Err(WaylandError::Io(ref e)) if e.kind() != std::io::ErrorKind::WouldBlock)
        {
            panic!("Read failed: {res:?}")
        }
    }

    fn new_output(
        &mut self,
        x: i32,
        y: i32,
    ) -> (
        TestObject<WlOutput>,
        wayland_server::protocol::wl_output::WlOutput,
    ) {
        self.testwl.new_output();
        self.run();
        self.run();
        let mut events = std::mem::take(&mut *self.registry.data.events.lock().unwrap());
        assert_eq!(events.len(), 1);
        let event = events.pop().unwrap();
        let Ev::<WlRegistry>::Global {
            name,
            interface,
            version,
        } = event
        else {
            panic!("Unexpected event: {event:?}");
        };

        assert_eq!(interface, WlOutput::interface().name);
        let output = TestObject::<WlOutput>::from_request(
            &self.registry.obj,
            Req::<WlRegistry>::Bind {
                name,
                id: (WlOutput::interface(), version),
            },
        );
        self.run();
        self.run();
        (output, self.testwl.finalize_output(x, y))
    }

    fn remove_output(&mut self, output_s: wayland_server::protocol::wl_output::WlOutput) {
        self.testwl.remove_output(output_s);
        self.run();
        self.run();
        let mut events = std::mem::take(&mut *self.registry.data.events.lock().unwrap());
        assert_eq!(events.len(), 1);
        let event = events.pop().unwrap();
        let Ev::<WlRegistry>::GlobalRemove { .. } = event else {
            panic!("Unexpected event: {event:?}");
        };
    }
}

impl TestFixture<FakeXConnection> {
    fn new_with_options<F: PreConnectFn>(options: SetupOptions<F>) -> Self {
        EarlyTestFixture::new_early_with_options(options)
            .upgrade_connection(FakeXConnection::default())
    }

    fn new() -> Self {
        Self::new_with_options(SetupOptions::default())
    }

    fn new_pre_connect(pre_connect: impl FnOnce(&mut testwl::Server)) -> Self {
        Self::new_with_options(SetupOptions::pre_connect(pre_connect))
    }

    fn new_with_compositor() -> (Self, Compositor) {
        let mut f = Self::new();
        let compositor = f.compositor();
        (f, compositor)
    }

    fn connection(&self) -> &FakeXConnection {
        &self.satellite.connection
    }

    #[track_caller]
    fn wait_for_event<P: Proxy>(
        &mut self,
        data: &TestObjectData<P>,
        matches: impl Fn(&P::Event) -> bool,
    ) {
        for pass in 0..=16 {
            if data.events.lock().unwrap().iter().any(&matches) {
                return;
            }
            assert!(pass < 16, "missing event on {}", P::interface().name);
            self.run();
        }
    }

    fn object_data<P>(&self, obj: &P) -> Arc<TestObjectData<P>>
    where
        P: Proxy + Send + Sync + 'static,
        P::Event: Send + Sync + std::fmt::Debug,
    {
        self.xwls_connection
            .get_object_data(obj.id())
            .unwrap()
            .downcast_arc::<TestObjectData<P>>()
            .unwrap()
    }

    fn enable_xdg_output(&mut self) -> TestObject<ZxdgOutputManagerV1> {
        self.enable_xdg_output_version(3)
    }

    fn enable_xdg_output_version(&mut self, version: u32) -> TestObject<ZxdgOutputManagerV1> {
        self.testwl.enable_xdg_output_manager_version(version);
        self.run();
        self.run();

        let mut events = std::mem::take(&mut *self.registry.data.events.lock().unwrap());
        assert_eq!(
            events.len(),
            1,
            "Unexpected number of global events after enabling xdg output"
        );
        let event = events.pop().unwrap();
        let Ev::<WlRegistry>::Global {
            name,
            interface,
            version,
        } = event
        else {
            panic!("Unexpected event: {event:?}");
        };

        assert_eq!(interface, ZxdgOutputManagerV1::interface().name);
        let man = TestObject::<ZxdgOutputManagerV1>::from_request(
            &self.registry.obj,
            Req::<WlRegistry>::Bind {
                name,
                id: (ZxdgOutputManagerV1::interface(), version),
            },
        );
        self.run();
        man
    }

    fn create_xdg_output(
        &mut self,
        man: &TestObject<ZxdgOutputManagerV1>,
        output: WlOutput,
    ) -> TestObject<ZxdgOutputV1> {
        let xdg = TestObject::<ZxdgOutputV1>::from_request(
            &man.obj,
            zxdg_output_manager_v1::Request::GetXdgOutput { output },
        );
        self.run();
        self.run();
        xdg
    }

    fn register_window(&mut self, window: Window, data: WindowData) {
        self.satellite.connection.windows.insert(window, data);
    }

    fn new_fractional_output(
        &mut self,
        manager: &TestObject<ZxdgOutputManagerV1>,
        x: i32,
        scale: f64,
    ) -> s_proto::wl_output::WlOutput {
        let (client, output) = self.new_output(x, 0);
        self.create_xdg_output(manager, client.obj);
        let physical = (1000.0 * scale) as i32;
        output.mode(
            s_proto::wl_output::Mode::Current,
            physical,
            physical,
            144000,
        );
        output.scale(scale.ceil() as i32);
        self.testwl
            .get_xdg_output(&output)
            .unwrap()
            .logical_size(1000, 1000);
        output.done();
        self.run();
        self.run();
        output
    }

    fn new_window(&mut self, window: Window, override_redirect: bool, data: WindowData) {
        let dims = data.dims;
        self.register_window(window, data);
        self.satellite
            .new_window(window, override_redirect, dims, None);
    }

    fn map_window(
        &mut self,
        comp: &Compositor,
        window: Window,
        surface: &WlSurface,
        buffer: &TestObject<WlBuffer>,
    ) {
        self.satellite.map_window(window);
        self.associate_window(comp, window, surface);
        self.run();
        surface
            .send_request(Req::<WlSurface>::Attach {
                buffer: Some(buffer.obj.clone()),
                x: 0,
                y: 0,
            })
            .unwrap();
    }

    fn associate_window(&mut self, comp: &Compositor, window: Window, surface: &WlSurface) {
        let xwl = TestObject::<XwaylandSurfaceV1>::from_request(
            &comp.shell.obj,
            Req::<XwaylandShellV1>::GetXwaylandSurface {
                surface: surface.clone(),
            },
        );

        let serial = self.surface_serial;
        let serial_lo = (serial & 0xFF) as u32;
        let serial_hi = ((serial >> 8) & 0xFF) as u32;
        self.surface_serial += 1;

        xwl.send_request(Req::<XwaylandSurfaceV1>::SetSerial {
            serial_lo,
            serial_hi,
        })
        .unwrap();
        self.satellite
            .set_window_serial(window, [serial_lo, serial_hi]);
    }

    #[track_caller]
    fn check_new_surface(&mut self) -> testwl::SurfaceId {
        let id = self
            .testwl
            .last_created_surface_id()
            .expect("Surface not created");
        assert!(self.testwl.get_surface_data(id).is_some());
        id
    }

    fn create_toplevel(
        &mut self,
        comp: &Compositor,
        window: Window,
    ) -> (TestObject<WlSurface>, testwl::SurfaceId) {
        let (buffer, surface) = comp.create_surface();

        let data = WindowData {
            mapped: true,
            dims: WindowDims {
                x: 0,
                y: 0,
                width: 50,
                height: 50,
            },
            fullscreen: false,
            maximized: false,
        };

        self.new_window(window, false, data);
        self.map_window(comp, window, &surface.obj, &buffer);
        self.run();
        let id = self.check_new_surface();

        {
            let surface_data = self.testwl.get_surface_data(id).unwrap();
            assert!(
                surface_data.surface
                    == self
                        .testwl
                        .get_object::<s_proto::wl_surface::WlSurface>(id)
                        .unwrap()
            );
            assert!(surface_data.buffer.is_none());
            assert!(
                matches!(surface_data.role, Some(testwl::SurfaceRole::Toplevel(_))),
                "surface role: {:?}",
                surface_data.role
            );
        }

        self.testwl
            .configure_toplevel(id, 100, 100, vec![xdg_toplevel::State::Activated]);
        self.testwl.focus_toplevel(id);
        self.run();

        {
            let surface_data = self.testwl.get_surface_data(id).unwrap();
            assert!(surface_data.buffer.is_some());
        }

        let scale = self.satellite.global_scale;
        let expected_width = (100.0 * scale).round() as u16;
        let expected_height = (100.0 * scale).round() as u16;

        let win_data = self.connection().windows.get(&window).map(|d| &d.dims);
        assert!(
            matches!(
                win_data,
                Some(&super::WindowDims {
                    x: 0,
                    y: 0,
                    width,
                    height
                }) if width == expected_width && height == expected_height
            ),
            "Incorrect window geometry: {win_data:?}"
        );

        (surface, id)
    }

    #[track_caller]
    fn create_popup(
        &mut self,
        comp: &Compositor,
        builder: PopupBuilder,
    ) -> (TestObject<WlSurface>, testwl::SurfaceId) {
        let (buffer, surface) = comp.create_surface();
        let PopupBuilder {
            window,
            parent_window,
            parent_surface,
            dims,
            scale,
            check_size_and_pos,
            transient_for,
        } = builder;

        let data = WindowData {
            mapped: true,
            dims,
            fullscreen: false,
            maximized: false,
        };
        self.new_window(window, transient_for.is_none(), data);
        if let Some(parent) = transient_for {
            self.satellite
                .set_window_role(window, crate::xstate::WindowRole::Popup);
            self.satellite.set_transient_for(window, Some(parent));
        }
        self.map_window(comp, window, &surface.obj, &buffer);
        self.run();

        let popup_id = self.check_new_surface();
        assert_ne!(popup_id, parent_surface);

        {
            let surface_data = self.testwl.get_surface_data(popup_id).unwrap();
            assert!(
                surface_data.surface
                    == self
                        .testwl
                        .get_object::<s_proto::wl_surface::WlSurface>(popup_id)
                        .unwrap()
            );
            assert!(surface_data.buffer.is_none());
            assert!(
                matches!(surface_data.role, Some(testwl::SurfaceRole::Popup(_))),
                "surface was not a popup (role: {:?})",
                surface_data.role
            );

            let parent_xdg = &self
                .testwl
                .get_surface_data(parent_surface)
                .unwrap()
                .xdg()
                .surface;
            assert_eq!(surface_data.popup().parent.id(), parent_xdg.id());

            let pos = &surface_data.popup().positioner_state;
            if check_size_and_pos {
                assert_eq!(
                    pos.size.as_ref().unwrap(),
                    &testwl::Vec2 {
                        x: (dims.width as f64 / scale).round().max(1.0) as i32,
                        y: (dims.height as f64 / scale).round().max(1.0) as i32
                    }
                );

                let parent_win = &self.connection().windows[&parent_window];
                assert_eq!(
                    pos.anchor_rect.as_ref().unwrap(),
                    &testwl::Rect {
                        size: testwl::Vec2 {
                            x: (parent_win.dims.width as f64 / scale).round().max(1.0) as i32,
                            y: (parent_win.dims.height as f64 / scale).round().max(1.0) as i32
                        },
                        offset: testwl::Vec2::default()
                    }
                );
                assert_eq!(
                    pos.offset,
                    testwl::Vec2 {
                        x: ((dims.x - parent_win.dims.x) as f64 / scale).round() as i32,
                        y: ((dims.y - parent_win.dims.y) as f64 / scale).round() as i32
                    }
                );
            }
            assert_eq!(pos.anchor, xdg_positioner::Anchor::TopLeft);
            assert_eq!(pos.gravity, xdg_positioner::Gravity::BottomRight);
        }

        self.testwl.configure_popup(popup_id);
        self.run();

        {
            let surface_data = self.testwl.get_surface_data(popup_id).unwrap();
            assert!(surface_data.buffer.is_some());
        }

        (surface, popup_id)
    }

    #[track_caller]
    fn setup_popup_focus_case(
        &mut self,
        comp: &Compositor,
        override_redirect: bool,
        accepts_input: bool,
        take_focus: bool,
    ) -> (Window, Window) {
        let win_toplevel = Window::new(1);
        self.create_toplevel(comp, win_toplevel);

        let win_popup = Window::new(2);
        let (buffer, surface) = comp.create_surface();
        let data = WindowData {
            mapped: true,
            dims: WindowDims {
                x: 10,
                y: 20,
                width: 100,
                height: 50,
            },
            fullscreen: false,
            maximized: false,
        };
        self.new_window(win_popup, override_redirect, data);
        if !override_redirect {
            self.satellite
                .set_window_role(win_popup, crate::xstate::WindowRole::Popup);
        }

        self.satellite.set_win_hints(
            win_popup,
            super::WmHints {
                window_group: None,
                accepts_input,
            },
        );
        if take_focus {
            self.satellite.set_take_focus(win_popup, true);
        }
        self.map_window(comp, win_popup, &surface.obj, &buffer);
        self.run();

        let popup_id = self.check_new_surface();
        self.testwl.configure_popup(popup_id);
        self.run();

        (win_toplevel, win_popup)
    }

    #[track_caller]
    fn assert_window_dimensions(
        &self,
        window: x::Window,
        surface_id: testwl::SurfaceId,
        dims: WindowDims,
    ) {
        let data = self.testwl.get_surface_data(surface_id).unwrap();
        match data.role {
            Some(SurfaceRole::Popup(_)) => {
                assert_eq!(
                    data.popup().positioner_state.size,
                    Some(testwl::Vec2 {
                        x: dims.width as _,
                        y: dims.height as _
                    })
                );
                let win_data = &self.connection().windows[&window];
                assert_eq!(win_data.dims, dims);
            }
            Some(SurfaceRole::Toplevel(_)) => {
                let win_data = self
                    .satellite
                    .windows
                    .get(&window)
                    .copied()
                    .and_then(|id| {
                        let d = self.satellite.world.entity(id).unwrap();
                        d.get::<&crate::server::WindowData>()
                    })
                    .unwrap();
                assert_eq!(win_data.attrs.dims, dims);

                let viewport = data.viewport.as_ref().expect("Missing viewport");
                assert_eq!(viewport.width, dims.width as _);
                assert_eq!(viewport.height, dims.height as _);
            }
            ref e => {
                panic!("tried to assert dimensions of something not a toplevel or popup: {e:?}",);
            }
        }
    }

    fn reconfigure_window(&mut self, window: Window, dims: WindowDims, override_redirect: bool) {
        self.satellite.connection.window_mut(window).dims = dims;
        self.satellite
            .reconfigure_window(x::ConfigureNotifyEvent::new(
                window,
                window,
                x::WINDOW_NONE,
                dims.x,
                dims.y,
                dims.width,
                dims.height,
                0,
                override_redirect,
            ));
    }
}

struct TestObjectData<T: Proxy> {
    events: Mutex<Vec<T::Event>>,
    last_event_index: AtomicUsize,
    _phantom: std::marker::PhantomData<T>,
}

impl<T: Proxy> Default for TestObjectData<T> {
    fn default() -> Self {
        Self {
            events: Default::default(),
            last_event_index: AtomicUsize::new(0),
            _phantom: Default::default(),
        }
    }
}

impl<T: Proxy + Send + Sync + 'static> ObjectData for TestObjectData<T>
where
    T::Event: Send + Sync + std::fmt::Debug,
{
    fn event(
        self: Arc<Self>,
        backend: &Backend,
        msg: Message<ObjectId, std::os::fd::OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        fn obj_data<T>() -> Arc<dyn ObjectData>
        where
            T: Proxy + Send + Sync + 'static,
            T::Event: Send + Sync + std::fmt::Debug,
        {
            Arc::new(TestObjectData::<T>::default())
        }

        let new_data = match (msg.sender_id.interface().name, msg.opcode) {
            (x, params::EVT_CREATED_OPCODE) if x == ZwpLinuxBufferParamsV1::interface().name => {
                Some(obj_data::<WlBuffer>())
            }
            (x, opcode) if x == ZwpTabletSeatV2::interface().name => match opcode {
                EVT_TABLET_ADDED_OPCODE => Some(obj_data::<ZwpTabletV2>()),
                EVT_TOOL_ADDED_OPCODE => Some(obj_data::<ZwpTabletToolV2>()),
                EVT_PAD_ADDED_OPCODE => Some(obj_data::<ZwpTabletPadV2>()),
                _ => None,
            },
            (x, EVT_GROUP_OPCODE) if x == ZwpTabletPadV2::interface().name => {
                Some(obj_data::<ZwpTabletPadGroupV2>())
            }
            (x, opcode) if x == ZwpTabletPadGroupV2::interface().name => match opcode {
                EVT_RING_OPCODE => Some(obj_data::<ZwpTabletPadRingV2>()),
                EVT_STRIP_OPCODE => Some(obj_data::<ZwpTabletPadStripV2>()),
                _ => None,
            },
            _ => None,
        };
        let connection = Connection::from_backend(backend.clone());
        let event = T::parse_event(&connection, msg).unwrap().1;
        // Preserve ordering across objects, e.g. xdg-output and wl_output.
        static EVENT_INDEX: AtomicUsize = AtomicUsize::new(1);
        self.last_event_index.store(
            EVENT_INDEX.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.events.lock().unwrap().push(event);
        new_data
    }

    fn destroyed(&self, _: ObjectId) {}
}

struct TestObject<T: Proxy> {
    obj: T,
    data: Arc<TestObjectData<T>>,
}

impl<T: Proxy> std::ops::Deref for TestObject<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.obj
    }
}

impl<T: Proxy + Sync + Send + 'static> TestObject<T>
where
    T::Event: Sync + Send + std::fmt::Debug,
{
    fn from_request<P: Proxy>(object: &P, request: P::Request<'_>) -> Self {
        let data = Arc::<TestObjectData<T>>::default();
        let obj: T = P::send_constructor(object, request, data.clone()).unwrap();
        Self { obj, data }
    }
}

type Req<'a, T> = <T as Proxy>::Request<'a>;
type Ev<T> = <T as Proxy>::Event;

fn buffer_params(comp: &Compositor) -> TestObject<ZwpLinuxBufferParamsV1> {
    use std::os::fd::AsFd;
    let params = TestObject::<ZwpLinuxBufferParamsV1>::from_request(
        &comp.dmabuf.obj,
        Req::<ZwpLinuxDmabufV1>::CreateParams {},
    );
    // The test compositor checks the plane layout without importing it on a GPU.
    let fd = std::fs::File::open("/dev/zero").unwrap();
    params.add(fd.as_fd(), 0, 0, 128, 0, 0);
    params
}

#[test]
fn dmabuf_creation_forwards_buffer_and_release() {
    for immediate in [false, true] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        let (surface, id) = f.create_toplevel(&comp, Window::new(1));
        let params = buffer_params(&comp);
        let format = u32::from_le_bytes(*b"XR24");
        let flags = params::Flags::YInvert;
        let buffer = if immediate {
            TestObject::<WlBuffer>::from_request(
                &params.obj,
                params::Request::CreateImmed {
                    width: 32,
                    height: 16,
                    format,
                    flags: WEnum::Value(flags),
                },
            )
            .obj
        } else {
            params.create(32, 16, format, flags);
            f.wait_for_event(&params.data, |event| {
                matches!(event, params::Event::Created { .. })
            });
            let Some(params::Event::Created { buffer }) = params.data.events.lock().unwrap().pop()
            else {
                unreachable!()
            };
            buffer
        };
        params.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        f.run();
        f.run();
        let host = f
            .testwl
            .get_surface_data(id)
            .unwrap()
            .buffer
            .clone()
            .unwrap();
        assert_eq!(
            f.testwl.get_buffer_dimensions(&host),
            testwl::Vec2 { x: 32, y: 16 }
        );
        host.release();
        f.testwl.dispatch();
        f.wait_for_event(&f.object_data(&buffer), |event| {
            matches!(event, Ev::<WlBuffer>::Release)
        });
        buffer.destroy();
        f.run();
        f.run();
        assert!(!host.is_alive());
    }
}

#[test]
fn dmabuf_import_failure_reaches_the_requesting_client() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let params = buffer_params(&comp);
    params.create(32, 16, u32::from_le_bytes(*b"AR24"), params::Flags::YInvert);
    f.wait_for_event(&params.data, |event| matches!(event, params::Event::Failed));
    assert_eq!(f.testwl.buffer_count(), 0);
    params.destroy();
    f.run();
}

#[test]
fn dmabuf_destroy_before_reply_releases_the_host_buffer() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let params = buffer_params(&comp);
    params.create(32, 16, u32::from_le_bytes(*b"XR24"), params::Flags::YInvert);
    params.destroy();
    f.run();
    assert_eq!(f.testwl.buffer_count(), 1);
    f.run();
    f.run();
    assert_eq!(f.testwl.buffer_count(), 0);
    assert!(params.data.events.lock().unwrap().is_empty());
}

// Matches Xwayland flow.
#[test]
fn toplevel_flow() {
    let (mut f, compositor) = TestFixture::new_with_compositor();

    let window = Window::new(1);
    let (surface, testwl_id) = f.create_toplevel(&compositor, window);
    {
        let surface_data = f.testwl.get_surface_data(testwl_id).unwrap();
        assert!(surface_data.buffer.is_some());
    }

    f.testwl.close_toplevel(testwl_id);
    f.run();

    assert!(!f.satellite.connection.windows[&window].mapped);

    assert!(
        f.testwl.get_surface_data(testwl_id).is_some(),
        "Surface should still exist for closed toplevel"
    );
    assert!(surface.obj.is_alive());

    // For some reason, we can get two UnmapNotify events
    // https://tronche.com/gui/x/icccm/sec-4.html#s-4.1.4
    f.satellite.unmap_window(window);
    f.satellite.unmap_window(window);
    f.satellite.destroy_window(window);
    surface.obj.destroy();
    f.run();

    assert!(f.testwl.get_surface_data(testwl_id).is_none());
}

#[test]
fn popup_flow_simple() {
    let (mut f, compositor) = TestFixture::new_with_compositor();

    let win_toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&compositor, win_toplevel);

    let win_popup = Window::new(2);
    let (popup_surface, popup_id) = f.create_popup(
        &compositor,
        PopupBuilder::new(win_popup, win_toplevel, toplevel_id),
    );

    assert!(f.connection().windows[&win_popup].mapped);
    f.testwl.popup_done(popup_id);
    f.run();
    assert!(!f.connection().windows[&win_popup].mapped);
    assert!(f.connection().windows[&win_toplevel].mapped);

    f.satellite.unmap_window(win_popup);
    f.satellite.destroy_window(win_popup);
    popup_surface.obj.destroy();
    f.run();

    assert!(f.testwl.get_surface_data(popup_id).is_none());
}

#[test]
fn pass_through_globals() {
    use wayland_client::protocol::wl_output::WlOutput;

    let mut f = TestFixture::new();
    f.testwl.new_output();
    f.testwl.enable_xdg_output_manager();
    f.run();
    f.run();

    const fn check<T: Proxy>() {}

    macro_rules! globals_struct {
        ($($field:ident),+) => {
            $( check::<$field>(); )+
            #[derive(Default)]
            #[allow(non_snake_case)]
            struct SupportedGlobals {
                $( $field: bool ),+
            }

            impl SupportedGlobals {
                fn check_globals(&self) {
                    $( assert!(self.$field, "Missing global {}", stringify!($field)); )+
                }

                fn global_found(&mut self, interface: String) {
                    match interface {
                        $(
                            x if x == $field::interface().name => {
                                self.$field = true;
                            }
                        )+
                        _ => panic!("Found an unhandled global: {interface}")
                    }
                }
            }
        }
    }

    // New globals need to be added here and in testwl.
    globals_struct! {
        WlCompositor,
        WlShm,
        WlOutput,
        WlSeat,
        ZwpLinuxDmabufV1,
        ZwpRelativePointerManagerV1,
        ZxdgOutputManagerV1,
        WlDrm,
        ZwpPointerConstraintsV1,
        XwaylandShellV1,
        ZwpTabletManagerV2,
        WpLinuxDrmSyncobjManagerV1
    }

    let mut globals = SupportedGlobals::default();
    f.run();
    let events = std::mem::take(&mut *f.registry.data.events.lock().unwrap());
    assert!(!events.is_empty());
    for event in events {
        let Ev::<WlRegistry>::Global { interface, .. } = event else {
            unreachable!();
        };

        globals.global_found(interface);
    }

    globals.check_globals();
}

#[test]
fn last_activated_toplevel_is_focused() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win1 = Window::new(1);

    let (_surface1, id1) = f.create_toplevel(&comp, win1);
    assert_eq!(
        f.connection().focused_window,
        Some(win1),
        "new toplevel's window is not focused"
    );

    let win2 = Window::new(2);
    let _data2 = f.create_toplevel(&comp, win2);
    assert_eq!(
        f.connection().focused_window,
        Some(win2),
        "toplevel focus did not switch"
    );

    f.testwl.configure_toplevel(id1, 100, 100, vec![]);
    f.run();
    assert_eq!(
        f.connection().focused_window,
        Some(win2),
        "toplevel focus did not stay the same"
    );
}

#[test]
fn activation_serial_only_for_same_process() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let dims = WindowDims {
        x: 0,
        y: 0,
        width: 50,
        height: 50,
    };
    // Mapping a toplevel requests its activation.
    let map = |f: &mut TestFixture<FakeXConnection>, window: Window, pid: u32| {
        let (buffer, surface) = comp.create_surface();
        let data = WindowData {
            mapped: true,
            dims,
            fullscreen: false,
            maximized: false,
        };
        f.register_window(window, data);
        f.satellite.new_window(window, false, dims, Some(pid));
        f.map_window(&comp, window, &surface.obj, &buffer);
        f.run();
        f.run();
        (surface, f.check_new_surface())
    };

    let (_surface, focused) = map(&mut f, Window::new(1), 1);
    f.testwl.focus_toplevel(focused);
    f.run();

    let _other = map(&mut f, Window::new(2), 2);
    assert_eq!(f.testwl.get_focused(), Some(focused));

    let (_surface, same_process) = map(&mut f, Window::new(3), 1);
    assert_eq!(f.testwl.get_focused(), Some(same_process));
}

#[test]
fn popup_window_changes_surface() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let t_win = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, t_win);

    let win = Window::new(2);
    let (surface, old_id) = f.create_popup(&comp, PopupBuilder::new(win, t_win, toplevel_id));

    f.satellite.unmap_window(win);
    surface.obj.destroy();
    f.run();

    assert!(f.testwl.get_surface_data(old_id).is_none());

    let (_, surface) = comp.create_surface();
    f.run();
    let id = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created");

    assert_ne!(old_id, id);
    assert!(f.testwl.get_surface_data(id).is_some());

    f.satellite.map_window(win);
    f.associate_window(&comp, win, &surface.obj);
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(data.popup().popup.is_alive());

    f.testwl.configure_popup(id);
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(data.popup().popup.is_alive());
}

#[test]
fn override_redirect_window_after_toplevel_close() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win1 = Window::new(1);
    let (obj, first) = f.create_toplevel(&comp, win1);
    f.testwl.close_toplevel(first);
    f.run();

    f.satellite.unmap_window(win1);
    f.satellite.destroy_window(win1);
    obj.obj.destroy();
    f.run();

    assert!(f.testwl.get_surface_data(first).is_none());

    let win2 = Window::new(2);
    let (buffer, surface) = comp.create_surface();
    f.new_window(win2, true, WindowData::default());
    f.map_window(&comp, win2, &surface.obj, &buffer);
    let second = f.check_new_surface();
    let data = f.testwl.get_surface_data(second).unwrap();
    assert!(
        matches!(data.role, Some(testwl::SurfaceRole::Toplevel(_))),
        "wrong role: {:?}",
        data.role
    )
}

#[test]
fn fullscreen() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    f.satellite.set_fullscreen(win, SetState::Add);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        data.toplevel()
            .states
            .contains(&xdg_toplevel::State::Fullscreen)
    );

    f.satellite.set_fullscreen(win, SetState::Remove);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        !data
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Fullscreen)
    );

    f.satellite.set_fullscreen(win, SetState::Toggle);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        data.toplevel()
            .states
            .contains(&xdg_toplevel::State::Fullscreen)
    );

    f.satellite.set_fullscreen(win, SetState::Toggle);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        !data
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Fullscreen)
    );
}

#[test]
fn maximized() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    let mut check = |state, expected| {
        f.satellite.set_maximized(win, state);
        f.run();
        f.run();

        let data = f.testwl.get_surface_data(id).unwrap();
        assert_eq!(
            data.toplevel()
                .states
                .contains(&xdg_toplevel::State::Maximized),
            expected
        );
        // The state has to make it back to the X11 window, or the client will keep
        // drawing itself (and its titlebar buttons) as if it were unmaximized.
        assert_eq!(f.satellite.connection.window(win).maximized, expected);
    };

    check(SetState::Add, true);
    check(SetState::Remove, false);
    check(SetState::Toggle, true);
    check(SetState::Toggle, false);
}

#[test]
fn maximized_pre_mapping() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);

    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            width: 50,
            height: 50,
            ..Default::default()
        },
        ..Default::default()
    };
    f.new_window(win, false, data);
    f.satellite.set_maximized(win, SetState::Add);
    assert!(!f.connection().window(win).maximized);

    let (buffer, surface) = comp.create_surface();
    f.map_window(&comp, win, &surface.obj, &buffer);
    f.run();
    f.run();

    let id = f.check_new_surface();
    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        data.toplevel()
            .states
            .contains(&xdg_toplevel::State::Maximized)
    );

    // testwl grants the request in its first configure. X11 must see that
    // grant even though the toplevel already records the requested state.
    assert!(f.connection().window(win).maximized);
}

#[test]
fn minimized() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    assert!(!f.testwl.get_surface_data(id).unwrap().minimized);

    f.satellite.minimize_window(win);
    f.run();
    f.run();

    assert!(f.testwl.get_surface_data(id).unwrap().minimized);
}

#[test]
fn window_title_and_class() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    f.satellite
        .set_win_title(win, WmName::WmName("window".into()));
    f.satellite.set_win_class(win, "class".into());
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.toplevel().title, Some("window".into()));
    assert_eq!(data.toplevel().app_id, Some("class".into()));

    f.satellite
        .set_win_title(win, WmName::NetWmName("superwindow".into()));
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.toplevel().title, Some("superwindow".into()));

    f.satellite
        .set_win_title(win, WmName::WmName("shwindow".into()));
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.toplevel().title, Some("superwindow".into()));
}

#[test]
fn window_group_properties() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let prop_win = Window::new(1);
    f.satellite.new_window(
        prop_win,
        false,
        super::WindowDims {
            width: 1,
            height: 1,
            ..Default::default()
        },
        None,
    );
    f.satellite
        .set_win_title(prop_win, WmName::WmName("window".into()));
    f.satellite.set_win_class(prop_win, "class".into());

    let win = Window::new(2);
    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            width: 50,
            height: 50,
            ..Default::default()
        },
        fullscreen: false,
        maximized: false,
    };

    let (_, surface) = comp.create_surface();
    let dims = data.dims;
    f.register_window(win, data);
    f.satellite.new_window(win, false, dims, None);
    f.satellite.set_win_hints(
        win,
        super::WmHints {
            window_group: Some(prop_win),
            accepts_input: false,
        },
    );
    f.satellite.map_window(win);
    f.associate_window(&comp, win, &surface.obj);
    f.run();

    let id = f.testwl.last_created_surface_id().unwrap();
    let data = f.testwl.get_surface_data(id).unwrap();

    assert_eq!(data.toplevel().title, Some("window".into()));
    assert_eq!(data.toplevel().app_id, Some("class".into()));
}

#[test]
fn splash_window_fixed_size() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();

    let splash = Window::new(1);
    let (buffer, surface) = comp.create_surface();
    let dims = WindowDims {
        x: 0,
        y: 0,
        width: 400,
        height: 300,
    };
    let data = WindowData {
        mapped: false,
        dims,
        fullscreen: false,
        maximized: false,
    };
    f.new_window(splash, false, data);
    f.satellite
        .set_window_role(splash, crate::xstate::WindowRole::Splash);
    f.map_window(&comp, splash, &surface.obj, &buffer);
    f.run();

    let id = f.testwl.last_created_surface_id().unwrap();
    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(toplevel.min_size, Some(testwl::Vec2 { x: 200, y: 150 }));
    assert_eq!(toplevel.max_size, Some(testwl::Vec2 { x: 200, y: 150 }));
}

trait SelectionTest {
    const SELECTION: SelectionKind;
}
impl SelectionTest for Clipboard {
    const SELECTION: SelectionKind = SelectionKind::Clipboard;
}
impl SelectionTest for Primary {
    const SELECTION: SelectionKind = SelectionKind::Primary;
}

macro_rules! selection_tests {
    ($($test:ident),+ $(,)?) => {
        mod clipboard {
            $(#[test] fn $test() { super::$test::<super::Clipboard>(); })+
        }
        mod primary {
            $(#[test] fn $test() { super::$test::<super::Primary>(); })+
        }
    };
}

selection_tests!(
    copy_from_x11,
    copy_from_x11_without_x11_focus,
    copy_from_x11_after_focus_lost,
    copy_from_x11_without_ext_data_control,
    selection_replacement_keeps_ext,
    copy_from_wayland,
    x11_then_wayland,
    wayland_offer_after_x11_write_without_refocus,
    cancelled_control_source_allows_wayland_offer,
    offer_before_cancel,
    echo_and_cancel_before_replacement,
    own_control_selection_echo_is_ignored,
);

fn copy_from_x11<T: SelectionTest + SelectionType>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);

    let mimes = std::rc::Rc::new(vec![
        testwl::PasteData {
            mime_type: "text".to_string(),
            data: b"abc".to_vec(),
        },
        testwl::PasteData {
            mime_type: "data".to_string(),
            data: vec![1, 2, 3, 4, 6, 10],
        },
    ]);

    f.satellite.set_selection_source::<T>(&mimes);
    f.run();

    // Ext-data-control is preferred whenever the compositor advertises it, even
    // though this client has received keyboard focus and has an input serial.
    assert_eq!(
        f.testwl.source_backend(T::SELECTION),
        Some(testwl::SelectionBackend::ExtDataControl)
    );

    // A regular Wayland clipboard reader must see the ext-data-control source
    // through the compositor's shared selection.
    let server_mimes = f.testwl.source_mimes(T::SELECTION);
    for mime in mimes.iter() {
        assert!(server_mimes.contains(&mime.mime_type));
    }

    let data = f.testwl.paste_data(T::SELECTION, |_, _| {
        f.satellite.run();
        true
    });
    assert_eq!(*mimes, data);
}

fn copy_from_x11_without_x11_focus<T: SelectionTest + SelectionType>() {
    let (mut f, _comp) = TestFixture::new_with_compositor();

    let mimes = std::rc::Rc::new(vec![testwl::PasteData {
        mime_type: "text".to_string(),
        data: b"abc".to_vec(),
    }]);

    f.satellite.set_selection_source::<T>(&mimes);
    f.run();

    assert_eq!(
        f.testwl.source_backend(T::SELECTION),
        Some(testwl::SelectionBackend::ExtDataControl)
    );

    let server_mimes = f.testwl.source_mimes(T::SELECTION);
    for mime in mimes.iter() {
        assert!(server_mimes.contains(&mime.mime_type));
    }

    let data = f.testwl.paste_data(T::SELECTION, |_, _| {
        f.satellite.run();
        true
    });
    assert_eq!(*mimes, data);
}

fn copy_from_x11_after_focus_lost<T: SelectionTest + SelectionType>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);
    assert!(
        f.satellite.last_kb_serial.is_some(),
        "focus should have recorded a keyboard serial"
    );

    f.testwl.unfocus_toplevel();
    f.run();
    assert_eq!(f.testwl.get_focused(), None);
    assert!(
        f.satellite.last_kb_serial.is_some(),
        "the remembered keyboard serial should survive losing focus"
    );

    let mimes = std::rc::Rc::new(vec![
        testwl::PasteData {
            mime_type: "text".to_string(),
            data: b"written-while-unfocused".to_vec(),
        },
        testwl::PasteData {
            mime_type: "data".to_string(),
            data: vec![1, 2, 3, 4, 6, 10],
        },
    ]);

    f.satellite.set_selection_source::<T>(&mimes);
    f.run();

    let server_mimes = f.testwl.source_mimes(T::SELECTION);
    for mime in mimes.iter() {
        assert!(server_mimes.contains(&mime.mime_type));
    }

    let data = f.testwl.paste_data(T::SELECTION, |_, _| {
        f.satellite.run();
        true
    });
    assert_eq!(*mimes, data);
}

fn copy_from_x11_without_ext_data_control<T: SelectionTest + SelectionType>() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.disable_ext_data_control_global();
    });
    let comp = f.compositor();
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);
    let mimes = std::rc::Rc::new(vec![testwl::PasteData {
        mime_type: "text".to_string(),
        data: b"abc".to_vec(),
    }]);

    f.satellite.set_selection_source::<T>(&mimes);
    f.run();

    assert_eq!(
        f.testwl.source_backend(T::SELECTION),
        Some(testwl::SelectionBackend::Core)
    );
    assert_eq!(f.testwl.source_mimes(T::SELECTION), vec!["text"]);

    let data = f.testwl.paste_data(T::SELECTION, |_, _| {
        f.satellite.run();
        true
    });
    assert_eq!(*mimes, data);
}

fn selection_replacement_keeps_ext<T: SelectionTest + SelectionType>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let initial = std::rc::Rc::new(vec![testwl::PasteData {
        mime_type: "initial".to_string(),
        data: b"ext".to_vec(),
    }]);
    f.satellite.set_selection_source::<T>(&initial);
    f.run();
    assert_eq!(
        f.testwl.source_backend(T::SELECTION),
        Some(testwl::SelectionBackend::ExtDataControl)
    );
    assert_eq!(f.testwl.source_mimes(T::SELECTION), vec!["initial"]);
    let data = f.testwl.paste_data(T::SELECTION, |_, _| {
        f.satellite.run();
        true
    });
    assert_eq!(*initial, data);

    // Focus and a remembered serial arrive after the first control publication.
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);
    let replacement = std::rc::Rc::new(vec![testwl::PasteData {
        mime_type: "replacement".to_string(),
        data: b"still-ext".to_vec(),
    }]);
    f.satellite.set_selection_source::<T>(&replacement);
    f.run();

    assert_eq!(
        f.testwl.source_backend(T::SELECTION),
        Some(testwl::SelectionBackend::ExtDataControl)
    );
    assert_eq!(f.testwl.source_mimes(T::SELECTION), vec!["replacement"]);

    let data = f.testwl.paste_data(T::SELECTION, |_, _| {
        f.satellite.run();
        true
    });
    assert_eq!(*replacement, data);
}

fn receive_foreign_selection<T: SelectionTest + SelectionType>(
    f: &mut TestFixture<FakeXConnection>,
    mimes: &[testwl::PasteData],
) {
    let selection = f.satellite.new_selection::<T>().expect("No new selection");

    for mime in mimes {
        let mut pipe = selection.receive_async(mime.mime_type.clone()).unwrap();
        f.satellite.queue.flush().unwrap();
        f.testwl.dispatch();
        let mut data = Vec::new();
        pipe.read_to_end(&mut data).unwrap();
        assert_eq!(data, mime.data);
    }
}

fn wayland_offer_after_x11_write_without_refocus<T: SelectionTest + SelectionType>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);
    assert!(
        f.satellite.last_kb_serial.is_some(),
        "focus should have recorded a keyboard serial"
    );

    // Model focus moving from the X11 window to a native Wayland window: no
    // surface has keyboard focus, but the remembered serial is still around.
    f.testwl.unfocus_toplevel();
    f.run();
    assert_eq!(f.testwl.get_focused(), None);
    assert!(
        f.satellite.last_kb_serial.is_some(),
        "the remembered keyboard serial should survive losing focus"
    );

    // An X11 client that has been focused earlier writes the X11 selection while
    // X11 no longer has focus. This publishes the X11 source via data-control.
    let x11data = std::rc::Rc::new(vec![testwl::PasteData {
        mime_type: "text".to_string(),
        data: b"stale".to_vec(),
    }]);
    f.satellite.set_selection_source::<T>(&x11data);
    f.run();

    // A background Wayland client then takes the selection. The data-control
    // device must deliver the offer even though this client is unfocused.
    let waylanddata = vec![
        testwl::PasteData {
            mime_type: "text/plain".to_string(),
            data: b"fresh".to_vec(),
        },
        testwl::PasteData {
            mime_type: "application/x-test".to_string(),
            data: vec![9, 8, 7],
        },
    ];
    f.testwl
        .set_control_offer(T::SELECTION, Some(waylanddata.clone()));
    f.run();
    f.run();

    assert_eq!(f.testwl.get_focused(), None);
    receive_foreign_selection::<T>(&mut f, &waylanddata);

    // A later background copy must be delivered too, not just the first offer
    // after the X11 source was replaced.
    let replacement = vec![testwl::PasteData {
        mime_type: "text/plain".to_string(),
        data: b"fresh-again".to_vec(),
    }];
    f.testwl
        .set_control_offer(T::SELECTION, Some(replacement.clone()));
    f.run();
    f.run();
    assert_eq!(f.testwl.get_focused(), None);
    receive_foreign_selection::<T>(&mut f, &replacement);
}

fn cancelled_control_source_allows_wayland_offer<T: SelectionTest + SelectionType>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);
    f.testwl.unfocus_toplevel();
    f.run();

    let x11data = std::rc::Rc::new(vec![testwl::PasteData {
        mime_type: "text".to_string(),
        data: b"x11".to_vec(),
    }]);
    f.satellite.set_selection_source::<T>(&x11data);
    f.run();
    assert_eq!(
        f.testwl.source_backend(T::SELECTION),
        Some(testwl::SelectionBackend::ExtDataControl)
    );

    // Losing the source without a replacement must clear the slot rather than
    // parking it forever.
    f.testwl.set_control_offer(T::SELECTION, None);
    f.run();
    f.run();

    let waylanddata = vec![testwl::PasteData {
        mime_type: "text/plain".to_string(),
        data: b"after-cancel".to_vec(),
    }];
    f.testwl
        .set_control_offer(T::SELECTION, Some(waylanddata.clone()));
    f.run();
    f.run();
    receive_foreign_selection::<T>(&mut f, &waylanddata);
}

fn selection_text(value: &[u8]) -> Vec<testwl::PasteData> {
    vec![testwl::PasteData {
        mime_type: "text/plain".into(),
        data: value.to_vec(),
    }]
}

fn offer_before_cancel<T: SelectionTest + SelectionType>() {
    let (mut f, _comp) = TestFixture::new_with_compositor();
    let source = std::rc::Rc::new(selection_text(b"X11"));
    f.satellite.set_selection_source::<T>(&source);
    f.run();

    let foreign = selection_text(b"Wayland");
    f.testwl
        .send_control_offer(T::SELECTION, Some(foreign.clone()));
    f.run();
    f.testwl.cancel_previous_source(T::SELECTION);
    f.run();
    f.run(); // Dispatch the new device's initial state.
    receive_foreign_selection::<T>(&mut f, &foreign);
}

fn echo_and_cancel_before_replacement<T: SelectionTest + SelectionType>() {
    let (mut f, _comp) = TestFixture::new_with_compositor();
    let source = std::rc::Rc::new(selection_text(b"X11"));
    f.satellite.set_selection_source::<T>(&source);
    f.run();

    f.testwl.announce_control_selection(T::SELECTION);
    f.testwl.cancel_previous_source(T::SELECTION);
    f.run();
    assert!(f.satellite.new_selection::<T>().is_none());
    let foreign = selection_text(b"Wayland");
    f.testwl
        .set_control_offer(T::SELECTION, Some(foreign.clone()));
    f.run();
    receive_foreign_selection::<T>(&mut f, &foreign);
}

fn own_control_selection_echo_is_ignored<T: SelectionTest + SelectionType>() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);
    f.testwl.unfocus_toplevel();
    f.run();

    let mimes = std::rc::Rc::new(vec![testwl::PasteData {
        mime_type: "text".to_string(),
        data: vec![0x5a; 1024 * 1024],
    }]);
    f.satellite.set_selection_source::<T>(&mimes);
    f.run();
    assert_eq!(
        f.testwl.source_backend(T::SELECTION),
        Some(testwl::SelectionBackend::ExtDataControl)
    );

    // Some compositors re-announce the client's own selection back to it. That
    // must not be mistaken for a new Wayland selection.
    f.testwl.announce_control_selection(T::SELECTION);
    f.run();
    f.run();

    assert!(
        f.satellite.new_selection::<T>().is_none(),
        "own selection was accepted as a foreign offer"
    );
    assert_eq!(f.testwl.source_mimes(T::SELECTION), vec!["text"]);

    let data = f.testwl.paste_data(T::SELECTION, |_, _| {
        f.satellite.run();
        true
    });
    assert_eq!(*mimes, data);
}

fn copy_from_wayland<T: SelectionTest + SelectionType>() {
    // With ext-data-control available the bridge reads foreign selections through
    // the control device. This exercises the core data-device fallback that must
    // remain for compositors without the protocol.
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.disable_ext_data_control_global();
    });
    let comp = f.compositor();
    TestObject::<WlKeyboard>::from_request(&comp.seat.obj, wl_seat::Request::GetKeyboard {});
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);

    let mimes = vec![
        testwl::PasteData {
            mime_type: "text".to_string(),
            data: b"abc".to_vec(),
        },
        testwl::PasteData {
            mime_type: "data".to_string(),
            data: vec![1, 2, 3, 4, 6, 10],
        },
    ];
    f.testwl.create_offer(T::SELECTION, mimes.clone());
    f.run();

    receive_foreign_selection::<T>(&mut f, &mimes);
}

fn x11_then_wayland<T: SelectionTest + SelectionType>() {
    // Keep both directions of the core-only fallback covered: the X11 source is
    // published with the keyboard serial, then replaced by a core offer.
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.disable_ext_data_control_global();
    });
    let comp = f.compositor();
    TestObject::<WlKeyboard>::from_request(&comp.seat.obj, wl_seat::Request::GetKeyboard {});
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);

    let x11data = std::rc::Rc::new(vec![
        testwl::PasteData {
            mime_type: "text".to_string(),
            data: b"abc".to_vec(),
        },
        testwl::PasteData {
            mime_type: "data".to_string(),
            data: vec![1, 2, 3, 4, 6, 10],
        },
    ]);

    f.satellite.set_selection_source::<T>(&x11data);
    f.run();

    let waylanddata = vec![
        testwl::PasteData {
            mime_type: "asdf".to_string(),
            data: b"fdaa".to_vec(),
        },
        testwl::PasteData {
            mime_type: "boing".to_string(),
            data: vec![10, 20, 40, 50],
        },
    ];
    f.testwl.create_offer(T::SELECTION, waylanddata.clone());
    f.run();
    f.run();

    receive_foreign_selection::<T>(&mut f, &waylanddata);
}

#[test]
fn raise_window_on_pointer_event() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let win1 = Window::new(1);
    let (_, id1) = f.create_toplevel(&comp, win1);
    f.testwl.configure_toplevel(id1, 100, 100, vec![]);

    let win2 = Window::new(2);
    let (_, id2) = f.create_toplevel(&comp, win2);
    assert_eq!(f.connection().focused_window, Some(win2));

    f.testwl.move_pointer_to(id2, 0.0, 0.0);
    f.run();
    assert_eq!(f.connection().focused_window, Some(win2));
    assert_eq!(f.satellite.last_hovered, Some(win2));

    f.testwl.move_pointer_to(id1, 0.0, 0.0);
    f.run();
    assert_eq!(f.connection().focused_window, Some(win2));
    assert_eq!(f.satellite.last_hovered, Some(win1));
}

#[test]
fn popup_defers_pointer_enter_until_first_motion() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let parent = Window::new(1);
    let (_, parent_id) = f.create_toplevel(&comp, parent);
    let (popup, id) = f.create_popup(&comp, PopupBuilder::new(Window::new(2), parent, parent_id));

    f.testwl.move_pointer_to(id, 3.0, 4.0);
    f.run();
    f.run();
    assert!(
        !pointer
            .data
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Ev::<WlPointer>::Enter { .. }))
    );

    f.testwl.pointer().motion(42, 7.0, 8.0);
    f.testwl.pointer().frame();
    f.testwl.dispatch();
    f.run();
    f.run();

    let events = pointer.data.events.lock().unwrap();
    let mut events = events
        .iter()
        .filter(|e| !matches!(e, Ev::<WlPointer>::Frame));
    assert!(matches!(events.next(), Some(Ev::<WlPointer>::Enter {
        surface, surface_x: 3.0, surface_y: 4.0, ..
    }) if surface == &popup.obj));
    assert!(matches!(
        events.next(),
        Some(Ev::<WlPointer>::Motion {
            time: 42,
            surface_x: 7.0,
            surface_y: 8.0
        })
    ));
    assert!(events.next().is_none());
}

#[test]
fn pointer_button_after_unmap() {
    use s_proto::wl_pointer::ButtonState;

    let (mut f, comp) = TestFixture::new_with_compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);

    // Unmap the window before satellite processes the queued enter and button.
    f.testwl.move_pointer_to(id, 0.0, 0.0);
    let ptr = f.testwl.pointer();
    ptr.button(25, 0, 0x110, ButtonState::Pressed);
    ptr.frame();
    f.testwl.dispatch();
    f.satellite.unmap_window(window);
    f.run();
    f.run();

    let events = pointer.data.events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ev::<WlPointer>::Button { .. }))
    );
}

#[test]
fn override_redirect_choose_hover_window() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let win1 = Window::new(1);
    let (_, id1) = f.create_toplevel(&comp, win1);
    f.testwl.configure_toplevel(id1, 100, 100, vec![]);

    let win2 = Window::new(2);
    let _ = f.create_toplevel(&comp, win2);
    assert_eq!(f.connection().focused_window, Some(win2));

    f.testwl.move_pointer_to(id1, 0.0, 0.0);
    f.run();
    assert_eq!(f.satellite.last_hovered, Some(win1));

    let win3 = Window::new(3);
    let (buffer, surface) = comp.create_surface();
    f.new_window(
        win3,
        true,
        WindowData {
            dims: WindowDims {
                width: 1,
                height: 1,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    f.map_window(&comp, win3, &surface.obj, &buffer);
    f.run();
    let id3 = f.check_new_surface();
    let popup_data = f.testwl.get_surface_data(id3).unwrap();
    let win1_xdg = &f.testwl.get_surface_data(id1).unwrap().xdg().surface;
    assert_eq!(&popup_data.popup().parent, win1_xdg);
}

#[test]
fn popup_override_redirect_never_focused_nor_offered() {
    for accepts_input in [true, false] {
        for take_focus in [false, true] {
            let (mut f, comp) = TestFixture::new_with_compositor();

            let (win_toplevel, _) =
                f.setup_popup_focus_case(&comp, true, accepts_input, take_focus);
            assert_eq!(
                f.connection().focused_window,
                Some(win_toplevel),
                "accepts_input={accepts_input:?} take_focus={take_focus}"
            );
            assert_eq!(
                f.connection().send_take_focus_window,
                None,
                "accepts_input={accepts_input:?} take_focus={take_focus}"
            );
        }
    }
}

#[test]
fn popup_send_take_focus_when_advertised() {
    for accepts_input in [true, false] {
        let (mut f, comp) = TestFixture::new_with_compositor();

        let (win_toplevel, win_popup) = f.setup_popup_focus_case(&comp, false, accepts_input, true);
        assert_eq!(f.connection().focused_window, Some(win_toplevel));
        assert_eq!(f.connection().send_take_focus_window, Some(win_popup));
    }
}

#[test]
fn popup_focus_on_map_with_input_hint() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, win_popup) = f.setup_popup_focus_case(&comp, false, true, false);
    assert_eq!(f.connection().focused_window, Some(win_popup));
}

#[test]
fn popup_no_focus_without_input_hint() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (win_toplevel, _) = f.setup_popup_focus_case(&comp, false, false, false);
    assert_eq!(f.connection().focused_window, Some(win_toplevel));
    assert_eq!(f.connection().send_take_focus_window, None);
}

#[track_caller]
fn check_output_position_event(output: &TestObject<WlOutput>, pos: (i32, i32)) {
    let mut geo = None;
    let mut done = false;
    let events = std::mem::take(&mut *output.data.events.lock().unwrap());
    log::debug!("events: {events:?}");
    for event in events {
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                geo = Some((x, y));
            }
            wl_output::Event::Done => {
                done = true;
            }
            _ => {}
        }
    }
    assert!(done, "Did not receive a done event");
    let Some(geo) = geo else {
        panic!("Did not receive any geometry events");
    };
    assert_eq!(geo, pos);
}

#[track_caller]
fn check_output_position_event_xdg(
    xdg_out: &TestObject<ZxdgOutputV1>,
    out: &TestObject<WlOutput>,
    pos: (i32, i32),
    goo_updated: bool,
) {
    let mut done = false;
    let events = std::mem::take(&mut *xdg_out.data.events.lock().unwrap())
        .into_iter()
        .rev();
    for event in events {
        if let zxdg_output_v1::Event::LogicalPosition { x, y } = event {
            assert_eq!(pos, (x, y));
            done = true;
            break;
        }
    }
    assert!(done, "Did not get zxdg_output_v1 logical_position");
    let events = std::mem::take(&mut *out.data.events.lock().unwrap());
    assert_eq!(
        events
            .into_iter()
            .filter(|e| matches!(*e, wl_output::Event::Done))
            .count(),
        goo_updated as usize,
        "Did not get expected wl_output done event"
    );
}

#[test]
fn output_offset_one_output() {
    // If there is only one output, that output is always positioned at 0x0
    let (mut f, _) = TestFixture::new_with_compositor();
    let (output_obj, output) = f.new_output(0, 0);
    f.run();
    f.run();
    check_output_position_event(&output_obj, (0, 0));

    f.testwl.move_output(&output, 500, 100);
    f.run();
    f.run();
    check_output_position_event(&output_obj, (0, 0));

    f.testwl.move_output(&output, -500, -100);
    f.run();
    f.run();
    check_output_position_event(&output_obj, (0, 0));
}

#[test]
fn output_offset_multi_output() {
    // With multiple outputs, the top-most output is on the X-axis, the left-most output is on the
    // Y-axis, and they always maintain relative positioning.
    let (mut f, _) = TestFixture::new_with_compositor();

    let (output_obj_1, output_1) = f.new_output(1000, 0);
    f.run();
    check_output_position_event(&output_obj_1, (0, 0));

    let (output_obj_2, _) = f.new_output(0, 1000);
    f.run();
    f.run();
    check_output_position_event(&output_obj_1, (1000, 0));
    check_output_position_event(&output_obj_2, (0, 1000));

    f.testwl.move_output(&output_1, 1000, 2000);
    f.run();
    f.run();
    check_output_position_event(&output_obj_1, (1000, 1000));
    check_output_position_event(&output_obj_2, (0, 0));

    // Global output offset does not change
    f.testwl.move_output(&output_1, 1000, 1000);
    f.run();
    f.run();
    check_output_position_event(&output_obj_1, (1000, 0));
    assert!(&output_obj_2.data.events.lock().unwrap().is_empty());
}

#[test]
fn output_offset_multi_output_xdg() {
    let (mut f, _) = TestFixture::new_with_compositor();
    let man = f.enable_xdg_output();

    let (output_obj_1, output_1) = f.new_output(0, 0);
    let output_xdg_1 = f.create_xdg_output(&man, output_obj_1.obj.clone());
    f.run();
    std::mem::take(&mut *output_obj_1.data.events.lock().unwrap());
    f.testwl.move_xdg_output(&output_1, 1000, 0);
    f.run();
    f.run();
    check_output_position_event_xdg(&output_xdg_1, &output_obj_1, (0, 0), true);

    let (output_obj_2, output_2) = f.new_output(1000, 1000);
    let output_xdg_2 = f.create_xdg_output(&man, output_obj_2.obj.clone());
    f.run();
    std::mem::take(&mut *output_obj_2.data.events.lock().unwrap());
    f.testwl.move_xdg_output(&output_2, 0, 1000);
    f.run();
    f.run();
    check_output_position_event_xdg(&output_xdg_1, &output_obj_1, (1000, 0), true);
    check_output_position_event_xdg(&output_xdg_2, &output_obj_2, (0, 1000), true);

    f.testwl.move_xdg_output(&output_1, 1000, 2000);
    f.run();
    f.run();
    check_output_position_event_xdg(&output_xdg_1, &output_obj_1, (1000, 1000), true);
    check_output_position_event_xdg(&output_xdg_2, &output_obj_2, (0, 0), true);

    f.testwl.move_xdg_output(&output_1, 1000, 1000);
    f.run();
    f.run();
    check_output_position_event_xdg(&output_xdg_1, &output_obj_1, (1000, 0), false);
    assert!(output_xdg_2.data.events.lock().unwrap().is_empty());
    assert!(output_obj_2.data.events.lock().unwrap().is_empty());
}

#[test]
fn output_offset_remove_output() {
    let (mut f, _) = TestFixture::new_with_compositor();

    let (output_ext_c, output_ext) = f.new_output(0, 0);
    let (output_main_c, _) = f.new_output(1000, 500);
    f.run();
    f.run();

    check_output_position_event(&output_ext_c, (0, 0));
    check_output_position_event(&output_main_c, (1000, 500));

    f.remove_output(output_ext);
    f.run();
    f.run();
    check_output_position_event(&output_main_c, (0, 0));
}

#[test]
fn remove_all_outputs() {
    let (mut f, _) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    f.run();

    f.remove_output(output);
    f.run();
}

#[test]
fn late_output_scale_after_remove_output() {
    let (mut f, _) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    f.run();

    f.remove_output(output.clone());
    output.scale(2);
    output.done();
    f.run();
}

#[test]
fn output_offset_surface_positioning() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    f.new_output(0, 0);
    let (_, output) = f.new_output(500, 100);
    f.run();

    let window = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();

    let mut toplevel_pos = WindowDims {
        x: 500,
        y: 100,
        width: 100,
        height: 100,
    };
    f.assert_window_dimensions(window, toplevel_id, toplevel_pos);

    let popup = Window::new(2);
    let (_, p_id) = f.create_popup(
        &comp,
        PopupBuilder::new(popup, window, toplevel_id).x(510).y(110),
    );
    let mut popup_dims = WindowDims {
        x: 510,
        y: 110,
        width: 50,
        height: 50,
    };
    f.testwl.move_surface_to_output(p_id, &output);
    f.run();
    let data = f.testwl.get_surface_data(p_id).unwrap();
    assert_eq!(
        data.popup().positioner_state.offset,
        testwl::Vec2 { x: 10, y: 10 }
    );
    f.assert_window_dimensions(popup, p_id, popup_dims);

    f.testwl.move_output(&output, 600, 200);
    f.run();
    f.run();

    toplevel_pos.x = 600;
    toplevel_pos.y = 200;
    f.assert_window_dimensions(window, toplevel_id, toplevel_pos);
    let data = f.testwl.get_surface_data(p_id).unwrap();
    assert_eq!(
        data.popup().positioner_state.offset,
        testwl::Vec2 { x: 10, y: 10 }
    );
    popup_dims.x = 610;
    popup_dims.y = 210;
    f.assert_window_dimensions(popup, p_id, popup_dims);

    f.testwl.move_output(&output, -100, -200);
    f.run();
    f.run();

    toplevel_pos.x = 0;
    toplevel_pos.y = 0;
    f.assert_window_dimensions(window, toplevel_id, toplevel_pos);
    let data = f.testwl.get_surface_data(p_id).unwrap();
    assert_eq!(
        data.popup().positioner_state.offset,
        testwl::Vec2 { x: 10, y: 10 }
    );
    popup_dims.x = 10;
    popup_dims.y = 10;
    f.assert_window_dimensions(popup, p_id, popup_dims);
}

/// Rootless Xwayland maps a window again with a new wl_surface. The old
/// surface's output anchor must not carry over to it: the window is anchored
/// to, and positioned on, the output the new surface enters.
#[test]
fn remapped_window_anchors_to_the_output_it_enters() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output_a) = f.new_output(0, 0);
    let (_, output_b) = f.new_output(500, 100);
    f.run();

    let window = Window::new(1);
    let (surface, old_id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(old_id, &output_b);
    f.run();
    let mut dims = WindowDims {
        x: 500,
        y: 100,
        width: 100,
        height: 100,
    };
    f.assert_window_dimensions(window, old_id, dims);

    f.satellite.unmap_window(window);
    surface.obj.destroy();
    f.run();

    let (buffer, surface) = comp.create_surface();
    f.map_window(&comp, window, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    assert_ne!(id, old_id);
    f.testwl
        .configure_toplevel(id, 100, 100, vec![xdg_toplevel::State::Activated]);
    f.run();
    f.testwl.move_surface_to_output(id, &output_a);
    f.run();

    dims.x = 0;
    dims.y = 0;
    f.assert_window_dimensions(window, id, dims);
}

/// Unlike a toplevel, a reused menu or tooltip keeps its output anchor across
/// remaps, so reopening it where the client placed it, on an output other than
/// its parent's, leaves its X window there instead of moving it by the
/// difference between the two outputs.
#[test]
fn reused_popup_on_another_output_is_not_moved_when_reopened() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output_a) = f.new_output(0, 0);
    let (_, output_b) = f.new_output(500, 100);
    f.run();

    let parent = Window::new(1);
    let (_, parent_id) = f.create_toplevel(&comp, parent);
    f.testwl.move_surface_to_output(parent_id, &output_a);
    f.run();

    let popup = Window::new(2);
    let (surface, old_id) = f.create_popup(
        &comp,
        PopupBuilder::new(popup, parent, parent_id).x(20).y(20),
    );
    f.testwl.move_surface_to_output(old_id, &output_b);
    f.run();

    f.satellite.unmap_window(popup);
    surface.obj.destroy();
    f.run();

    // The client puts the menu back where it wants it before mapping it again.
    let dims = WindowDims {
        x: 20,
        y: 20,
        width: 50,
        height: 50,
    };
    f.reconfigure_window(popup, dims, true);

    let (buffer, surface) = comp.create_surface();
    f.map_window(&comp, popup, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    assert_ne!(id, old_id);
    f.testwl.configure_popup(id);
    f.run();
    f.testwl.move_surface_to_output(id, &output_b);
    f.run();

    assert_eq!(f.connection().window(popup).dims, dims);
}

#[test]
fn popup_follows_parent_across_its_own_output_enter() {
    for compositor_scaling in [false, true] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = compositor_scaling;
        let (_, first) = f.new_output(0, 0);
        let (_, second) = f.new_output(500, 100);
        f.run();
        let parent = Window::new(1);
        let (_, parent_id) = f.create_toplevel(&comp, parent);
        f.testwl.move_surface_to_output(parent_id, &second);
        f.run();

        let popup = Window::new(2);
        let (_, popup_id) = f.create_popup(
            &comp,
            PopupBuilder::new(popup, parent, parent_id).x(510).y(110),
        );
        // No enter for the popup yet: the X11 offset must follow its real xdg parent.
        f.testwl.move_output(&second, 600, 200);
        f.run();
        f.run();
        let dims = f.connection().window(popup).dims;
        assert_eq!((dims.x, dims.y), (610, 210));

        // Entering another output changes membership, but X11 coordinates
        // remain relative to the selected parent.
        f.testwl.move_surface_to_output(popup_id, &first);
        f.run();
        let dims = f.connection().window(popup).dims;
        assert_eq!((dims.x, dims.y), (610, 210));
        f.testwl.move_output(&second, 700, 300);
        f.run();
        f.run();
        let dims = f.connection().window(popup).dims;
        assert_eq!((dims.x, dims.y), (710, 310));
    }
}

#[test]
fn output_offset_xdg_override() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.new_output(0, 0);
    f.run();

    let (output_obj, output) = f.new_output(500, 100);
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(id, &output);
    f.run();

    let test_position = |f: &TestFixture<_>, x, y| {
        let data = &f.connection().windows[&window];
        assert_eq!(data.dims.x, x);
        assert_eq!(data.dims.y, y);
    };
    test_position(&f, 500, 100);

    let man = f.enable_xdg_output();
    f.create_xdg_output(&man, output_obj.obj.clone());
    f.testwl.move_xdg_output(&output, 0, 0);
    f.run();
    test_position(&f, 0, 0);

    f.testwl.move_xdg_output(&output, 1000, 22);
    f.run();
    test_position(&f, 1000, 22);

    f.testwl.move_output(&output, 600, 200);
    f.run();
    f.run();
    test_position(&f, 1000, 22);
}

#[test]
fn output_offset_negative_position() {
    let mut f = TestFixture::new();
    std::mem::take(&mut *f.registry.data.events.lock().unwrap());
    let (output, _) = f.new_output(-500, -500);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 0));

    let (output2, _) = f.new_output(0, 0);
    f.run();
    f.run();
    check_output_position_event(&output2, (500, 500));
    assert!(output.data.events.lock().unwrap().is_empty());

    let (output3, _) = f.new_output(500, 500);
    f.run();
    f.run();
    check_output_position_event(&output3, (1000, 1000));
    assert!(output.data.events.lock().unwrap().is_empty());
    assert!(output2.data.events.lock().unwrap().is_empty());
}

#[test]
fn output_offset_negative_position_update() {
    let mut f = TestFixture::new();
    std::mem::take(&mut *f.registry.data.events.lock().unwrap());

    let (output, _) = f.new_output(-500, -500);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 0));

    let (output2, _) = f.new_output(0, -1000);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 500));
    check_output_position_event(&output2, (500, 0));

    let (output3, o3) = f.new_output(-1000, 0);
    f.run();
    f.run();
    check_output_position_event(&output, (500, 500));
    check_output_position_event(&output2, (1000, 0));
    check_output_position_event(&output3, (0, 1000));

    f.testwl.move_output(&o3, 0, 0);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 500));
    check_output_position_event(&output2, (500, 0));
    check_output_position_event(&output3, (500, 1000));
}

#[test]
fn output_offset_negative_position_update_xdg() {
    let mut f = TestFixture::new();
    std::mem::take(&mut *f.registry.data.events.lock().unwrap());
    let xdg = f.enable_xdg_output();

    let (output, _) = f.new_output(-500, -500);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 0));

    let (output2, output_s) = f.new_output(0, 0);
    let xdg_output = f.create_xdg_output(&xdg, output2.obj.clone());
    f.run();
    std::mem::take(&mut *output2.data.events.lock().unwrap());
    f.testwl.move_xdg_output(&output_s, 0, -1000);
    f.run();
    f.run();
    check_output_position_event(&output, (0, 500));
    check_output_position_event_xdg(&xdg_output, &output2, (500, 0), true);
}

#[test]
fn popup_slide_preserves_unslid_pixels() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();
    let parent = Window::new(1);
    let (_, parent_id) = f.create_toplevel(&comp, parent);
    f.testwl.move_surface_to_output(parent_id, &output);
    f.run();

    let popup = Window::new(2);
    let dims = WindowDims {
        x: 180,
        y: 51,
        width: 61,
        height: 49,
    };
    let (buffer, surface) = comp.create_surface();
    f.new_window(
        popup,
        true,
        WindowData {
            mapped: true,
            dims,
            ..Default::default()
        },
    );
    f.map_window(&comp, popup, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    let requested = f
        .testwl
        .get_surface_data(id)
        .unwrap()
        .popup()
        .positioner_state
        .offset;
    assert_eq!(requested, testwl::Vec2 { x: 90, y: 26 });
    f.testwl.configure_popup_at(
        id,
        testwl::Vec2 {
            x: 69,
            y: requested.y,
        },
    );
    f.run();
    assert_eq!(
        f.connection().window(popup).dims,
        WindowDims { x: 138, ..dims }
    );
}

#[test]
fn reconfigure_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, t_id) = f.create_toplevel(&comp, toplevel);

    let popup = Window::new(2);
    let (_, p_id) = f.create_popup(&comp, PopupBuilder::new(popup, toplevel, t_id).x(20).y(40));

    let new_dims = WindowDims {
        x: 40,
        y: 60,
        width: 80,
        height: 100,
    };
    f.reconfigure_window(popup, new_dims, true);
    f.run();
    f.run();
    f.assert_window_dimensions(popup, p_id, new_dims);
}

#[test]
fn reconfigure_popup_after_map() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    f.create_toplevel(&comp, toplevel);

    let popup = Window::new(2);
    let old_dims = WindowDims {
        x: 20,
        y: 40,
        width: 10,
        height: 10,
    };
    let new_dims = WindowDims {
        x: 40,
        y: 60,
        width: 80,
        height: 100,
    };

    let (buffer, surface) = comp.create_surface();
    let popup_data = WindowData {
        mapped: true,
        dims: old_dims,
        fullscreen: false,
        maximized: false,
    };
    f.new_window(popup, true, popup_data);
    f.satellite.map_window(popup);
    f.reconfigure_window(popup, new_dims, true);
    f.associate_window(&comp, popup, &surface);
    f.run();
    surface
        .send_request(Req::<WlSurface>::Attach {
            buffer: Some(buffer.obj.clone()),
            x: 0,
            y: 0,
        })
        .unwrap();
    f.run();
    let p_id = f.check_new_surface();
    f.testwl.configure_popup(p_id);
    f.run();
    f.assert_window_dimensions(popup, p_id, new_dims);
}

#[test]
fn drag_around_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, t_id) = f.create_toplevel(&comp, toplevel);

    let popup = Window::new(2);
    let (_, p_id) = f.create_popup(&comp, PopupBuilder::new(popup, toplevel, t_id).x(0).y(0));

    let before_counter = f.connection().set_window_dims_counter;
    let mut new_dims = WindowDims {
        x: 0,
        y: 0,
        width: 10,
        height: 10,
    };
    for _ in 0..10 {
        new_dims.x += 5;
        new_dims.y += 5;
        f.reconfigure_window(popup, new_dims, true);
    }
    f.run();
    f.run();
    f.assert_window_dimensions(popup, p_id, new_dims);

    let after_counter = f.connection().set_window_dims_counter;
    assert_eq!(before_counter + 1, after_counter);
}

#[test]
fn reconfigure_toplevel() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, surface) = f.create_toplevel(&comp, toplevel);

    let mut dims = WindowDims {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };
    f.assert_window_dimensions(toplevel, surface, dims);

    dims.width = 80;
    dims.height = 120;
    let final_dims = dims;
    // A toplevel can be resized, but not change position
    dims.x = 20;
    dims.y = 20;
    f.reconfigure_window(toplevel, dims, false);
    f.run();
    f.run();

    f.assert_window_dimensions(toplevel, surface, final_dims);
}

type EventMatcher<'a, Event> = Box<dyn FnMut(&Event) -> bool + 'a>;
#[track_caller]
fn events_check<Event: std::fmt::Debug, const N: usize>(
    mut it: impl Iterator<Item = Event>,
    mut matchers: [EventMatcher<'_, Event>; N],
) {
    for (idx, matcher) in matchers.iter_mut().enumerate() {
        let item = it.next();
        if item.is_none() {
            panic!("event {idx} does not exist");
        }
        if !matcher(item.as_ref().unwrap()) {
            panic!("event {idx} was wrong ({item:?})");
        }
    }

    let mut remaining = it.peekable();
    if remaining.peek().is_some() {
        panic!("remaining events: {:?}", remaining.collect::<Vec<_>>());
    }
}

#[test]
fn tablet_added_after_disconnect_leaves_no_child_entities() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let _seat = TestObject::<ZwpTabletSeatV2>::from_request(
        &comp.tablet_man.obj,
        zwp_tablet_manager_v2::Request::GetTabletSeat {
            seat: comp.seat.obj,
        },
    );
    f.run();

    // Disconnect Xwayland after testwl sends the devices, before satellite forwards them.
    let state = &mut f.satellite.inner;
    let before = state.world.len();
    let read = state.queue.prepare_read().unwrap();
    assert!(read.read().unwrap() > 0);
    assert!(state.queue.dispatch_pending(&mut state.world).unwrap() > 0);
    drop(f.xwls_connection);
    f.xwls_display.dispatch_clients(state).unwrap();
    f.satellite.handle_clientside_events();
    f.satellite.world.flush();
    f.satellite.handle_clientside_events();
    assert_eq!(f.satellite.world.len(), before);
}

#[test]
fn tablet_seat_forwards_devices_and_pad_controls() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let seat = TestObject::<ZwpTabletSeatV2>::from_request(
        &comp.tablet_man.obj,
        zwp_tablet_manager_v2::Request::GetTabletSeat {
            seat: comp.seat.obj,
        },
    );
    f.wait_for_event(&seat.data, |e| {
        matches!(e, zwp_tablet_seat_v2::Event::PadAdded { .. })
    });

    let events = std::mem::take(&mut *seat.data.events.lock().unwrap()).into_iter();
    let (mut tab_id, mut tool_id, mut pad_id) = (None, None, None);
    events_check(
        events,
        [
            Box::new(|e| match e {
                zwp_tablet_seat_v2::Event::TabletAdded { id } => {
                    tab_id = Some(id.clone());
                    true
                }
                _ => false,
            }),
            Box::new(|e| match e {
                zwp_tablet_seat_v2::Event::ToolAdded { id } => {
                    tool_id = Some(id.clone());
                    true
                }
                _ => false,
            }),
            Box::new(|e| match e {
                zwp_tablet_seat_v2::Event::PadAdded { id } => {
                    pad_id = Some(id.clone());
                    true
                }
                _ => false,
            }),
        ],
    );
    let (tab_id, tool_id, pad_id) = (tab_id.unwrap(), tool_id.unwrap(), pad_id.unwrap());

    let tab_data = f.object_data(&tab_id);
    f.wait_for_event(&tab_data, |e| matches!(e, zwp_tablet_v2::Event::Done));
    let tab_events = std::mem::take(&mut *tab_data.events.lock().unwrap()).into_iter();
    events_check(
        tab_events,
        [
            Box::new(|e| matches!(e, zwp_tablet_v2::Event::Name { name } if name == "tabby")),
            Box::new(|e| matches!(e, zwp_tablet_v2::Event::Done)),
        ],
    );

    let tool_data = f.object_data(&tool_id);
    f.wait_for_event(&tool_data, |e| matches!(e, zwp_tablet_tool_v2::Event::Done));
    let tool_events = std::mem::take(&mut *tool_data.events.lock().unwrap()).into_iter();
    events_check(
        tool_events,
        [
            Box::new(|e| {
                matches!(
                    e,
                    zwp_tablet_tool_v2::Event::Type {
                        tool_type: WEnum::Value(zwp_tablet_tool_v2::Type::Finger)
                    }
                )
            }),
            Box::new(|e| matches!(e, zwp_tablet_tool_v2::Event::Done)),
        ],
    );

    let pad_data = f.object_data(&pad_id);
    f.wait_for_event(&pad_data, |e| matches!(e, zwp_tablet_pad_v2::Event::Done));
    let pad_events = std::mem::take(&mut *pad_data.events.lock().unwrap()).into_iter();
    let mut group = None;
    events_check(
        pad_events,
        [
            Box::new(|e| matches!(e, zwp_tablet_pad_v2::Event::Buttons { buttons: 5 })),
            Box::new(|e| match e {
                zwp_tablet_pad_v2::Event::Group { pad_group } => {
                    group = Some(pad_group.clone());
                    true
                }
                _ => false,
            }),
            Box::new(|e| matches!(e, zwp_tablet_pad_v2::Event::Done)),
        ],
    );

    let group = group.unwrap();
    let g_data = f.object_data(&group);
    f.wait_for_event(&g_data, |e| {
        matches!(e, zwp_tablet_pad_group_v2::Event::Done)
    });
    let g_events = std::mem::take(&mut *g_data.events.lock().unwrap()).into_iter();
    events_check(
        g_events,
        [
            Box::new(|e| {
                matches!(e,
                zwp_tablet_pad_group_v2::Event::Buttons { buttons } if buttons.is_empty())
            }),
            Box::new(|e| matches!(e, zwp_tablet_pad_group_v2::Event::Ring { .. })),
            Box::new(|e| matches!(e, zwp_tablet_pad_group_v2::Event::Strip { .. })),
            Box::new(|e| matches!(e, zwp_tablet_pad_group_v2::Event::Done)),
        ],
    )
}

#[test]
fn fullscreen_heuristic() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, output) = f.new_output(0, 0);

    let window1 = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window1);
    f.testwl.move_surface_to_output(id, &output);
    f.run();

    let mut check_fullscreen = |id, override_redirect| {
        let window = Window::new(id);
        let (buffer, surface) = comp.create_surface();
        let data = WindowData {
            mapped: true,
            dims: WindowDims {
                x: 0,
                y: 0,
                // Outputs default to 1000x1000 in testwl
                width: 1000,
                height: 1000,
            },
            fullscreen: false,
            maximized: false,
        };
        f.new_window(window, override_redirect, data);
        f.map_window(&comp, window, &surface.obj, &buffer);
        f.run();
        let id = f.check_new_surface();
        let surface_data = f.testwl.get_surface_data(id).unwrap();
        assert!(
            surface_data.surface
                == f.testwl
                    .get_object::<s_proto::wl_surface::WlSurface>(id)
                    .unwrap()
        );

        let Some(testwl::SurfaceRole::Toplevel(toplevel_data)) = &surface_data.role else {
            panic!("Expected toplevel, got {:?}", surface_data.role);
        };

        assert!(
            toplevel_data
                .states
                .contains(&xdg_toplevel::State::Fullscreen),
            "states: {:?}",
            toplevel_data.states
        );
    };

    check_fullscreen(2, false);
    check_fullscreen(3, true);
}

#[test]
fn scaled_output_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    let scale = 2;
    output.scale(scale);
    output.done();
    f.run();
    f.run();

    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();

    let popup = Window::new(2);
    let builder = PopupBuilder::new(popup, toplevel, toplevel_id)
        .x(50)
        .y(50)
        .scale(scale);
    let initial_dims = builder.dims;
    let (_, popup_id) = f.create_popup(&comp, builder);
    f.testwl.move_surface_to_output(popup_id, &output);
    f.run();
    assert_eq!(
        initial_dims,
        f.connection().window(popup).dims,
        "X11 dimensions changed after configure"
    );
}

#[test]
fn fractional_scale_popup() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);

    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    let surface_data = f
        .testwl
        .get_surface_data(toplevel_id)
        .expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");

    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();
    f.run();

    let popup = Window::new(2);
    let builder = PopupBuilder::new(popup, toplevel, toplevel_id)
        .x(60)
        .y(60)
        .width(61)
        .height(61)
        .scale(1.5);
    let initial_dims = builder.dims;
    f.create_popup(&comp, builder);
    f.run();
    assert_eq!(
        initial_dims,
        f.connection().window(popup).dims,
        "X11 dimensions changed after configure"
    );
}

#[test]
fn scaled_output_small_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();

    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();

    let popup = Window::new(2);
    let builder = PopupBuilder::new(popup, toplevel, toplevel_id)
        .x(50)
        .y(50)
        .width(1)
        .height(1)
        .check_size_and_pos(false);

    let (_, popup_id) = f.create_popup(&comp, builder);
    f.testwl.move_surface_to_output(popup_id, &output);
    // Dimensions are asserted positive in set_window_dims
    f.run();
}

#[test]
fn fractional_scale_small_popup() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();

    let (_, output) = f.new_output(0, 0);
    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    let data = f.testwl.get_surface_data(toplevel_id).unwrap();
    let fractional = data
        .fractional
        .as_ref()
        .expect("Missing fracitonal scale data");
    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();
    f.run();

    {
        let data = f.testwl.get_surface_data(toplevel_id).unwrap();
        let viewport = data.viewport.as_ref().expect("Missing viewport");
        assert_eq!(viewport.width, 67);
        assert_eq!(viewport.height, 67);
    }

    f.reconfigure_window(
        toplevel,
        WindowDims {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        false,
    );
    f.run();

    let popup = Window::new(2);
    let builder = PopupBuilder::new(popup, toplevel, toplevel_id)
        .width(1)
        .height(1)
        .check_size_and_pos(false);

    let (_, popup_id) = f.create_popup(&comp, builder);

    let data = f
        .testwl
        .get_surface_data(popup_id)
        .expect("Missing popup data");
    let pos = &data.popup().positioner_state;
    assert_eq!(pos.size.unwrap(), testwl::Vec2 { x: 1, y: 1 });
    assert_eq!(
        pos.anchor_rect.as_ref().unwrap().size,
        testwl::Vec2 { x: 1, y: 1 }
    );

    let dims = WindowDims {
        x: 0,
        y: 0,
        width: 2,
        height: 1,
    };
    f.reconfigure_window(popup, dims, true);
    f.run();

    let dims = f.connection().window(popup).dims;
    assert!(dims.width > 0);
    assert!(dims.height > 0);

    let data = f
        .testwl
        .get_surface_data(popup_id)
        .expect("Missing popup data");
    let pos = &data.popup().positioner_state;
    assert_eq!(pos.size.unwrap(), testwl::Vec2 { x: 1, y: 1 });
}

#[test]
fn reconfigure_dimensions_never_zero() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();

    let (_, output) = f.new_output(0, 0);
    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);
    let data = f.testwl.get_surface_data(toplevel_id).unwrap();
    let fractional = data
        .fractional
        .as_ref()
        .expect("Missing fracitonal scale data");
    fractional.preferred_scale(30); // 0.25 scale

    f.testwl.move_surface_to_output(toplevel_id, &output);
    f.run();
    f.run();

    f.testwl.configure_toplevel(toplevel_id, 1, 1, vec![]);
    // Dimensions are asserted positive in set_window_dims
    f.run();
}

#[test]
fn toplevel_size_limits_scaled() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();

    let window = Window::new(1);
    let (buffer, surface) = comp.create_surface();
    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            width: 50,
            height: 50,
            ..Default::default()
        },
        fullscreen: false,
        maximized: false,
    };
    f.new_window(window, false, data);
    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: Some(WinSize {
                width: 20,
                height: 20,
            }),
            max_size: Some(WinSize {
                width: 100,
                height: 100,
            }),
        },
    );

    f.map_window(&comp, window, &surface.obj, &buffer);
    f.run();

    let id = f.check_new_surface();

    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(toplevel.min_size, Some(testwl::Vec2 { x: 10, y: 10 }));
    assert_eq!(toplevel.max_size, Some(testwl::Vec2 { x: 50, y: 50 }));

    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: Some(WinSize {
                width: 40,
                height: 40,
            }),
            max_size: Some(WinSize {
                width: 200,
                height: 200,
            }),
        },
    );
    f.run();
    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(toplevel.min_size, Some(testwl::Vec2 { x: 20, y: 20 }));
    assert_eq!(toplevel.max_size, Some(testwl::Vec2 { x: 100, y: 100 }));

    // test sizing with decorations
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 100, 100, vec![]);
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(
        toplevel.min_size,
        Some(testwl::Vec2 {
            x: 20,
            y: 20 + bar_h
        })
    );
    assert_eq!(
        toplevel.max_size,
        Some(testwl::Vec2 {
            x: 100,
            y: 100 + bar_h
        })
    );

    // Try unsetting size hints one after another
    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: Some(WinSize {
                width: 40,
                height: 40,
            }),
            max_size: None,
        },
    );
    f.run();
    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(
        toplevel.min_size,
        Some(testwl::Vec2 {
            x: 20,
            y: 20 + bar_h
        })
    );
    assert_eq!(toplevel.max_size, None);

    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: None,
            max_size: None,
        },
    );
    f.run();
    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(toplevel.min_size, None);
    assert_eq!(toplevel.max_size, None);
}

#[test]
fn subpopup_positioning() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let win_toplevel = Window::new(1);
    let (_, id_toplevel) = f.create_toplevel(&comp, win_toplevel);

    f.testwl.move_pointer_to(id_toplevel, 0.0, 0.0);
    f.run();

    let win_popup = Window::new(2);
    let (_, id_popup) = f.create_popup(
        &comp,
        PopupBuilder::new(win_popup, win_toplevel, id_toplevel)
            .x(25)
            .y(25),
    );

    f.testwl.move_pointer_to(id_popup, 1.0, 1.0);
    f.run();

    let win_subpopup = Window::new(3);

    f.create_popup(
        &comp,
        PopupBuilder::new(win_subpopup, win_toplevel, id_toplevel)
            .x(50)
            .y(50),
    );

    let dims = f.connection().window(win_subpopup).dims;
    assert_eq!(dims.x, 50);
    assert_eq!(dims.y, 50);
}

#[test]
fn transient_for_toplevel() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, toplevel_id) = f.create_toplevel(&comp, toplevel);

    let sub_toplevel = Window::new(2);
    let (buffer, surface) = comp.create_surface();
    f.new_window(
        sub_toplevel,
        false,
        WindowData {
            mapped: true,
            dims: WindowDims {
                width: 50,
                height: 50,
                ..Default::default()
            },
            fullscreen: false,
            maximized: false,
        },
    );

    f.satellite.set_transient_for(sub_toplevel, Some(toplevel));
    f.map_window(&comp, sub_toplevel, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    let toplevel_data = f.testwl.get_surface_data(toplevel_id).unwrap();
    let sub_data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(
        sub_data.toplevel().parent,
        Some(toplevel_data.toplevel().toplevel.clone())
    );
}

#[test]
fn touch_fractional_scale() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let touch = TestObject::<WlTouch>::from_request(&comp.seat.obj, wl_seat::Request::GetTouch {});
    f.run();

    let toplevel = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, toplevel);
    f.testwl.move_surface_to_output(id, &output);

    let data = f.testwl.get_surface_data(id).unwrap();
    let server_surface = data.surface.clone();
    let fractional = data.fractional.as_ref().cloned().unwrap();

    let do_touch = |f: &mut TestFixture<_>, x, y| {
        f.testwl.touch().down(0, 0, &server_surface, 0, x, y);
        f.testwl.touch().shape(0, 10.0, 6.0);
        f.testwl.touch().orientation(0, -30.0);
        f.testwl.touch().up(1, 1, 0);
        f.testwl.touch().frame();
        f.testwl.dispatch();
        f.run();
        f.run();
        let events = &mut touch.data.events.lock().unwrap();
        let [
            wl_touch::Event::Down { x, y, .. },
            wl_touch::Event::Shape {
                id: 0,
                major,
                minor,
            },
            wl_touch::Event::Orientation {
                id: 0,
                orientation: -30.0,
            },
            wl_touch::Event::Up { id: 0, .. },
            wl_touch::Event::Frame,
        ] = events.as_slice()
        else {
            panic!("Unexpected touch events: {events:?}");
        };
        let point = (*x, *y, *major, *minor);
        events.clear();
        point
    };

    assert_eq!(do_touch(&mut f, 20.0, 40.0), (20.0, 40.0, 10.0, 6.0));

    fractional.preferred_scale(180); // 1.5 scale
    f.run();
    assert_eq!(do_touch(&mut f, 20.0, 40.0), (30.0, 60.0, 15.0, 9.0));
}

#[test]
fn touch_surface_removal_cancels_the_last_contact() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let touch = TestObject::<WlTouch>::from_request(&comp.seat.obj, wl_seat::Request::GetTouch {});
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);
    let host = f.testwl.get_surface_data(id).unwrap().surface.clone();
    f.testwl.touch().down(1, 1, &host, 7, 4.0, 5.0);
    f.testwl.touch().frame();
    f.testwl.dispatch();
    f.run();
    f.run();
    f.satellite.unmap_window(win);
    surface.obj.destroy();
    f.run();
    f.testwl.touch().motion(2, 7, 15.0, 25.0);
    f.testwl.touch().shape(7, 10.0, 6.0);
    f.testwl.touch().orientation(7, 45.0);
    f.testwl.touch().up(2, 3, 7);
    f.testwl.touch().frame();
    f.testwl.dispatch();
    f.run();
    f.run();
    assert!(matches!(
        touch.data.events.lock().unwrap().as_slice(),
        [
            wl_touch::Event::Down { id: 7, .. },
            wl_touch::Event::Frame,
            wl_touch::Event::Cancel,
        ]
    ));
}

#[test]
fn touch_contacts_and_pointer_keep_independent_focus() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let touch = TestObject::<WlTouch>::from_request(&comp.seat.obj, wl_seat::Request::GetTouch {});
    let (_, a) = f.create_toplevel(&comp, Window::new(1));
    let (_, b) = f.create_toplevel(&comp, Window::new(2));
    let surface_a = f.testwl.get_surface_data(a).unwrap().surface.clone();
    let surface_b = f.testwl.get_surface_data(b).unwrap().surface.clone();
    let b_entity = f.satellite.windows[&Window::new(2)];
    f.satellite
        .world
        .get::<&mut super::event::SurfaceScaleFactor>(b_entity)
        .unwrap()
        .0 = 2.0;

    f.testwl.move_pointer_to(a, 1.0, 2.0);
    f.testwl.touch().down(1, 1, &surface_a, 3, 1.0, 2.0);
    f.testwl.touch().down(2, 2, &surface_b, 7, 1.0, 2.0);
    f.testwl.touch().motion(3, 3, 4.0, 5.0);
    f.testwl.touch().motion(4, 7, 6.0, 7.0);
    f.testwl.touch().up(3, 5, 7);
    f.testwl.touch().motion(6, 3, 8.0, 9.0);
    f.testwl.touch().frame();
    f.testwl.pointer().motion(7, 10.0, 11.0);
    f.testwl.touch().cancel();
    f.testwl.pointer().motion(8, 12.0, 13.0);
    f.testwl.pointer().frame();
    f.testwl.dispatch();
    f.run();
    f.run();

    let events = touch.data.events.lock().unwrap();
    let motions: Vec<_> = events
        .iter()
        .filter_map(|ev| match ev {
            wl_touch::Event::Motion { id, x, y, .. } => Some((*id, *x, *y)),
            _ => None,
        })
        .collect();
    assert_eq!(motions, [(3, 4.0, 5.0), (7, 12.0, 14.0), (3, 8.0, 9.0)]);
    assert!(matches!(events.last(), Some(wl_touch::Event::Cancel)));
    let motions: Vec<_> = pointer
        .data
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            Ev::<WlPointer>::Motion {
                surface_x,
                surface_y,
                ..
            } => Some((*surface_x, *surface_y)),
            _ => None,
        })
        .collect();
    assert_eq!(motions, [(10.0, 11.0), (12.0, 13.0)]);
}

#[test]
fn touch_release_only_retires_its_own_contacts() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let old = TestObject::<WlTouch>::from_request(&comp.seat.obj, wl_seat::Request::GetTouch {});
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    let surface = f.testwl.get_surface_data(id).unwrap().surface.clone();
    f.testwl.touch().down(1, 1, &surface, 0, 2.0, 3.0);
    f.testwl.dispatch();
    f.run();
    f.run();
    old.obj.release();
    f.run();
    assert_eq!(
        f.satellite
            .world
            .query::<&super::event::TouchFocus>()
            .iter()
            .count(),
        0
    );

    let touch = TestObject::<WlTouch>::from_request(&comp.seat.obj, wl_seat::Request::GetTouch {});
    f.run();
    f.testwl.touch().down(2, 2, &surface, 0, 4.0, 5.0);
    f.testwl.touch().up(3, 3, 0);
    f.testwl.dispatch();
    f.run();
    f.run();
    assert!(matches!(
        touch.data.events.lock().unwrap().as_slice(),
        [
            wl_touch::Event::Down { id: 0, .. },
            wl_touch::Event::Up { id: 0, .. },
        ]
    ));
}

#[test]
fn tablet_tool_fractional_scale() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let toplevel = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, toplevel);
    let surface_data = f.testwl.get_surface_data(id).unwrap();
    let fractional = surface_data.fractional.as_ref().cloned().unwrap();
    let server_surface = surface_data.surface.clone();
    f.testwl.move_surface_to_output(id, &output);

    let seat = TestObject::<ZwpTabletSeatV2>::from_request(
        &comp.tablet_man.obj,
        zwp_tablet_manager_v2::Request::GetTabletSeat {
            seat: comp.seat.obj,
        },
    );
    f.wait_for_event(&seat.data, |e| {
        matches!(e, zwp_tablet_seat_v2::Event::ToolAdded { .. })
    });

    let mut tool = None;
    for event in seat.data.events.lock().unwrap().drain(..) {
        if let zwp_tablet_seat_v2::Event::ToolAdded { id } = event {
            tool = Some(id.clone());
            break;
        }
    }

    let client_tool = tool.expect("Didn't get tool");
    let client_data = f.object_data(&client_tool);
    f.wait_for_event(&client_data, |e| {
        matches!(e, zwp_tablet_tool_v2::Event::Done)
    });
    let server_tool = f.testwl.tablet_tool().clone();
    let tablet = f.testwl.tablet().clone();

    let get_motion = || {
        let events = &mut *client_data.events.lock().unwrap();
        let event = events.pop();
        let Some(zwp_tablet_tool_v2::Event::Motion { x, y }) = event else {
            panic!("Didn't get motion event: {event:?}");
        };
        (x, y)
    };

    server_tool.proximity_in(0, &tablet, &server_surface);
    server_tool.motion(20.0, 40.0);
    f.testwl.dispatch();
    f.run();
    f.run();

    let (x, y) = get_motion();
    assert_eq!(x, 20.0);
    assert_eq!(y, 40.0);

    fractional.preferred_scale(180); // 1.5 scale
    server_tool.proximity_in(0, &tablet, &server_surface);
    server_tool.motion(20.0, 40.0);
    f.testwl.dispatch();
    f.run();
    f.run();

    let (x, y) = get_motion();
    assert_eq!(x, 20.0 * 1.5);
    assert_eq!(y, 40.0 * 1.5);
}

#[test]
fn output_updated_before_x_connection() {
    let mut f = EarlyTestFixture::new_early_with_options(SetupOptions::default());
    let comp = f.compositor();
    let (_, output) = f.new_output(-20, -20);

    let mut f = f.upgrade_connection(FakeXConnection::default());

    let window = Window::new(1);
    let (_, surface_id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(surface_id, &output);
    f.run();
    f.run();
    let data = &f.connection().windows[&window];
    assert_eq!(data.dims.x, 0);
    assert_eq!(data.dims.y, 0);
}

#[test]
fn quick_empty_data_offer() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlKeyboard>::from_request(&comp.seat.obj, wl_seat::Request::GetKeyboard {});
    let win = Window::new(1);
    let (_surface, _id) = f.create_toplevel(&comp, win);
    f.testwl.create_offer(
        SelectionKind::Clipboard,
        vec![testwl::PasteData {
            mime_type: "text".to_string(),
            data: b"abc".to_vec(),
        }],
    );
    f.testwl.empty_data_offer();
    f.run();

    let selection = f.satellite.new_selection::<Clipboard>();
    assert!(selection.is_none());
}

#[test]
fn quick_destroy_window_with_serial() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    let window = Window::new(1);
    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            x: 0,
            y: 0,
            width: 50,
            height: 50,
        },
        fullscreen: false,
        maximized: false,
    };
    f.new_window(window, false, data);
    f.satellite.map_window(window);

    let (_, surface) = comp.create_surface();
    let xwl = TestObject::<XwaylandSurfaceV1>::from_request(
        &comp.shell.obj,
        Req::<XwaylandShellV1>::GetXwaylandSurface {
            surface: surface.clone(),
        },
    );

    let serial = f.surface_serial;
    let serial_lo = (serial & 0xFF) as u32;
    let serial_hi = ((serial >> 8) & 0xFF) as u32;
    xwl.send_request(Req::<XwaylandSurfaceV1>::SetSerial {
        serial_lo,
        serial_hi,
    })
    .unwrap();
    f.satellite
        .set_window_serial(window, [serial_lo, serial_hi]);
    f.satellite.unmap_window(window);
    f.satellite.destroy_window(window);
    f.run();

    let id = f.testwl.last_created_surface_id().unwrap();
    let surface_data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        surface_data.role.is_none(),
        "Surface unexpectedly has role: {:?}",
        surface_data.role
    );
}

#[test]
fn scaled_pointer_lock_position_hint() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});

    let (_, output) = f.new_output(0, 0);
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);
    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(id, &output);
    f.run();
    f.run();

    let locked_pointer = TestObject::<ZwpLockedPointerV1>::from_request(
        &comp.pointer_constraints.obj,
        zwp_pointer_constraints_v1::Request::LockPointer {
            surface: surface.obj.clone(),
            pointer: pointer.obj.clone(),
            region: None,
            lifetime: WEnum::Value(zwp_pointer_constraints_v1::Lifetime::Persistent),
        },
    );
    locked_pointer.set_cursor_position_hint(75.0, 75.0);
    surface.commit();
    f.run();
    f.run();

    let lock_data = f
        .testwl
        .locked_pointer()
        .expect("Missing locked pointer data");
    assert_eq!(lock_data.surface, id);
    assert_eq!(
        lock_data.cursor_hint,
        Some(testwl::Vec2f { x: 50.0, y: 50.0 })
    );
    let fractional = f
        .testwl
        .get_surface_data(id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap();
    fractional.preferred_scale(240);
    f.testwl.dispatch();
    f.run();
    f.run();
    assert_eq!(
        f.testwl.locked_pointer().unwrap().cursor_hint,
        Some(testwl::Vec2f { x: 37.5, y: 37.5 })
    );
}

#[test]
fn fractional_preference_without_xdg_output() {
    for before_enter in [false, true] {
        let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
        f.satellite.compositor_scaling = true;
        let comp = f.compositor();
        let (_, output) = f.new_output(0, 0);
        output.scale(2);
        output.done();
        let (_, id) = f.create_toplevel(&comp, Window::new(1));
        let fractional = f
            .testwl
            .get_surface_data(id)
            .unwrap()
            .fractional
            .clone()
            .unwrap();
        if before_enter {
            fractional.preferred_scale(180);
        }
        f.testwl.move_surface_to_output(id, &output);
        if !before_enter {
            fractional.preferred_scale(180);
        }
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 1.5);

        output.scale(2);
        output.done();
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 1.5);

        output.scale(1);
        output.done();
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 1.0);
    }
}

#[test]
fn ambiguous_fractional_preferences_do_not_replace_monitor_scales() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    f.satellite.compositor_scaling = true;
    let comp = f.compositor();
    let (_, left) = f.new_output(0, 0);
    let (_, right) = f.new_output(1000, 0);
    for output in [&left, &right] {
        output.scale(2);
        output.done();
    }
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    let data = f.testwl.get_surface_data(id).unwrap();
    let fractional = data.fractional.clone().unwrap();
    f.testwl.move_surface_to_output(id, &left);
    fractional.preferred_scale(150);
    f.testwl.move_surface_to_output(id, &right);
    fractional.preferred_scale(150);
    f.testwl.dispatch();
    f.run();
    // Both integer scales are 2. A preference during the transition cannot
    // tell us which of the monitors would be safe to downscale.
    assert_eq!(f.satellite.global_scale, 2.0);
    left.scale(1);
    left.done();
    fractional.preferred_scale(180);
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
    fractional.preferred_scale(120);
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
}

#[test]
fn narrow_logical_output_uses_the_more_precise_axis() {
    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let manager = f.enable_xdg_output();
    let (wl, host) = f.new_output(0, 0);
    let _xdg = f.create_xdg_output(&manager, wl.obj.clone());
    let xdg = f.testwl.get_xdg_output(&host).unwrap();
    host.mode(s_proto::wl_output::Mode::Current, 320, 1920, 60_000);
    xdg.logical_size(116, 698);
    host.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.75);
    // A later integer wl_output.scale must not overwrite exact geometry.
    host.scale(3);
    host.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.75);
}

#[test]
fn legacy_output_fallback_retains_the_surviving_scale() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, low) = f.new_output(0, 0);
    let (_, high) = f.new_output(1000, 0);
    high.scale(2);
    high.done();
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &high);
    f.testwl.add_surface_to_output(id, &low);
    f.run();
    assert_eq!(f.connection().window(Window::new(1)).dims.x, 1000);
    f.remove_output(high);
    assert_eq!(f.satellite.global_scale, 1.0);
    assert_eq!(f.connection().window(Window::new(1)).dims.x, 0);
    low.scale(3);
    low.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 3.0);
}

#[test]
fn wide_output_offsets_saturate_at_the_wire_format() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, _left) = f.new_output(i32::MIN, 0);
    let (_, right) = f.new_output(i32::MAX, 0);
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &right);
    f.run();
    assert_eq!(f.connection().window(Window::new(1)).dims.x, i16::MAX);
}

#[test]
fn compositor_scale_survives_output_fallback() {
    for (fractional, explicit_leave) in [(false, false), (false, true), (true, false)] {
        let mut f = TestFixture::new_pre_connect(|testwl| {
            if fractional {
                testwl.enable_fractional_scale();
            }
        });
        f.satellite.compositor_scaling = true;
        let comp = f.compositor();
        let (_, low) = f.new_output(0, 0);
        let (_, high) = f.new_output(1000, 0);
        high.scale(2);
        high.done();
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0);

        let (_, id) = f.create_toplevel(&comp, Window::new(1));
        f.testwl.move_surface_to_output(id, &high);
        f.testwl.add_surface_to_output(id, &low);
        f.run();
        assert_eq!(f.connection().window(Window::new(1)).dims.x, 2000);
        if explicit_leave {
            f.testwl.move_surface_to_output(id, &low);
            f.run();
        }
        f.remove_output(high);
        assert_eq!(f.satellite.global_scale, 1.0);
        assert_eq!(f.connection().window(Window::new(1)).dims.x, 0);
        low.scale(2);
        low.done();
        f.testwl.dispatch();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0);
    }
}

#[test]
fn compositor_scaling_keeps_the_scaled_anchor_until_leave() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    f.satellite.compositor_scaling = true;
    let comp = f.compositor();
    let manager = f.enable_xdg_output();
    let low = f.new_fractional_output(&manager, 0, 1.0);
    let high = f.new_fractional_output(&manager, 1000, 1.5);
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(id, &high);
    f.run();
    f.run();
    assert_eq!(f.connection().window(window).dims.x, 1500);

    // A window crossing the seam can get the new preference before it leaves.
    f.testwl.add_surface_to_output(id, &low);
    f.testwl
        .get_surface_data(id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(120);
    f.run();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
    assert_eq!(f.connection().window(window).dims.x, 1500);

    f.testwl.move_surface_to_output(id, &low);
    f.run();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
    assert_eq!(f.connection().window(window).dims.x, 0);
}

#[test]
fn compositor_viewport_keeps_logical_size() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    f.satellite.base_scale_override = Some(1.25);
    let (_, _output) = f.new_output(0, 0);
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);
    f.testwl
        .configure_toplevel(id, 1363, 767, vec![xdg_toplevel::State::Maximized]);
    f.run();
    let dims = f.connection().window(window).dims;
    assert_eq!((dims.width, dims.height), (1704, 959));
    let data = f.testwl.get_surface_data(id).unwrap();
    let viewport = data.viewport.as_ref().unwrap();
    assert_eq!((viewport.width, viewport.height), (1363, 767));
}

#[test]
fn constrained_viewport_survives_unrelated_hotplug() {
    for state in [
        xdg_toplevel::State::Maximized,
        xdg_toplevel::State::Fullscreen,
    ] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = true;
        let (_, low) = f.new_output(0, 0);
        let window = Window::new(1);
        let (_, id) = f.create_toplevel(&comp, window);
        f.testwl.move_surface_to_output(id, &low);
        f.testwl.configure_toplevel(id, 800, 600, vec![state]);
        f.run();

        let (_, high) = f.new_output(1000, 0);
        high.scale(2);
        high.done();
        f.testwl.dispatch();
        f.run();
        let dims = f.connection().window(window).dims;
        assert_eq!((dims.width, dims.height), (1600, 1200));
        let data = f.testwl.get_surface_data(id).unwrap();
        let viewport = data.viewport.as_ref().unwrap();
        assert_eq!((viewport.width, viewport.height), (800, 600));

        f.remove_output(high);
        check_window_and_viewport_size(&f, window, id, 800, 600);

        // A regular configure must clear the last constrained size.
        f.testwl.configure_toplevel(id, 500, 300, vec![]);
        f.run();
        low.scale(2);
        low.done();
        f.testwl.dispatch();
        f.run();
        let dims = f.connection().window(window).dims;
        assert_eq!((dims.width, dims.height), (500, 300));
    }
}

#[test]
fn viewport_preserves_positive_dimensions() {
    use super::event::{configured_dimension, viewport_dimension};

    for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 3.0, 8.0] {
        assert_eq!(viewport_dimension(1, scale), 1);
        for logical in 1..=4096 {
            let physical = configured_dimension(logical, scale);
            assert_eq!(viewport_dimension(physical, scale), logical);
        }
    }
    assert_eq!(configured_dimension(i32::MAX, 8.0), u16::MAX);
}

#[test]
fn ignore_preferred_scale_after_the_last_output_disappears() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let manager = f.enable_xdg_output();
    let output_main = f.new_fractional_output(&manager, 0, 2.0);
    let output_ext = f.new_fractional_output(&manager, 1000, 1.5);

    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);

    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(240); // 2.0 scale
    f.testwl.move_surface_to_output(id, &output_main);
    f.run();

    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(id, &output_ext);
    f.run();
    assert_eq!(f.satellite.inner.new_scale, Some(1.5));

    f.remove_output(output_ext);
    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(120); // 1.0 scale
    f.run();
    f.run();
    // Removing the output changes global DPI immediately, without relying on
    // a surface entering the remaining monitor or announcing its scale.
    assert_eq!(f.satellite.inner.new_scale, Some(2.0));

    f.testwl.move_surface_to_output(id, &output_main);
    let surface_data = f.testwl.get_surface_data(id).expect("No surface data");
    let fractional = surface_data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(240); // 2.0 scale
    f.run();
    f.run();
    assert_eq!(f.satellite.inner.new_scale, Some(2.0));
}

#[track_caller]
fn check_window_and_viewport_size(
    f: &TestFixture<FakeXConnection>,
    window: Window,
    id: testwl::SurfaceId,
    width: u16,
    height: u16,
) {
    let dims = f.connection().window(window).dims;
    assert_eq!((dims.width, dims.height), (width, height), "X window size");
    let data = f.testwl.get_surface_data(id).unwrap();
    let viewport = data.viewport.as_ref().unwrap();
    assert_eq!(
        (viewport.width, viewport.height),
        (width as i32, height as i32),
        "viewport size"
    );
}

#[test]
fn overlapping_surface_scale_does_not_change_global_output_dpi() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let xdg = f.enable_xdg_output();
    let (low_client, low) = f.new_output(0, 0);
    let (high_client, high) = f.new_output(1000, 0);
    f.create_xdg_output(&xdg, low_client.obj);
    f.create_xdg_output(&xdg, high_client.obj);
    for (output, physical, logical) in [(&low, 1000, 1000), (&high, 1500, 1000)] {
        output.mode(
            s_proto::wl_output::Mode::Current,
            physical,
            physical,
            144000,
        );
        output.scale(if physical == logical { 1 } else { 2 });
        f.testwl
            .get_xdg_output(output)
            .unwrap()
            .logical_size(logical, logical);
        output.done();
    }
    f.run();
    let (_, low_id) = f.create_toplevel(&comp, Window::new(1));
    let (_, high_id) = f.create_toplevel(&comp, Window::new(2));
    for (id, output, scale) in [(low_id, &low, 120), (high_id, &high, 180)] {
        f.testwl
            .get_surface_data(id)
            .unwrap()
            .fractional
            .as_ref()
            .unwrap()
            .preferred_scale(scale);
        f.testwl.move_surface_to_output(id, output);
        f.run();
    }
    assert_eq!(f.satellite.global_scale, 1.0);

    // A straddling surface enters the low-DPI output while its preferred
    // raster scale still belongs to the high-DPI output. Enter is not primary.
    let high_surface = f.testwl.get_surface_data(high_id).unwrap().surface.clone();
    high_surface.enter(&low);
    f.run();
    f.run();
    assert_eq!(
        f.satellite.global_scale, 1.0,
        "enter must not overwrite output DPI"
    );
    for scale in [120, 180, 120, 180] {
        f.testwl
            .get_surface_data(high_id)
            .unwrap()
            .fractional
            .as_ref()
            .unwrap()
            .preferred_scale(scale);
        f.run();
        f.run();
        assert_eq!(
            f.satellite.global_scale, 1.0,
            "surface preference must not change global DPI"
        );
    }
}

#[test]
fn fractional_output_dpi_waits_for_done_and_handles_rotation_and_rounding() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    let _comp = f.compositor();
    let manager = f.enable_xdg_output();
    let output = f.new_fractional_output(&manager, 0, 1.5);
    let xdg = f.testwl.get_xdg_output(&output).unwrap();
    // xdg-output v3's deprecated done must not commit half of an output batch.
    xdg.logical_size(2560, 1440);
    xdg.done();
    f.run();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
    output.mode(s_proto::wl_output::Mode::Current, 3840, 2160, 144000);
    output.done();
    f.run();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);

    use s_proto::wl_output::{Mode, Subpixel, Transform};
    for (transform, logical, expected) in [
        (Transform::_90, (1440, 2560), 1.5),
        (Transform::_270, (1440, 2560), 1.5),
        (Transform::Flipped90, (1440, 2560), 1.5),
        (Transform::Normal, (3072, 1728), 1.25),
        (Transform::Normal, (2304, 1296), 200.0 / 120.0),
        (Transform::Normal, (2194, 1234), 1.75),
    ] {
        output.geometry(
            0,
            0,
            0,
            0,
            Subpixel::Unknown,
            "test".into(),
            "test".into(),
            transform,
        );
        xdg.logical_size(logical.0, logical.1);
        output.done();
        f.run();
        f.run();
        assert_eq!(f.satellite.global_scale, expected);
    }
    // Changing the physical mode alone also changes the derived output scale.
    xdg.logical_size(1920, 1080);
    output.mode(Mode::Current, 3840, 2160, 60000);
    output.done();
    f.run();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.0);
    output.mode(Mode::Current, 1920, 1080, 60000);
    output.done();
    f.run();
    f.run();
    assert_eq!(f.satellite.global_scale, 1.0);
}

#[test]
fn output_dpi_keeps_integer_fallback_without_fractional_scale() {
    let mut f = TestFixture::new_pre_connect(|_| {});
    let _comp = f.compositor();
    let manager = f.enable_xdg_output();
    f.new_fractional_output(&manager, 0, 1.5);
    assert_eq!(f.satellite.global_scale, 2.0);
}

#[test]
fn legacy_output_batches_keep_integer_dpi_and_follow_scale_changes() {
    for version in [1, 2] {
        let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
        let _comp = f.compositor();
        let manager = f.enable_xdg_output_version(version);
        let (client, output) = f.new_output(0, 0);
        f.create_xdg_output(&manager, client.obj);
        let xdg = f.testwl.get_xdg_output(&output).unwrap();
        output.mode(s_proto::wl_output::Mode::Current, 1500, 1500, 60000);
        output.scale(2);
        output.done();
        f.run();
        f.run();
        xdg.logical_size(1000, 1000);
        xdg.done();
        f.run();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0);

        // Legacy xdg.done cannot commit a coherent pair with wl_output.mode.
        // Check the intermediate dispatch as well as the completed transition.
        xdg.logical_size(2000, 2000);
        xdg.done();
        f.run();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0, "xdg-output v{version}");
        output.mode(s_proto::wl_output::Mode::Current, 3000, 3000, 60000);
        output.done();
        f.run();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0);

        // Reversed order has the same constraint, including a mode-only update.
        output.mode(s_proto::wl_output::Mode::Current, 1500, 1500, 60000);
        output.done();
        f.run();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0);
        xdg.logical_size(1000, 1000);
        xdg.done();
        f.run();
        f.run();
        assert_eq!(f.satellite.global_scale, 2.0);

        // The fallback must keep following real scale changes in both directions.
        for scale in [3, 1] {
            output.scale(scale);
            output.done();
            f.run();
            f.run();
            assert_eq!(f.satellite.global_scale, f64::from(scale));
        }
    }
}

#[test]
fn surface_scale_cannot_replace_integer_output_fallback_without_xdg_output() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &output);
    f.testwl
        .get_surface_data(id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(180);
    f.run();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.0);
}

#[test]
fn integer_output_updates_preserve_fractional_surface_scale() {
    fn assert_surface_scale(
        f: &TestFixture<FakeXConnection>,
        window: Window,
        id: testwl::SurfaceId,
        expected: (f64, i32),
    ) {
        let scale = f
            .satellite
            .world
            .get::<&super::event::SurfaceScaleFactor>(f.satellite.windows[&window])
            .unwrap()
            .0;
        let width = f
            .testwl
            .get_surface_data(id)
            .unwrap()
            .viewport
            .as_ref()
            .unwrap()
            .width;
        assert_eq!((scale, width), expected);
    }

    for version in [None, Some(1), Some(2)] {
        for output_first in [true, false] {
            let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
            let comp = f.compositor();
            let manager = version.map(|v| f.enable_xdg_output_version(v));
            let (client, output) = f.new_output(0, 0);
            if let Some(manager) = manager {
                f.create_xdg_output(&manager, client.obj);
            }
            output.scale(2);
            output.done();
            f.run();
            f.run();
            let window = Window::new(1);
            let (_, id) = f.create_toplevel(&comp, window);
            f.testwl.move_surface_to_output(id, &output);
            f.run();
            f.run();

            // Before the first preference, retain the surface's initial scale.
            output.scale(3);
            output.done();
            f.run();
            f.run();
            assert_surface_scale(&f, window, id, (2.0, 100));
            let fractional = f
                .testwl
                .get_surface_data(id)
                .unwrap()
                .fractional
                .clone()
                .unwrap();
            fractional.preferred_scale(180);
            output.scale(2);
            output.done();
            f.run();
            f.run();
            assert_surface_scale(&f, window, id, (1.5, 133));

            // Both event orders must preserve the surface preference and viewport.
            if !output_first {
                fractional.preferred_scale(270);
            }
            output.scale(3);
            output.done();
            if output_first {
                fractional.preferred_scale(270);
            }
            f.run();
            f.run();
            assert_eq!(f.satellite.global_scale, 3.0);
            assert_surface_scale(&f, window, id, (2.25, 89));

            // No new preferred_scale is required when only the output changes.
            output.scale(4);
            output.done();
            f.run();
            f.run();
            assert_eq!(f.satellite.global_scale, 4.0);
            assert_surface_scale(&f, window, id, (2.25, 89));
        }
    }
}

#[test]
fn integer_output_updates_surface_scale_without_fractional_protocol() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    f.run();
    f.run();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);
    f.testwl.move_surface_to_output(id, &output);
    f.run();
    f.run();
    output.scale(3);
    output.done();
    f.run();
    f.run();
    let scale = f
        .satellite
        .world
        .get::<&super::event::SurfaceScaleFactor>(f.satellite.windows[&window])
        .unwrap()
        .0;
    let width = f
        .testwl
        .get_surface_data(id)
        .unwrap()
        .viewport
        .as_ref()
        .unwrap()
        .width;
    assert_eq!((f.satellite.global_scale, scale, width), (3.0, 3.0, 67));
}

#[test]
fn client_side_decorations() {
    let (mut f, compositor) = TestFixture::new_with_compositor();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 100, 100, vec![]);
    f.run();

    check_window_and_viewport_size(&f, window, id, 100, 75);
    let subsurface_id = f.testwl.last_created_surface_id().unwrap();
    assert_ne!(subsurface_id, id);
    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    assert!(data.buffer.is_some());
    let Some(SurfaceRole::Subsurface(subsurface)) = &data.role else {
        panic!("surface was not a subsurface: {:?}", data.role);
    };
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(subsurface.position, testwl::Vec2 { x: 0, y: -bar_h });
    assert_eq!(subsurface.parent, id);
    let subsurface = subsurface.subsurface.clone();

    f.testwl
        .configure_toplevel(id, 100, 100, vec![xdg_toplevel::State::Fullscreen]);
    f.run();
    check_window_and_viewport_size(&f, window, id, 100, 100);

    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    assert!(data.buffer.is_none());

    // Make sure updating the window title does not draw the bar if it should not
    f.satellite
        .set_win_title(window, WmName::WmName("window".into()));
    f.run();
    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    assert!(data.buffer.is_none());

    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ServerSide);
    f.testwl.configure_toplevel(id, 100, 100, vec![]);
    f.run();

    check_window_and_viewport_size(&f, window, id, 100, 100);
    assert!(f.testwl.get_surface_data(subsurface_id).is_none());
    assert!(!subsurface.is_alive());
}

#[test]
fn client_side_decorations_fractional_scale() {
    use super::decoration::DecorationsDataSatellite;

    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let compositor = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl.move_surface_to_output(id, &output);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.run();

    let content_height = 100.0 - f64::from(DecorationsDataSatellite::TITLEBAR_HEIGHT);
    let scales: [(f64, u32); 2] = [(1.5, 180), (1.25, 150)];
    for (scale, preferred) in scales {
        let data = f.testwl.get_surface_data(id).unwrap();
        data.fractional
            .as_ref()
            .expect("Missing fractional scale")
            .preferred_scale(preferred);
        f.testwl.configure_toplevel(id, 100, 100, vec![]);
        f.run();
        f.run();

        let x_width = (100.0 * scale).round() as u16;
        let x_height = (content_height * scale).round() as u16;
        let dims = f.connection().window(window).dims;
        assert_eq!(
            (dims.width, dims.height),
            (x_width, x_height),
            "X window size at scale {scale}"
        );
        let data = f.testwl.get_surface_data(id).unwrap();
        let viewport = data.viewport.as_ref().unwrap();
        assert_eq!(
            (viewport.width, viewport.height),
            (100, content_height as i32),
            "viewport size at scale {scale}"
        );
    }
}

#[test]
fn client_side_decorations_no_global() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.disable_decorations_global();
    });
    let compositor = f.compositor();
    let window = Window::new(1);
    let (buffer, surface) = compositor.create_surface();

    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            x: 0,
            y: 0,
            width: 50,
            height: 50,
        },
        fullscreen: false,
        maximized: false,
    };

    f.new_window(window, false, data);
    f.map_window(&compositor, window, &surface.obj, &buffer);
    f.run();

    let surfaces = f.testwl.created_surfaces();
    assert_eq!(surfaces.len(), 2);
    let mut toplevel = None;
    let mut subsurface_parent = None;
    for id in surfaces {
        let data = f.testwl.get_surface_data(*id).unwrap();
        match data
            .role
            .as_ref()
            .expect("A surface was created without a role")
        {
            SurfaceRole::Toplevel(_) => {
                toplevel = Some(*id);
            }
            SurfaceRole::Subsurface(sub) => {
                let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
                assert_eq!(sub.position, testwl::Vec2 { x: 0, y: -bar_h });
                subsurface_parent = Some(sub.parent);
            }
            other => panic!("got surface with unexpected role: {other:?}"),
        }
    }

    assert_eq!(toplevel.unwrap(), subsurface_parent.unwrap());
}

#[test]
fn resize_decorations_on_reconfigure() {
    let (mut f, compositor) = TestFixture::new_with_compositor();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 100, 100, vec![]);
    f.run();

    check_window_and_viewport_size(&f, window, id, 100, 75);
    let subsurface_id = f.testwl.last_created_surface_id().unwrap();
    assert_ne!(subsurface_id, id);
    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    let buf_dims = f
        .testwl
        .get_buffer_dimensions(data.buffer.as_ref().expect("Missing buffer for subsurface"));
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(buf_dims, testwl::Vec2 { x: 100, y: bar_h });
    assert!(
        matches!(data.role, Some(SurfaceRole::Subsurface(_))),
        "surface was not a subsurface: {:?}",
        data.role
    );

    // Weston seems to do this when a window is deactivated. Since the stored window data's height
    // is used as a fallback in this case, do not reapply the height reduction from the titlebar.
    f.testwl.configure_toplevel(id, 0, 0, vec![]);
    f.run();
    check_window_and_viewport_size(&f, window, id, 100, 75);

    let dims = WindowDims {
        x: 0,
        y: 0,
        width: 200,
        height: 200,
    };
    f.reconfigure_window(window, dims, false);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(subsurface_id).unwrap();
    let buf_dims = f
        .testwl
        .get_buffer_dimensions(data.buffer.as_ref().expect("Missing buffer for subsurface"));
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(buf_dims, testwl::Vec2 { x: 200, y: bar_h });
}

#[test]
fn decorations_with_title_on_thin_window() {
    let (mut f, compositor) = TestFixture::new_with_compositor();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 1, 100, vec![]);
    f.run();

    // Asserts no panics occur with not enough space for even a single character of the title
    f.satellite
        .set_win_title(window, WmName::WmName("window".into()));
}

#[test]
fn decorations_max_height_int_max() {
    let (mut f, compositor) = TestFixture::new_with_compositor();
    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&compositor, window);
    f.testwl
        .force_decoration_mode(id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl.configure_toplevel(id, 1, 100, vec![]);
    f.run();

    // When calculating the Wayland max size from the X size hints, the titlebar height is added to
    // the height hint, but obviously this should not overflow the size hint.
    f.satellite.set_size_hints(
        window,
        super::WmNormalHints {
            min_size: None,
            max_size: Some(WinSize {
                width: i32::MAX,
                height: i32::MAX,
            }),
        },
    );
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    let toplevel = data.toplevel();
    assert_eq!(
        toplevel.max_size,
        Some(testwl::Vec2 {
            x: i32::MAX,
            y: i32::MAX
        })
    );
}

fn cursor_viewport(f: &TestFixture<FakeXConnection>) -> (i32, i32) {
    let id = f
        .testwl
        .last_created_surface_id()
        .expect("cursor surface was not created");
    let data = f
        .testwl
        .get_surface_data(id)
        .expect("missing cursor surface");
    let viewport = data
        .viewport
        .as_ref()
        .expect("cursor surface has no viewport");
    (viewport.width, viewport.height)
}

/// Change the scale of the first output.
fn set_scale(f: &mut TestFixture<FakeXConnection>, scale: i32) {
    let output = f.testwl.get_output("WL-1").unwrap();
    output.scale(scale);
    output.done();
    f.run();
    f.run();
}

fn scaled_cursor_fixture() -> (
    TestFixture<FakeXConnection>,
    Compositor,
    TestObject<WlPointer>,
) {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    f.new_output(0, 0);
    set_scale(&mut f, 2);
    (f, comp, pointer)
}

// X clients that follow Xft.dpi draw cursors at the same scale as their
// windows, so a 2x cursor image on a 2x output is shown at the nominal
// logical size and its hotspot is halved too.
#[test]
fn scaled_output_cursor_is_shown_at_logical_size() {
    let (mut f, comp, pointer) = scaled_cursor_fixture();
    let base = super::event::cursor_base_size();

    comp.set_cursor(&pointer, base * 2, base * 2, (10, 21));
    f.run();

    assert_eq!(cursor_viewport(&f), (base, base));
    assert_eq!(f.testwl.cursor_hotspot(), Some((5, 11)));
}

// A client that ignores the DPI (e.g. the self-drawn part of the Unity editor)
// sends a nominal-size image. Halving it would make it tiny, so it is left
// alone, and the hotspot forwarded before the image was known is re-sent.
#[test]
fn scaled_output_nominal_size_cursor_is_left_alone() {
    let (mut f, comp, pointer) = scaled_cursor_fixture();
    let base = super::event::cursor_base_size();

    comp.set_cursor(&pointer, base, base, (10, 21));
    f.run();

    assert_eq!(cursor_viewport(&f), (-1, -1));
    assert_eq!(f.testwl.cursor_hotspot(), Some((10, 21)));
}

// Both kinds of cursor can alternate on one surface (Xwayland reuses it), and
// each image gets its own factor.
#[test]
fn scaled_output_cursor_factor_follows_each_image() {
    let (mut f, comp, pointer) = scaled_cursor_fixture();
    let base = super::event::cursor_base_size();

    let surface = comp.set_cursor(&pointer, base, base, (10, 20));
    f.run();
    assert_eq!(cursor_viewport(&f), (-1, -1));
    assert_eq!(f.testwl.cursor_hotspot(), Some((10, 20)));

    comp.set_cursor_on(&pointer, &surface, base * 2, base * 2, (10, 20));
    f.run();
    assert_eq!(cursor_viewport(&f), (base, base));
    assert_eq!(f.testwl.cursor_hotspot(), Some((5, 10)));

    comp.set_cursor_on(&pointer, &surface, base, base, (10, 20));
    f.run();
    assert_eq!(cursor_viewport(&f), (-1, -1));
    assert_eq!(f.testwl.cursor_hotspot(), Some((10, 20)));
}

#[test]
fn stationary_cursor_follows_scale_changes() {
    let (mut f, comp, pointer) = scaled_cursor_fixture();
    let base = super::event::cursor_base_size();
    comp.set_cursor(&pointer, base * 2, base * 2, (10, 21));
    f.run();
    let id = f.testwl.last_created_surface_id().unwrap();
    let commits = f.testwl.get_surface_data(id).unwrap().commits;

    // No new set_cursor, buffer or commit from Xwayland.
    set_scale(&mut f, 1);
    assert_eq!(cursor_viewport(&f), (-1, -1));
    assert_eq!(f.testwl.cursor_hotspot(), Some((10, 21)));
    assert_eq!(f.testwl.get_surface_data(id).unwrap().commits, commits + 1);

    set_scale(&mut f, 2);
    assert_eq!(cursor_viewport(&f), (base, base));
    assert_eq!(f.testwl.cursor_hotspot(), Some((5, 11)));
    assert_eq!(f.testwl.get_surface_data(id).unwrap().commits, commits + 2);
}

// Fractional scales use the same factor X is given through Xft.dpi, rounding
// the logical size to whole pixels.
#[test]
fn fractional_scale_cursor_is_shown_at_logical_size() {
    let mut f = TestFixture::new_pre_connect(|testwl| {
        testwl.enable_fractional_scale();
    });
    let comp = f.compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let manager = f.enable_xdg_output();
    let output = f.new_fractional_output(&manager, 0, 1.5);
    let window = Window::new(1);
    let (_, surface_id) = f.create_toplevel(&comp, window);
    let fractional = f
        .testwl
        .get_surface_data(surface_id)
        .unwrap()
        .fractional
        .as_ref()
        .cloned()
        .expect("No fractional scale for surface");
    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(surface_id, &output);
    f.run();
    f.run();

    let base = super::event::cursor_base_size();
    let size = (base as f64 * 1.5) as i32;
    comp.set_cursor(&pointer, size, size, (9, 3));
    f.run();

    assert_eq!(cursor_viewport(&f), (base, base));
    assert_eq!(f.testwl.cursor_hotspot(), Some((6, 2)));
}

// Without scaling the cursor passes through untouched.
#[test]
fn unscaled_cursor_is_left_alone() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    f.new_output(0, 0);
    f.run();

    comp.set_cursor(&pointer, 48, 48, (10, 21));
    f.run();

    assert_eq!(cursor_viewport(&f), (-1, -1));
    assert_eq!(f.testwl.cursor_hotspot(), Some((10, 21)));
}

#[test]
fn cursor_factor_picks_the_size_closer_to_nominal() {
    use super::event::{BufferSize, CursorSurface};
    let size = |px| BufferSize {
        width: px,
        height: px,
    };
    // Nominal size: left alone. DPI-scaled size: divided.
    assert_eq!(CursorSurface::factor_for(2.0, 24, size(24)), 1.0);
    assert_eq!(CursorSurface::factor_for(2.0, 24, size(48)), 2.0);
    assert_eq!(CursorSurface::factor_for(1.8, 24, size(24)), 1.0);
    // 24 × 1.8 ≈ 43, which themes round to their 40 or 48 px images.
    assert_eq!(CursorSurface::factor_for(1.8, 24, size(40)), 1.8);
    assert_eq!(CursorSurface::factor_for(1.8, 24, size(48)), 1.8);
    // The boundary is the geometric midpoint, 24 × √2 ≈ 34 at 2x.
    assert_eq!(CursorSurface::factor_for(2.0, 24, size(32)), 1.0);
    assert_eq!(CursorSurface::factor_for(2.0, 24, size(36)), 2.0);
    // Nothing to do at 1x or without an image.
    assert_eq!(CursorSurface::factor_for(1.0, 24, size(48)), 1.0);
    assert_eq!(CursorSurface::factor_for(2.0, 24, size(0)), 1.0);
}

fn tablet_tool(f: &mut TestFixture<FakeXConnection>, comp: &Compositor) -> ZwpTabletToolV2 {
    let seat = TestObject::<ZwpTabletSeatV2>::from_request(
        &comp.tablet_man.obj,
        zwp_tablet_manager_v2::Request::GetTabletSeat {
            seat: comp.seat.obj.clone(),
        },
    );
    for _ in 0..4 {
        f.run();
    }
    let mut events = seat.data.events.lock().unwrap();
    events
        .drain(..)
        .find_map(|event| match event {
            zwp_tablet_seat_v2::Event::ToolAdded { id } => Some(id),
            _ => None,
        })
        .expect("Didn't get tool")
}

fn set_tool_cursor(tool: &ZwpTabletToolV2, surface: Option<&WlSurface>, hotspot: (i32, i32)) {
    tool.send_request(zwp_tablet_tool_v2::Request::SetCursor {
        serial: 0,
        surface: surface.cloned(),
        hotspot_x: hotspot.0,
        hotspot_y: hotspot.1,
    })
    .unwrap();
}

#[test]
fn tablet_cursor_follows_scale_changes_until_hidden() {
    let (mut f, comp, _pointer) = scaled_cursor_fixture();
    let tool = tablet_tool(&mut f, &comp);
    let base = super::event::cursor_base_size();
    let surface = TestObject::<WlSurface>::from_request(
        &comp.compositor.obj,
        Req::<WlCompositor>::CreateSurface {},
    );
    let buffer = comp.create_buffer(base * 2, base * 2, Format::Argb8888);
    set_tool_cursor(&tool, Some(&surface.obj), (10, 20));
    surface
        .send_request(Req::<WlSurface>::Attach {
            buffer: Some(buffer.obj.clone()),
            x: 0,
            y: 0,
        })
        .unwrap();
    surface.send_request(Req::<WlSurface>::Commit).unwrap();
    f.run();
    assert_eq!(f.testwl.tablet_cursors().last().unwrap().1, (5, 10));
    assert_eq!(cursor_viewport(&f), (base, base));

    set_scale(&mut f, 1);
    assert_eq!(f.testwl.tablet_cursors().last().unwrap().1, (10, 20));
    assert_eq!(cursor_viewport(&f), (-1, -1));

    // Neither a hidden cursor nor a removed tool comes back.
    set_tool_cursor(&tool, None, (0, 0));
    f.run();
    let requests = f.testwl.tablet_cursors().len();
    assert_eq!(
        f.testwl.tablet_cursors()[requests - 1].0,
        testwl::PointerCursorRequest::Hidden
    );
    set_scale(&mut f, 2);
    tool.send_request(zwp_tablet_tool_v2::Request::Destroy)
        .unwrap();
    f.run();
    set_scale(&mut f, 1);
    assert_eq!(f.testwl.tablet_cursors().len(), requests);
}

#[test]
fn hidden_pointer_cursor_stays_hidden_after_scale_change() {
    let (mut f, comp, pointer) = scaled_cursor_fixture();
    comp.set_cursor(&pointer, 48, 48, (10, 20));
    f.run();
    pointer
        .send_request(Req::<WlPointer>::SetCursor {
            serial: 0,
            surface: None,
            hotspot_x: 0,
            hotspot_y: 0,
        })
        .unwrap();
    f.run();
    set_scale(&mut f, 1);
    assert_eq!(
        f.testwl.pointer_cursor(),
        Some(testwl::PointerCursorRequest::Hidden)
    );
}

mod cursor_shapes {
    use super::*;
    use testwl::PointerCursorRequest;
    use wayland_protocols::wp::cursor_shape::v1::server::wp_cursor_shape_device_v1::Shape;

    fn fixture(
        cursor_shape: bool,
    ) -> (
        TestFixture<FakeXConnection>,
        Compositor,
        TestObject<WlPointer>,
    ) {
        let mut f = TestFixture::new_pre_connect(|testwl| {
            if cursor_shape {
                testwl.enable_cursor_shape();
            }
        });
        assert_eq!(f.satellite.supports_cursor_shapes(), cursor_shape);
        let comp = f.compositor();
        let pointer =
            TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
        f.new_output(0, 0);
        f.run();
        (f, comp, pointer)
    }

    fn cursor_surface(f: &TestFixture<FakeXConnection>) -> PointerCursorRequest {
        PointerCursorRequest::Surface(f.testwl.last_created_surface_id().unwrap())
    }

    // A cursor XFixes knows by name is drawn by the compositor from its own
    // theme, instead of from Xwayland's image.
    #[test]
    fn named_x_cursor_is_forwarded_as_shape() {
        let (mut f, comp, pointer) = fixture(true);
        f.satellite.set_x_cursor_name(Some("xterm"));
        comp.set_cursor(&pointer, 24, 24, (12, 12));
        f.run();

        assert_eq!(
            f.testwl.pointer_cursor(),
            Some(PointerCursorRequest::Shape(Shape::Text))
        );
    }

    // The name arrives on the X connection and the image on the Wayland one, in
    // either order; whichever comes last decides.
    #[test]
    fn name_arriving_after_the_image_switches_between_shape_and_image() {
        let (mut f, comp, pointer) = fixture(true);
        comp.set_cursor(&pointer, 24, 24, (5, 1));
        f.run();
        assert_eq!(f.testwl.pointer_cursor(), Some(cursor_surface(&f)));

        f.satellite.set_x_cursor_name(Some("left_ptr"));
        f.run();
        assert_eq!(
            f.testwl.pointer_cursor(),
            Some(PointerCursorRequest::Shape(Shape::Default))
        );

        // An unnamed cursor (a custom image) goes back to the image, with the
        // hotspot Xwayland gave for it.
        f.satellite.set_x_cursor_name(None);
        f.run();
        assert_eq!(f.testwl.pointer_cursor(), Some(cursor_surface(&f)));
        assert_eq!(f.testwl.cursor_hotspot(), Some((5, 1)));
    }

    #[test]
    fn unknown_name_keeps_the_image() {
        let (mut f, comp, pointer) = fixture(true);
        f.satellite.set_x_cursor_name(Some("my-custom-crosshair"));
        comp.set_cursor(&pointer, 24, 24, (12, 12));
        f.run();

        assert_eq!(f.testwl.pointer_cursor(), Some(cursor_surface(&f)));
    }

    #[test]
    fn without_cursor_shape_support_the_image_is_used() {
        let (mut f, comp, pointer) = fixture(false);
        f.satellite.set_x_cursor_name(Some("xterm"));
        comp.set_cursor(&pointer, 24, 24, (12, 12));
        f.run();

        assert_eq!(f.testwl.pointer_cursor(), Some(cursor_surface(&f)));
        assert_eq!(f.testwl.cursor_hotspot(), Some((12, 12)));
    }

    #[test]
    fn hidden_cursor_stays_hidden_whatever_its_name() {
        let (mut f, comp, pointer) = fixture(true);
        f.satellite.set_x_cursor_name(Some("left_ptr"));
        comp.set_cursor(&pointer, 24, 24, (5, 1));
        f.run();
        pointer
            .send_request(Req::<WlPointer>::SetCursor {
                serial: 0,
                surface: None,
                hotspot_x: 0,
                hotspot_y: 0,
            })
            .unwrap();
        f.run();

        assert_eq!(
            f.testwl.pointer_cursor(),
            Some(PointerCursorRequest::Hidden)
        );
    }

    #[test]
    fn image_replaced_by_a_shape_still_follows_scale_changes() {
        let (mut f, comp, pointer) = fixture(true);
        set_scale(&mut f, 2);
        f.satellite.set_x_cursor_name(Some("xterm"));
        comp.set_cursor(&pointer, 48, 48, (10, 20));
        f.run();
        set_scale(&mut f, 1);
        assert_eq!(
            f.testwl.pointer_cursor(),
            Some(PointerCursorRequest::Shape(Shape::Text))
        );
        f.satellite.set_x_cursor_name(None);
        f.run();
        assert_eq!(f.testwl.cursor_hotspot(), Some((10, 20)));
        assert_eq!(cursor_viewport(&f), (-1, -1));
    }

    // Xwayland drops its callback and asks for another when the cursor was hidden
    // in between, so several can arrive before satellite answers.
    #[test]
    fn every_frame_callback_behind_a_shape_is_done() {
        use wayland_client::protocol::wl_callback::WlCallback;

        let (mut f, comp, pointer) = fixture(true);
        f.satellite.set_x_cursor_name(Some("xterm"));
        let surface = comp.set_cursor(&pointer, 24, 24, (12, 12));
        f.run();
        let callbacks = [(), ()].map(|()| {
            comp.set_cursor_on(&pointer, &surface, 24, 24, (12, 12));
            let callback =
                TestObject::<WlCallback>::from_request(&surface.obj, Req::<WlSurface>::Frame {});
            surface.send_request(Req::<WlSurface>::Commit).unwrap();
            callback
        });
        f.run();
        f.run();
        for callback in &callbacks {
            assert_eq!(callback.data.events.lock().unwrap().len(), 1);
        }
    }
}

#[test]
fn test_window_placement_negative_coordinates() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let (_, out_main) = f.new_output(0, 0);
    let (_, out_left) = f.new_output(-1920, 0);

    let window = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, window);
    f.testwl.configure_toplevel(id, 800, 600, vec![]);
    f.testwl.move_surface_to_output(id, &out_main);
    f.run();
    f.run();

    let dims = f.satellite.connection.windows[&window].dims;
    assert_eq!(
        (dims.x, dims.y, dims.width, dims.height),
        (1920, 0, 800, 600)
    );

    f.testwl.move_surface_to_output(id, &out_left);
    f.run();
    f.run();
    let dims = f.satellite.connection.windows[&window].dims;
    assert_eq!((dims.x, dims.y, dims.width, dims.height), (0, 0, 800, 600));
}

#[test]
fn reconfigure_popup_with_decorations() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let toplevel = Window::new(1);
    let (_, t_id) = f.create_toplevel(&comp, toplevel);

    f.testwl
        .force_decoration_mode(t_id, zxdg_toplevel_decoration_v1::Mode::ClientSide);
    f.testwl
        .configure_toplevel(t_id, 100, 100, vec![xdg_toplevel::State::Activated]);
    f.run();

    let popup = Window::new(2);
    let (_, p_id) = f.create_popup(
        &comp,
        PopupBuilder::new(popup, toplevel, t_id)
            .x(20)
            .y(40)
            .check_size_and_pos(false),
    );

    let surface_data = f.testwl.get_surface_data(p_id).unwrap();
    let pos = &surface_data.popup().positioner_state;
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(
        pos.offset,
        testwl::Vec2 {
            x: 20,
            y: 40 + bar_h
        }
    );

    let new_popup_dims = WindowDims {
        x: 30,
        y: 50,
        width: 50,
        height: 50,
    };
    f.reconfigure_window(popup, new_popup_dims, true);
    f.run();

    let surface_data2 = f.testwl.get_surface_data(p_id).unwrap();
    let pos2 = &surface_data2.popup().positioner_state;
    let bar_h = super::decoration::DecorationsDataSatellite::TITLEBAR_HEIGHT;
    assert_eq!(
        pos2.offset,
        testwl::Vec2 {
            x: 30,
            y: 50 + bar_h
        }
    );

    f.satellite.set_fullscreen(toplevel, SetState::Add);
    f.run();
    f.run();
    f.reconfigure_window(
        popup,
        WindowDims {
            y: 51,
            ..new_popup_dims
        },
        true,
    );
    f.run();
    let surface = f.testwl.get_surface_data(p_id).unwrap();
    assert_eq!(surface.popup().positioner_state.offset.y, 51);
}

#[test]
fn fullscreen_input_uses_viewport_not_rotated_output_size() {
    let (mut f, comp) = TestFixture::new_with_compositor();

    f.satellite.compositor_scaling = true;

    let (_, _) = f.new_output(0, 0);

    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    f.testwl
        .configure_toplevel(id, 2800, 4480, vec![xdg_toplevel::State::Fullscreen]);
    f.run();

    let window_entity = f
        .satellite
        .inner
        .world
        .query::<&Window>()
        .iter()
        .find(|(_, w)| **w == win)
        .map(|(e, _)| e)
        .unwrap();

    let output_entity = f
        .satellite
        .inner
        .world
        .query::<&super::event::OutputDimensions>()
        .iter()
        .find(|(_, dims)| dims.x == 0 && dims.y == 0)
        .map(|(e, _)| e)
        .unwrap();

    f.satellite
        .inner
        .world
        .insert_one(window_entity, super::event::OnOutput(output_entity))
        .unwrap();

    {
        f.satellite
            .inner
            .world
            .insert_one(
                output_entity,
                super::event::TrueOutputScaleFactor(super::event::OutputScaleFactor::Fractional(
                    1.75,
                )),
            )
            .unwrap();

        let mut dims = f
            .satellite
            .inner
            .world
            .get::<&mut super::event::OutputDimensions>(output_entity)
            .unwrap();
        dims.source = super::event::OutputDimensionsSource::Xdg;
        dims.logical_size = Some((864, 1536));
        dims.rotated_90 = true;
    }

    // The surface viewport can be smaller than the output.
    {
        let mut win_data = f
            .satellite
            .inner
            .world
            .get::<&mut super::WindowData>(window_entity)
            .unwrap();
        win_data.attrs.dims.width = 1201;
        win_data.attrs.dims.height = 1602;
    }

    f.satellite
        .inner
        .world
        .get::<&mut super::event::SurfaceScaleFactor>(window_entity)
        .unwrap()
        .0 = 1.25;
    let (scale_x, scale_y) =
        super::event::get_surface_input_scales(&f.satellite.inner.world, window_entity);
    assert_eq!(scale_x, 1201.0 / 961.0);
    assert_eq!(scale_y, 1602.0 / 1282.0);
}

#[test]
fn test_base_scale_override() {
    let (mut f, _comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    f.satellite.inner.base_scale_override = Some(1.0);

    let (_, _) = f.new_output(0, 0);

    let output_entity = f
        .satellite
        .inner
        .world
        .query::<&super::event::OutputDimensions>()
        .iter()
        .map(|(e, _)| e)
        .next()
        .unwrap();

    f.satellite
        .inner
        .world
        .insert_one(
            output_entity,
            super::event::TrueOutputScaleFactor(super::event::OutputScaleFactor::Fractional(1.75)),
        )
        .unwrap();

    f.satellite.inner.updated_outputs.push(output_entity);
    f.satellite.update_compositor_scaling_state();

    assert_eq!(f.satellite.inner.global_scale, 1.0);
}

#[test]
fn input_region_scaling() {
    for compositor_scaling in [false, true] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = compositor_scaling;
        let win = Window::new(1);
        let (surface, id) = f.create_toplevel(&comp, win);

        let surface_entity = f.satellite.windows[&win];
        f.satellite
            .world
            .get::<&mut super::event::SurfaceScaleFactor>(surface_entity)
            .unwrap()
            .0 = 2.0;

        let region = comp.create_region();
        region
            .send_request(Req::<WlRegion>::Add {
                x: 20,
                y: 40,
                width: 200,
                height: 100,
            })
            .unwrap();

        surface
            .send_request(Req::<WlSurface>::SetInputRegion {
                region: Some(region.obj.clone()),
            })
            .unwrap();
        surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

        f.run();
        f.run();

        let surface_data = f.testwl.get_surface_data(id).unwrap();
        // A scale factor of 2.0 downsamples [20, 40, 200, 100] to [10, 20, 100, 50].
        assert_eq!(surface_data.input_region, Some(vec![(10, 20, 100, 50)]));

        surface
            .send_request(Req::<WlSurface>::SetInputRegion { region: None })
            .unwrap();
        surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

        f.run();
        f.run();

        let surface_data = f.testwl.get_surface_data(id).unwrap();
        assert_eq!(surface_data.input_region, None);
    }
}

#[test]
fn input_region_complex_polygon_and_negative_coords() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);

    let surface_entity = f.satellite.windows[&win];
    f.satellite
        .world
        .get::<&mut super::event::SurfaceScaleFactor>(surface_entity)
        .unwrap()
        .0 = 1.5;

    let region = comp.create_region();
    region
        .send_request(Req::<WlRegion>::Add {
            x: -60,
            y: -30,
            width: 60,
            height: 30,
        })
        .unwrap();
    region
        .send_request(Req::<WlRegion>::Add {
            x: 0,
            y: -30,
            width: 60,
            height: 30,
        })
        .unwrap();
    region
        .send_request(Req::<WlRegion>::Add {
            x: 60,
            y: -30,
            width: 60,
            height: 30,
        })
        .unwrap();
    region
        .send_request(Req::<WlRegion>::Subtract {
            x: 10,
            y: -20,
            width: 20,
            height: 10,
        })
        .unwrap();

    surface
        .send_request(Req::<WlSurface>::SetInputRegion {
            region: Some(region.obj.clone()),
        })
        .unwrap();
    surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

    f.run();
    f.run();

    let surface_data = f.testwl.get_surface_data(id).unwrap();
    let rects = surface_data.input_region.as_ref().unwrap();
    let contains = |x, y| {
        rects
            .iter()
            .any(|&(l, t, w, h)| x >= l && x < l + w && y >= t && y < t + h)
    };
    assert!(contains(-40, -20));
    assert!(contains(79, -1));
    assert!(!contains(80, -1));
    // The hole occupies [7,20) x [-13,-7) after scaling.
    assert!(contains(6, -10));
    assert!(!contains(7, -10));
    assert!(!contains(19, -8));
    assert!(contains(20, -8));
    assert!(contains(12, -7));
}

#[test]
fn input_region_keeps_original_mask_when_viewport_changes() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);
    let entity = f.satellite.windows[&win];
    let region = comp.create_region();
    region.add(20, 30, 40, 50);
    surface.set_input_region(Some(&region.obj));
    // Requests take a copy, not a reference to subsequent mutations.
    region.add(2, 2, 2, 2);
    region.destroy();
    surface.commit();
    f.run();
    f.run();
    let mask = |f: &TestFixture<_>| f.testwl.get_surface_data(id).unwrap().input_region.clone();
    assert_eq!(mask(&f), Some(vec![(20, 30, 40, 50)]));

    let set_scale = |f: &mut TestFixture<_>, scale| {
        let world = &mut f.satellite.inner.world;
        world
            .get::<&mut super::event::SurfaceScaleFactor>(entity)
            .unwrap()
            .0 = scale;
        super::event::update_surface_viewport(world, world.query_one(entity).unwrap());
    };
    set_scale(&mut f, 2.0);
    f.run();
    f.run();
    assert_eq!(mask(&f), Some(vec![(20, 30, 40, 50)]));
    surface.commit();
    f.run();
    f.run();
    assert_eq!(mask(&f), Some(vec![(10, 15, 20, 25)]));
    set_scale(&mut f, 1.0);
    surface.commit();
    f.run();
    f.run();
    assert_eq!(mask(&f), Some(vec![(20, 30, 40, 50)]));

    surface.set_input_region(None);
    surface.commit();
    f.run();
    set_scale(&mut f, 2.0);
    surface.commit();
    f.run();
    f.run();
    assert_eq!(mask(&f), None);
}

#[test]
fn popup_input_region_distinguishes_empty_from_null() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let win = Window::new(1);
    let (_, parent) = f.create_toplevel(&comp, win);
    let (surface, id) = f.create_popup(&comp, PopupBuilder::new(Window::new(2), win, parent));
    let region = comp.create_region();
    surface.set_input_region(Some(&region.obj));
    surface.commit();
    f.run();
    f.run();
    assert_eq!(
        f.testwl.get_surface_data(id).unwrap().input_region,
        Some(vec![])
    );
    region.add(1, 2, 3, 4);
    surface.set_input_region(Some(&region.obj));
    surface.commit();
    f.run();
    f.run();
    assert_eq!(
        f.testwl.get_surface_data(id).unwrap().input_region,
        Some(vec![(1, 2, 3, 4)])
    );
    surface.set_input_region(None);
    surface.commit();
    f.run();
    f.run();
    assert_eq!(f.testwl.get_surface_data(id).unwrap().input_region, None);
}

#[test]
fn fractional_layout_rounds_shared_edges() {
    use s_proto::wl_output::Mode;

    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let manager = f.enable_xdg_output();
    let outputs = [0, 1707, 3414].map(|x| {
        let (wl, host) = f.new_output(x, 0);
        let xdg = f.create_xdg_output(&manager, wl.obj.clone());
        let host_xdg = f.testwl.get_xdg_output(&host).unwrap();
        host.mode(Mode::Current, 2560, 1440, 60_000);
        host_xdg.logical_position(x, 0);
        host_xdg.logical_size(1707, 960);
        host.done();
        f.testwl.dispatch();
        f.run();
        (wl, xdg)
    });
    f.run();

    for ((_, xdg), (left, width)) in outputs.iter().zip([(0, 2561), (2561, 2560), (5121, 2561)]) {
        let events = xdg.data.events.lock().unwrap();
        assert_eq!(
            events.iter().rev().find_map(|event| match event {
                zxdg_output_v1::Event::LogicalPosition { x, y } => Some((*x, *y)),
                _ => None,
            }),
            Some((left, 0))
        );
        assert_eq!(
            events.iter().rev().find_map(|event| match event {
                zxdg_output_v1::Event::LogicalSize { width, height } => Some((*width, *height)),
                _ => None,
            }),
            Some((width, 1440))
        );
    }
}

#[test]
fn portrait_125_percent_does_not_override_an_internal_200_percent_output() {
    use super::event::{OutputDimensions, TrueOutputScaleFactor};
    use s_proto::wl_output::{Mode, Subpixel, Transform};

    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let manager = f.enable_xdg_output();
    let (internal, host_internal) = f.new_output(0, 0);
    let (external, host_external) = f.new_output(1600, 0);
    let _internal_xdg = f.create_xdg_output(&manager, internal.obj.clone());
    let external_xdg = f.create_xdg_output(&manager, external.obj.clone());
    let internal_xdg = f.testwl.get_xdg_output(&host_internal).unwrap();
    let host_external_xdg = f.testwl.get_xdg_output(&host_external).unwrap();

    host_internal.mode(Mode::Current, 3200, 2000, 60000);
    internal_xdg.logical_position(0, 0);
    internal_xdg.logical_size(1600, 1000);
    host_internal.done();

    host_external.mode(Mode::Current, 1920, 1080, 60000);
    host_external_xdg.logical_position(1600, 0);
    host_external_xdg.logical_size(1536, 864);
    host_external.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.0);

    // A configuration reload rotates the output without a window on it.
    // Send size first to exercise a different order from initial discovery.
    host_external_xdg.logical_size(864, 1536);
    host_external.geometry(
        1600,
        0,
        0,
        0,
        Subpixel::None,
        "test".into(),
        "portrait".into(),
        Transform::_90,
    );
    host_external.done();
    f.testwl.dispatch();
    f.run();
    f.run();

    let mut outputs = f
        .satellite
        .world
        .query::<(&OutputDimensions, &TrueOutputScaleFactor)>();
    let (_, (_, external_scale)) = outputs
        .iter()
        .find(|(_, (dimensions, _))| dimensions.x == 1600)
        .expect("external output");
    assert_eq!(external_scale.0.get(), 1.25);
    assert_eq!(f.satellite.global_scale, 2.0);
    let events = external_xdg.data.events.lock().unwrap();
    assert_eq!(
        events.iter().rev().find_map(|event| match event {
            zxdg_output_v1::Event::LogicalSize { width, height } => Some((*width, *height)),
            _ => None,
        }),
        Some((1728, 3072))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, zxdg_output_v1::Event::Done))
    );
    assert!(
        external.data.last_event_index.load(Ordering::Relaxed)
            > external_xdg.data.last_event_index.load(Ordering::Relaxed)
    );
}

#[test]
fn mixed_dpi_without_xdg_output_uses_scaled_modes() {
    use s_proto::wl_output::Mode;

    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let (left, left_host) = f.new_output(0, 0);
    left_host.mode(Mode::Current, 1920, 1080, 60_000);
    left_host.scale(1);
    left_host.done();
    let (right, right_host) = f.new_output(1920, 0);
    right_host.mode(Mode::Current, 3840, 2160, 60_000);
    right_host.scale(2);
    right_host.done();
    for _ in 0..4 {
        f.run();
    }

    let last_mode = |output: &TestObject<WlOutput>| {
        output
            .data
            .events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|event| match event {
                wl_output::Event::Mode { width, height, .. } => Some((*width, *height)),
                _ => None,
            })
    };
    assert_eq!(last_mode(&left), Some((3840, 2160)));
    assert_eq!(last_mode(&right), Some((3840, 2160)));
    check_output_position_event(&right, (3840, 0));

    left_host.mode(Mode::Current, 1600, 900, 60_000);
    left_host.done();
    for _ in 0..3 {
        f.run();
    }
    assert_eq!(last_mode(&left), Some((3200, 1800)));
}

#[test]
fn output_position_update_does_not_commit_unchanged_surfaces() {
    use s_proto::wl_output::Mode;

    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let manager = f.enable_xdg_output();
    let (wl, host) = f.new_output(0, 0);
    let _xdg = f.create_xdg_output(&manager, wl.obj.clone());
    let host_xdg = f.testwl.get_xdg_output(&host).unwrap();
    host.mode(Mode::Current, 1920, 1080, 60_000);
    host_xdg.logical_position(0, 0);
    host_xdg.logical_size(1920, 1080);
    host.done();
    f.testwl.dispatch();
    f.run();
    f.run();

    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &host);
    f.run();
    f.run();
    let before = f.testwl.get_surface_data(id).unwrap().commits;
    assert!(before > 0);

    host_xdg.logical_position(10, 0);
    host.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    assert_eq!(f.testwl.get_surface_data(id).unwrap().commits, before);
}

#[test]
fn stale_surface_preference_during_unplug_keeps_the_surviving_scale() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    f.satellite.compositor_scaling = true;
    let comp = f.compositor();
    let (_, low) = f.new_output(0, 0);
    low.scale(1);
    low.done();
    let (_, high) = f.new_output(1000, 0);
    high.scale(2);
    high.done();
    let (_, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &high);
    f.testwl.add_surface_to_output(id, &low);
    f.run();
    assert_eq!(f.satellite.global_scale, 2.0);
    let fs = f
        .testwl
        .get_surface_data(id)
        .unwrap()
        .fractional
        .clone()
        .unwrap();
    fs.preferred_scale(240);
    f.remove_output(high);
    assert_eq!(f.satellite.global_scale, 1.0);
}

#[test]
fn scale_changes_before_window_association_reach_the_first_configure() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    f.satellite.compositor_scaling = true;
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let (buffer, surface) = comp.create_surface();
    f.run();
    f.run();
    output.scale(2);
    output.done();
    f.testwl.dispatch();
    f.run();
    assert_eq!(f.satellite.global_scale, 2.0);
    let win = Window::new(1);
    f.new_window(
        win,
        false,
        WindowData {
            dims: WindowDims {
                width: 50,
                height: 50,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    f.map_window(&comp, win, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    f.testwl.move_surface_to_output(id, &output);
    f.testwl
        .get_surface_data(id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(240);
    f.testwl
        .configure_toplevel(id, 100, 100, vec![xdg_toplevel::State::Activated]);
    f.run();
    f.run();
    assert_eq!(f.connection().window(win).dims.width, 200);
}

#[test]
fn scale_override_applies_before_and_after_outputs_are_available() {
    let mut f = TestFixture::new_with_options(SetupOptions {
        base_scale: Some(1.5),
        ..Default::default()
    });
    let _compositor = f.compositor();
    assert_eq!(f.satellite.global_scale, 1.5);
    let (_, output) = f.new_output(0, 0);
    f.run();
    assert_eq!(f.satellite.global_scale, 1.5);
    f.remove_output(output);
    assert_eq!(f.satellite.global_scale, 1.5);
}

#[test]
fn release_output_repositions_remaining_output() {
    let (mut f, _) = TestFixture::new_with_compositor();
    let (left, upstream) = f.new_output(0, 0);
    let (right, _) = f.new_output(1000, 0);
    f.run();
    f.run();
    check_output_position_event(&right, (1000, 0));
    assert!(upstream.is_alive());

    left.obj.release();
    f.run();
    f.run();

    assert!(!upstream.is_alive());
    assert_eq!(f.satellite.world.query::<&WlOutput>().iter().count(), 1);
    check_output_position_event(&right, (0, 0));
}

#[test]
fn rotated_xdg_output_uses_transformed_logical_size_once() {
    use s_proto::wl_output::{Mode, Subpixel, Transform};

    for (scaling, transform_last) in [(true, false), (true, true), (false, false)] {
        let (mut f, _) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = scaling;
        let man = f.enable_xdg_output();
        let (wl, host) = f.new_output(0, 0);
        let xdg = f.create_xdg_output(&man, wl.obj.clone());
        let host_xdg = f.testwl.get_xdg_output(&host).unwrap();
        let rotate = || {
            host.geometry(
                0,
                0,
                0,
                0,
                Subpixel::None,
                "test".into(),
                "portrait".into(),
                Transform::_90,
            );
        };

        if !transform_last {
            rotate();
        }
        host_xdg.logical_position(0, 0);
        host.mode(Mode::Current, 3840, 2160, 60000);
        host_xdg.logical_size(1080, 1920);
        if transform_last {
            rotate();
        }
        host.done();
        f.testwl.dispatch();
        f.run();
        f.run();

        if scaling {
            assert_eq!(f.satellite.global_scale, 2.0);
        }
        let events = xdg.data.events.lock().unwrap();
        let size = events.iter().rev().find_map(|event| match event {
            zxdg_output_v1::Event::LogicalSize { width, height } => Some((*width, *height)),
            _ => None,
        });
        assert_eq!(size, Some((2160, 3840)));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, zxdg_output_v1::Event::Done))
        );
        // Version 3 commits both objects with wl_output.done.
        assert!(matches!(
            wl.data.events.lock().unwrap().last(),
            Some(wl_output::Event::Done)
        ));
        assert!(
            wl.data.last_event_index.load(Ordering::Relaxed)
                > xdg.data.last_event_index.load(Ordering::Relaxed)
        );
    }
}

#[test]
fn fractional_layout_translates_negative_origins_before_rounding() {
    use super::event::{OutputDimensions, X11OutputPosition, recalculate_x11_output_positions};

    let mut world = hecs::World::new();
    let outputs = [(-1463, -540), (0, -540), (-1463, 0)].map(|(x, y)| {
        world.spawn((OutputDimensions {
            x,
            y,
            ..Default::default()
        },))
    });

    recalculate_x11_output_positions(&mut world, true, 1.75);

    let positions = outputs.map(|id| {
        let pos = world.get::<&X11OutputPosition>(id).unwrap();
        (pos.x, pos.y)
    });
    assert_eq!(positions, [(0, 0), (2560, 0), (0, 945)]);
}

#[test]
fn release_after_unplug_removes_the_output_binding() {
    let (mut f, _) = TestFixture::new_with_compositor();
    let (client, output) = f.new_output(0, 0);
    f.run();
    let binding = f
        .satellite
        .world
        .query::<&super::event::OutputDimensions>()
        .iter()
        .next()
        .unwrap()
        .0;
    f.remove_output(output);
    client.obj.release();
    f.run();
    f.run();
    assert!(!f.satellite.world.contains(binding));
}

#[test]
fn xdg_and_wl_output_can_be_destroyed_in_either_order() {
    for xdg_first in [true, false] {
        let (mut f, _) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = true;
        let manager = f.enable_xdg_output();
        let (client, host) = f.new_output(0, 0);
        let xdg = f.create_xdg_output(&manager, client.obj.clone());
        let binding = f
            .satellite
            .world
            .query::<&super::event::OutputDimensions>()
            .iter()
            .next()
            .unwrap()
            .0;
        if xdg_first {
            xdg.destroy();
            f.run();
            client.release();
        } else {
            client.release();
            f.run();
            xdg.destroy();
        }
        f.run();
        f.run();
        assert!(!f.satellite.world.contains(binding));
        f.remove_output(host);
    }
}

#[test]
fn moving_an_output_recomputes_rounded_mode_edges_without_xdg_output() {
    let (mut f, _) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    f.satellite.base_scale_override = Some(1.5);
    let (_, _anchor) = f.new_output(0, 0);
    f.run();
    let (client, host) = f.new_output(1000, 0);
    host.mode(s_proto::wl_output::Mode::Current, 801, 600, 60_000);
    host.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    let width = || {
        client
            .data
            .events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|evt| match evt {
                wl_output::Event::Mode { width, .. } => Some(*width),
                _ => None,
            })
    };
    assert_eq!(width(), Some(1202));
    f.testwl.move_output(&host, 1001, 0);
    f.run();
    f.run();
    assert_eq!(width(), Some(1201));
}

#[test]
fn popup_transient_parent_overrides_other_application_hover_and_focus() {
    for scale in [1, 2] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        let (_, output) = f.new_output(500, 100);
        output.scale(scale);
        output.done();
        f.run();
        f.run();
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
        let parent = Window::new(1);
        let (_, parent_id) = f.create_toplevel(&comp, parent);
        f.testwl.move_surface_to_output(parent_id, &output);
        f.run();
        let other_app = Window::new(2);
        let (_, other_id) = f.create_toplevel(&comp, other_app);
        f.testwl.move_pointer_to(other_id, 1.0, 1.0);
        f.run();
        assert_eq!(f.satellite.last_hovered, Some(other_app));
        assert_eq!(f.satellite.last_focused_toplevel, Some(other_app));
        let dims = f.connection().windows[&parent].dims;
        let popup = Window::new(3);
        let (surface, popup_id) = f.create_popup(
            &comp,
            PopupBuilder::new(popup, parent, parent_id)
                .transient_for(parent)
                .x(dims.x + 54 * scale as i16)
                .y(dims.y + 20 * scale as i16)
                .scale(scale),
        );
        // Remapping must choose the explicit parent again, even after focus
        // has changed, without retaining a stale Wayland role.
        f.satellite.unmap_window(popup);
        surface.obj.destroy();
        f.run();
        assert!(f.testwl.get_surface_data(popup_id).is_none());
        let (buffer, surface) = comp.create_surface();
        f.satellite.map_window(popup);
        f.map_window(&comp, popup, &surface.obj, &buffer);
        f.run();
        let remapped = f.check_new_surface();
        let data = f.testwl.get_surface_data(remapped).unwrap();
        assert_eq!(
            data.popup().parent.id(),
            f.testwl
                .get_surface_data(parent_id)
                .unwrap()
                .xdg()
                .surface
                .id()
        );
    }
}

#[test]
fn popup_invalid_transient_parent_uses_existing_fallback() {
    for invalid in [
        "unknown",
        "self",
        "unmapped",
        "destroyed",
        "no-role",
        "unconfigured",
    ] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
        let invalid_parent = Window::new(1);
        if matches!(invalid, "unmapped" | "destroyed" | "unconfigured") {
            f.create_toplevel(&comp, invalid_parent);
            if invalid == "unconfigured" {
                let entity = f.satellite.windows[&invalid_parent];
                f.satellite
                    .world
                    .get::<&mut super::SurfaceRole>(entity)
                    .unwrap()
                    .xdg_mut()
                    .unwrap()
                    .configured = false;
            } else {
                f.satellite.unmap_window(invalid_parent);
                if invalid == "destroyed" {
                    f.satellite.destroy_window(invalid_parent);
                }
                f.run();
            }
        } else if invalid == "no-role" {
            f.new_window(invalid_parent, false, WindowData::default());
            f.satellite.map_window(invalid_parent);
        }
        let fallback = Window::new(2);
        let (_, fallback_id) = f.create_toplevel(&comp, fallback);
        f.testwl.move_pointer_to(fallback_id, 1.0, 1.0);
        f.run();
        let popup = Window::new(3);
        let explicit = if invalid == "self" {
            popup
        } else {
            invalid_parent
        };
        f.create_popup(
            &comp,
            PopupBuilder::new(popup, fallback, fallback_id).transient_for(explicit),
        );
    }
}

#[test]
fn popup_stale_hover_uses_focused_parent() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let parent = Window::new(1);
    let (_, parent_id) = f.create_toplevel(&comp, parent);
    f.satellite.last_hovered = Some(Window::new(99));
    f.create_popup(&comp, PopupBuilder::new(Window::new(2), parent, parent_id));
}

#[test]
fn popup_transient_parent_can_be_cleared_before_remap() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let parent = Window::new(1);
    let (_, parent_id) = f.create_toplevel(&comp, parent);
    let fallback = Window::new(2);
    let (_, fallback_id) = f.create_toplevel(&comp, fallback);
    let popup = Window::new(3);
    let (surface, _) = f.create_popup(
        &comp,
        PopupBuilder::new(popup, parent, parent_id).transient_for(parent),
    );
    f.satellite.unmap_window(popup);
    surface.obj.destroy();
    f.satellite.set_transient_for(popup, None);
    f.run();
    f.satellite.last_hovered = None;
    f.satellite.last_focused_toplevel = Some(fallback);
    let (buffer, surface) = comp.create_surface();
    f.map_window(&comp, popup, &surface.obj, &buffer);
    f.run();
    let remapped = f.check_new_surface();
    assert_eq!(
        f.testwl
            .get_surface_data(remapped)
            .unwrap()
            .popup()
            .parent
            .id(),
        f.testwl
            .get_surface_data(fallback_id)
            .unwrap()
            .xdg()
            .surface
            .id()
    );
}

#[test]
fn popup_explicit_parent_can_be_an_active_popup() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let root = Window::new(1);
    let (_, root_id) = f.create_toplevel(&comp, root);
    let popup = Window::new(2);
    let (_, popup_id) = f.create_popup(
        &comp,
        PopupBuilder::new(popup, root, root_id).transient_for(root),
    );
    let other = Window::new(3);
    f.create_toplevel(&comp, other);
    f.satellite.last_hovered = Some(other);
    f.create_popup(
        &comp,
        PopupBuilder::new(Window::new(4), popup, popup_id).transient_for(popup),
    );
}

#[test]
fn popup_without_a_valid_parent_becomes_toplevel() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let popup = Window::new(1);
    let (buffer, surface) = comp.create_surface();
    f.new_window(popup, false, WindowData::default());
    f.satellite
        .set_window_role(popup, crate::xstate::WindowRole::Popup);
    f.satellite.set_transient_for(popup, Some(Window::new(99)));
    f.map_window(&comp, popup, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    assert!(matches!(
        f.testwl.get_surface_data(id).unwrap().role,
        Some(testwl::SurfaceRole::Toplevel(_))
    ));
}

#[test]
fn popup_uses_unique_group_parent_before_other_application_hover() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let parent = Window::new(1);
    let (_, parent_id) = f.create_toplevel(&comp, parent);
    let group = Window::new(99);
    let entity = f.satellite.windows[&parent];
    f.satellite
        .world
        .get::<&mut super::WindowData>(entity)
        .unwrap()
        .attrs
        .group = Some(group);
    let other = Window::new(2);
    let (_, other_id) = f.create_toplevel(&comp, other);
    f.testwl.move_pointer_to(other_id, 1.0, 1.0);
    f.run();
    let popup = Window::new(3);
    let (buffer, surface) = comp.create_surface();
    f.new_window(
        popup,
        true,
        WindowData {
            mapped: true,
            dims: WindowDims {
                x: 104,
                y: 0,
                width: 54,
                height: 506,
            },
            ..Default::default()
        },
    );
    let entity = f.satellite.windows[&popup];
    f.satellite
        .world
        .get::<&mut super::WindowData>(entity)
        .unwrap()
        .attrs
        .group = Some(group);
    f.map_window(&comp, popup, &surface.obj, &buffer);
    f.run();
    let popup_id = f.check_new_surface();
    let data = f.testwl.get_surface_data(popup_id).unwrap();
    assert_eq!(
        data.popup().parent.id(),
        f.testwl
            .get_surface_data(parent_id)
            .unwrap()
            .xdg()
            .surface
            .id()
    );
}

#[test]
fn pointer_lock_region_uses_surface_scale() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let (_, output) = f.new_output(0, 0);
    output.scale(2);
    output.done();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);
    f.testwl.move_surface_to_output(id, &output);
    f.run();
    let region = comp.create_region();
    region.add(4, 8, 20, 24);
    let lock = TestObject::<ZwpLockedPointerV1>::from_request(
        &comp.pointer_constraints.obj,
        zwp_pointer_constraints_v1::Request::LockPointer {
            surface: surface.obj.clone(),
            pointer: pointer.obj.clone(),
            region: Some(region.obj.clone()),
            lifetime: WEnum::Value(zwp_pointer_constraints_v1::Lifetime::Persistent),
        },
    );
    f.run();
    f.run();
    assert_eq!(
        f.testwl.locked_pointer().unwrap().region,
        Some(vec![(2, 4, 10, 12)])
    );
    region.add(8, 8, 4, 4);
    region.destroy();
    output.scale(1);
    output.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    assert_eq!(
        f.testwl.locked_pointer().unwrap().region,
        Some(vec![(4, 8, 20, 24)])
    );
    let empty = comp.create_region();
    lock.set_region(Some(&empty.obj));
    surface.commit();
    f.run();
    f.run();
    assert_eq!(f.testwl.locked_pointer().unwrap().region, Some(vec![]));
    lock.set_region(None);
    surface.commit();
    f.run();
    f.run();
    assert_eq!(f.testwl.locked_pointer().unwrap().region, None);
    output.scale(2);
    output.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    assert_eq!(f.testwl.locked_pointer().unwrap().region, None);
}

#[test]
fn confined_pointer_rescales_the_replacement_region() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let (_, output) = f.new_output(0, 0);
    let (surface, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &output);
    f.run();
    let region = comp.create_region();
    region.add(2, 4, 16, 20);
    let confined = TestObject::<ZwpConfinedPointerV1>::from_request(
        &comp.pointer_constraints.obj,
        zwp_pointer_constraints_v1::Request::ConfinePointer {
            surface: surface.obj.clone(),
            pointer: pointer.obj.clone(),
            region: None,
            lifetime: WEnum::Value(zwp_pointer_constraints_v1::Lifetime::Persistent),
        },
    );
    confined.set_region(Some(&region.obj));
    region.destroy();
    surface.commit();
    f.run();
    f.run();
    assert_eq!(f.testwl.confined_region(), Some(&vec![(2, 4, 16, 20)]));
    output.scale(2);
    output.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    assert_eq!(f.testwl.confined_region(), Some(&vec![(1, 2, 8, 10)]));
    confined.set_region(None);
    surface.commit();
    f.run();
    f.run();
    assert_eq!(f.testwl.confined_region(), None);
}

fn constrain_two_surfaces(
    comp: &Compositor,
    first: &WlSurface,
    second: &WlSurface,
    region: &WlRegion,
    lifetime: zwp_pointer_constraints_v1::Lifetime,
) -> (
    TestObject<ZwpLockedPointerV1>,
    TestObject<ZwpConfinedPointerV1>,
) {
    let pointer =
        TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let lock = TestObject::<ZwpLockedPointerV1>::from_request(
        &comp.pointer_constraints.obj,
        zwp_pointer_constraints_v1::Request::LockPointer {
            surface: first.clone(),
            pointer: pointer.obj.clone(),
            region: Some(region.clone()),
            lifetime: WEnum::Value(lifetime),
        },
    );
    let confined = TestObject::<ZwpConfinedPointerV1>::from_request(
        &comp.pointer_constraints.obj,
        zwp_pointer_constraints_v1::Request::ConfinePointer {
            surface: second.clone(),
            pointer: pointer.obj.clone(),
            region: Some(region.clone()),
            lifetime: WEnum::Value(lifetime),
        },
    );
    (lock, confined)
}

#[test]
fn pointer_constraints_wait_for_their_own_surface_commit() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let (_, output) = f.new_output(0, 0);
    let (first, id) = f.create_toplevel(&comp, Window::new(1));
    let (second, _) = f.create_toplevel(&comp, Window::new(2));
    let region = comp.create_region();
    region.add(2, 4, 16, 20);
    let (lock, confined) = constrain_two_surfaces(
        &comp,
        &first,
        &second,
        &region,
        zwp_pointer_constraints_v1::Lifetime::Persistent,
    );
    lock.set_cursor_position_hint(8.0, 12.0);
    first.set_input_region(Some(&region.obj));
    first.commit();
    f.run();
    f.run();

    // A scale change commits the viewport, but must not publish pending client state.
    let replacement = comp.create_region();
    replacement.add(4, 8, 24, 28);
    lock.set_region(Some(&replacement.obj));
    confined.set_region(Some(&replacement.obj));
    first.set_input_region(Some(&replacement.obj));
    replacement.add(1, 1, 10, 10);
    replacement.destroy();
    lock.set_cursor_position_hint(20.0, 30.0);
    output.scale(2);
    output.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    let old = Some(vec![(1, 2, 8, 10)]);
    let new = Some(vec![(2, 4, 12, 14)]);
    let locked = f.testwl.locked_pointer().unwrap();
    assert_eq!(locked.region, old);
    assert_eq!(locked.cursor_hint, Some(testwl::Vec2f { x: 4.0, y: 6.0 }));
    assert_eq!(f.testwl.confined_region(), old.as_ref());
    assert_eq!(f.testwl.get_surface_data(id).unwrap().input_region, old);

    first.commit();
    f.run();
    f.run();
    let locked = f.testwl.locked_pointer().unwrap();
    assert_eq!(locked.region, new);
    assert_eq!(locked.cursor_hint, Some(testwl::Vec2f { x: 10.0, y: 15.0 }));
    assert_eq!(f.testwl.get_surface_data(id).unwrap().input_region, new);
    assert_eq!(f.testwl.confined_region(), old.as_ref());
    second.commit();
    f.run();
    f.run();
    assert_eq!(f.testwl.confined_region(), new.as_ref());

    lock.set_region(None);
    confined.set_region(None);
    first.set_input_region(None);
    output.scale(1);
    output.done();
    f.testwl.dispatch();
    f.run();
    f.run();
    let unscaled = Some(vec![(4, 8, 24, 28)]);
    assert_eq!(f.testwl.locked_pointer().unwrap().region, unscaled);
    assert_eq!(f.testwl.confined_region(), unscaled.as_ref());
    assert_eq!(
        f.testwl.get_surface_data(id).unwrap().input_region,
        unscaled
    );
    first.commit();
    second.commit();
    f.run();
    f.run();
    assert_eq!(f.testwl.locked_pointer().unwrap().region, None);
    assert_eq!(f.testwl.confined_region(), None);
    assert_eq!(f.testwl.get_surface_data(id).unwrap().input_region, None);
}

#[test]
fn pointer_constraints_respect_lifetime_after_deactivation() {
    use zwp_pointer_constraints_v1::Lifetime;
    for lifetime in [Lifetime::Oneshot, Lifetime::Persistent] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        f.satellite.compositor_scaling = true;
        let (_, output) = f.new_output(0, 0);
        let (first, _) = f.create_toplevel(&comp, Window::new(1));
        let (second, _) = f.create_toplevel(&comp, Window::new(2));
        let region = comp.create_region();
        region.add(2, 4, 16, 20);
        let (lock, confined) = constrain_two_surfaces(&comp, &first, &second, &region, lifetime);
        f.run();
        f.run();
        let locked = &f.testwl.locked_pointer().unwrap().object;
        locked.locked();
        locked.unlocked();
        let confine = &f.testwl.confined_pointer().unwrap().object;
        confine.confined();
        confine.unconfined();
        f.testwl.dispatch();
        f.run();
        f.run();
        assert_eq!(lock.data.events.lock().unwrap().len(), 2);
        assert_eq!(confined.data.events.lock().unwrap().len(), 2);
        output.scale(2);
        output.done();
        f.testwl.dispatch();
        f.run();
        f.run();
        let expected = if lifetime == Lifetime::Oneshot {
            Some(vec![(2, 4, 16, 20)])
        } else {
            Some(vec![(1, 2, 8, 10)])
        };
        assert_eq!(f.testwl.locked_pointer().unwrap().region, expected);
        assert_eq!(f.testwl.confined_region(), expected.as_ref());
        lock.destroy();
        confined.destroy();
        f.run();
        f.run();
        assert!(f.testwl.locked_pointer().is_none());
        assert!(f.testwl.confined_pointer().is_none());
    }
}

#[test]
fn pointer_constraints_do_not_follow_remapped_windows() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let (_, output) = f.new_output(0, 0);
    let (first, _) = f.create_toplevel(&comp, Window::new(1));
    let (second, _) = f.create_toplevel(&comp, Window::new(2));
    let region = comp.create_region();
    region.add(2, 4, 16, 20);
    let (lock, confined) = constrain_two_surfaces(
        &comp,
        &first,
        &second,
        &region,
        zwp_pointer_constraints_v1::Lifetime::Persistent,
    );
    lock.set_cursor_position_hint(8.0, 12.0);
    confined.set_region(None);
    first.set_input_region(Some(&region.obj));
    f.run();
    f.run();
    for (win, surface, scale) in [(Window::new(1), first, 2), (Window::new(2), second, 1)] {
        f.satellite.unmap_window(win);
        surface.destroy();
        f.run();
        let (buffer, next) = comp.create_surface();
        f.map_window(&comp, win, &next.obj, &buffer);
        f.run();
        let id = f.check_new_surface();
        assert_eq!(f.testwl.get_surface_data(id).unwrap().input_region, None);
        output.scale(scale);
        output.done();
        f.testwl.dispatch();
        f.run();
        f.run();
        assert_eq!(f.testwl.locked_pointer().unwrap().cursor_hint, None);
        assert_eq!(
            f.testwl.locked_pointer().unwrap().region,
            Some(vec![(2, 4, 16, 20)])
        );
        // The second constraint survives the first remap, then stops tracking scale.
        assert_eq!(f.testwl.confined_region(), Some(&vec![(1, 2, 8, 10)]));
    }
    lock.destroy();
    confined.destroy();
    f.run();
}

#[test]
fn input_region_replacement_under_compositor_scaling() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.satellite.compositor_scaling = true;
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);

    let surface_entity = f.satellite.windows[&win];
    f.satellite
        .world
        .get::<&mut super::event::SurfaceScaleFactor>(surface_entity)
        .unwrap()
        .0 = 2.0;

    let region = comp.create_region();
    region
        .send_request(Req::<WlRegion>::Add {
            x: 40,
            y: 80,
            width: 400,
            height: 200,
        })
        .unwrap();

    surface
        .send_request(Req::<WlSurface>::SetInputRegion {
            region: Some(region.obj.clone()),
        })
        .unwrap();
    surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

    f.run();
    f.run();

    let surface_data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(surface_data.input_region, Some(vec![(20, 40, 200, 100)]));

    let region2 = comp.create_region();
    region2
        .send_request(Req::<WlRegion>::Add {
            x: 10,
            y: 20,
            width: 50,
            height: 60,
        })
        .unwrap();
    region2
        .send_request(Req::<WlRegion>::Add {
            x: 100,
            y: 120,
            width: 80,
            height: 40,
        })
        .unwrap();
    surface
        .send_request(Req::<WlSurface>::SetInputRegion {
            region: Some(region2.obj.clone()),
        })
        .unwrap();
    surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

    f.run();
    f.run();

    let surface_data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(
        surface_data.input_region,
        Some(vec![(5, 10, 25, 30), (50, 60, 40, 20)])
    );

    surface
        .send_request(Req::<WlSurface>::SetInputRegion { region: None })
        .unwrap();
    surface.send_request(Req::<WlSurface>::Commit {}).unwrap();

    f.run();
    f.run();

    let surface_data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(surface_data.input_region, None);
}

#[test]
fn surface_destroy_with_active_input_region() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (surface, id) = f.create_toplevel(&comp, win);

    for i in 1..=5 {
        let region = comp.create_region();
        region
            .send_request(Req::<WlRegion>::Add {
                x: i * 10,
                y: i * 10,
                width: 100,
                height: 100,
            })
            .unwrap();
        surface
            .send_request(Req::<WlSurface>::SetInputRegion {
                region: Some(region.obj),
            })
            .unwrap();
        surface.send_request(Req::<WlSurface>::Commit {}).unwrap();
        f.run();
    }

    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.input_region, Some(vec![(50, 50, 100, 100)]));

    f.satellite.unmap_window(win);
    f.satellite.destroy_window(win);
    surface.obj.destroy();
    f.run();
    f.run();

    assert!(f.testwl.get_surface_data(id).is_none());
}

#[test]
fn legacy_scale_updates_the_input_mask_without_a_pointer_constraint() {
    let mut f = TestFixture::new_pre_connect(|testwl| testwl.enable_fractional_scale());
    let comp = f.compositor();
    let (_, output) = f.new_output(0, 0);
    let (surface, id) = f.create_toplevel(&comp, Window::new(1));
    f.testwl.move_surface_to_output(id, &output);
    let region = comp.create_region();
    region.add(20, 40, 100, 80);
    surface.set_input_region(Some(&region.obj));
    surface.commit();
    f.run();
    f.run();
    let host = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(host.input_region, Some(vec![(20, 40, 100, 80)]));
    host.fractional.as_ref().unwrap().preferred_scale(240);
    f.testwl.dispatch();
    f.run();
    f.run();
    assert_eq!(
        f.testwl.get_surface_data(id).unwrap().input_region,
        Some(vec![(10, 20, 50, 40)])
    );
}

#[test]
fn popup_reposition_is_relative_to_the_selected_parent() {
    for scale in [1, 2] {
        let (mut f, comp) = TestFixture::new_with_compositor();
        let (_, output) = f.new_output(500, 720);
        output.scale(scale);
        output.done();
        f.run();
        f.run();
        let root = Window::new(1);
        let (_, root_id) = f.create_toplevel(&comp, root);
        f.testwl.move_surface_to_output(root_id, &output);
        f.run();
        let parent = Window::new(2);
        let (_, parent_id) = f.create_popup(
            &comp,
            PopupBuilder::new(parent, root, root_id)
                .transient_for(root)
                .x(540)
                .y(760)
                .scale(scale),
        );
        f.testwl.move_surface_to_output(parent_id, &output);
        f.run();
        let pd = f.connection().windows[&parent].dims;
        let popup = Window::new(3);
        let (_, popup_id) = f.create_popup(
            &comp,
            PopupBuilder::new(popup, parent, parent_id)
                .transient_for(parent)
                .x(pd.x + 20 * scale as i16)
                .y(pd.y + 10 * scale as i16)
                .scale(scale),
        );
        let new_dims = WindowDims {
            x: pd.x + 30 * scale as i16,
            y: pd.y + 15 * scale as i16,
            width: 50,
            height: 50,
        };
        f.reconfigure_window(popup, new_dims, true);
        f.run();
        f.run();
        let data = f.testwl.get_surface_data(popup_id).unwrap();
        assert_eq!(
            data.popup().positioner_state.offset,
            testwl::Vec2 { x: 30, y: 15 }
        );
    }
}

#[test]
fn popup_group_fallback_is_unambiguous_and_keeps_explicit_priority() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    TestObject::<WlPointer>::from_request(&comp.seat.obj, wl_seat::Request::GetPointer {});
    let group = Window::new(99);
    let a = Window::new(1);
    let b = Window::new(2);
    for window in [a, b] {
        f.create_toplevel(&comp, window);
        let entity = f.satellite.windows[&window];
        f.satellite
            .world
            .get::<&mut super::WindowData>(entity)
            .unwrap()
            .attrs
            .group = Some(group);
    }
    let other = Window::new(3);
    let (_, other_id) = f.create_toplevel(&comp, other);
    f.testwl.move_pointer_to(other_id, 1.0, 1.0);
    f.run();
    let popup = Window::new(4);
    f.new_window(popup, true, WindowData::default());
    let entity = f.satellite.windows[&popup];
    f.satellite
        .world
        .get::<&mut super::WindowData>(entity)
        .unwrap()
        .attrs
        .group = Some(group);
    assert_eq!(f.satellite.popup_parent(popup, None), None);
    assert_eq!(f.satellite.popup_parent(popup, Some(a)), Some(a));
    f.satellite.unmap_window(b);
    f.run();
    assert_eq!(f.satellite.popup_parent(popup, None), Some(a));
    assert_eq!(f.satellite.popup_parent(popup, Some(other)), Some(other));
    f.satellite.unmap_window(a);
    f.run();
    assert_eq!(f.satellite.popup_parent(popup, None), None);
}

// Replay only geometry/events captured from the live anomaly; no real browser.
#[test]
fn popup_coordinate_replay_keeps_parent_space_across_output_enter() {
    let mut f = TestFixture::new_pre_connect(|wl| wl.enable_fractional_scale());
    let comp = f.compositor();
    f.new_output(2160, 0);
    let (_, left) = f.new_output(0, 720);
    let (_, right) = f.new_output(3440, 720);
    f.run();
    f.run();
    let root = Window::new(1);
    let (_, root_id) = f.create_toplevel(&comp, root);
    f.testwl.move_surface_to_output(root_id, &left);
    f.testwl
        .get_surface_data(root_id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(180);
    f.run();
    f.run();
    assert_eq!(f.connection().window(root).dims.x, 0);
    assert_eq!(f.connection().window(root).dims.y, 720);
    let first = Window::new(2);
    let (_, first_id) = f.create_popup(
        &comp,
        PopupBuilder::new(first, root, root_id)
            .x(241)
            .y(748)
            .width(800)
            .height(1412)
            .scale(1.5),
    );
    f.testwl.move_surface_to_output(first_id, &right);
    f.run();
    f.run();
    let a = f.connection().window(first).dims;
    // Model the monitor-bound clamp suggested by the captured x=3440-800.
    // This is an explicit client model, not a claim to execute Chromium code.
    let requested_second_x = (a.x as i32 + a.width as i32).min(3440 - 800) as i16;
    f.satellite.last_hovered = Some(root);
    let second = Window::new(3);
    let (_, second_id) = f.create_popup(
        &comp,
        PopupBuilder::new(second, root, root_id)
            .x(requested_second_x)
            .y(798)
            .width(800)
            .height(1317)
            .scale(1.5),
    );
    f.testwl.move_surface_to_output(second_id, &right);
    f.run();
    f.run();
    let b = f.connection().window(second).dims;
    assert!(
        (b.x as i32 - a.x as i32 - a.width as i32).abs() <= 2,
        "popup output enter must not change its parent-relative X11 frame"
    );
}

#[test]
fn popup_coordinate_replay_preserves_nonzero_parent_origin() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.new_output(0, 0);
    let (_, output) = f.new_output(500, 100);
    let root = Window::new(1);
    let (_, root_id) = f.create_toplevel(&comp, root);
    f.testwl.move_surface_to_output(root_id, &output);
    f.run();
    f.run();
    let first = Window::new(2);
    let (_, first_id) =
        f.create_popup(&comp, PopupBuilder::new(first, root, root_id).x(510).y(110));
    // xdg_popup.configure is relative to the parent, even before output enter.
    assert_eq!(f.connection().window(first).dims.x, 510);
    assert_eq!(f.connection().window(first).dims.y, 110);
    f.testwl.move_surface_to_output(first_id, &output);
    f.run();
    f.run();
}

#[test]
fn popup_coordinates_signed_nested_parent_scale_and_output_relocation() {
    let mut f = TestFixture::new_pre_connect(|wl| wl.enable_fractional_scale());
    let comp = f.compositor();
    f.new_output(0, 0);
    let (_, output) = f.new_output(500, 100);
    let root = Window::new(1);
    let (_, root_id) = f.create_toplevel(&comp, root);
    f.testwl.move_surface_to_output(root_id, &output);
    f.testwl
        .get_surface_data(root_id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(180);
    f.run();
    f.run();
    let first = Window::new(2);
    let (_, first_id) = f.create_popup(
        &comp,
        PopupBuilder::new(first, root, root_id)
            .x(470)
            .y(70)
            .width(90)
            .height(90)
            .scale(1.5),
    );
    assert_eq!(
        (
            f.connection().window(first).dims.x,
            f.connection().window(first).dims.y
        ),
        (470, 70)
    );
    f.testwl.move_surface_to_output(first_id, &output);
    // The parent's scale projects position; a different child scale sizes its viewport.
    f.testwl
        .get_surface_data(first_id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(120);
    f.run();
    f.run();
    let nested = Window::new(3);
    let (_, nested_id) = f.create_popup(
        &comp,
        PopupBuilder::new(nested, first, first_id)
            .transient_for(first)
            .x(450)
            .y(55)
            .width(20)
            .height(20),
    );
    f.testwl.move_surface_to_output(nested_id, &output);
    f.run();
    f.run();
    assert_eq!(
        (
            f.connection().window(nested).dims.x,
            f.connection().window(nested).dims.y
        ),
        (450, 55)
    );
    let wanted = WindowDims {
        x: 515,
        y: 115,
        width: 90,
        height: 90,
    };
    f.reconfigure_window(first, wanted, true);
    f.run();
    f.run();
    let a = f.connection().window(first).dims;
    assert_eq!((a.x, a.y), (515, 115));
    // Its first parent has moved by (45,45), without a new nested configure.
    let b = f.connection().window(nested).dims;
    assert_eq!((b.x, b.y), (495, 100));
    let data = f.testwl.get_surface_data(first_id).unwrap();
    assert_eq!(
        data.popup().positioner_state.offset,
        testwl::Vec2 { x: 10, y: 10 }
    );
    // Output movement updates the root first and then every descendant once.
    f.testwl.move_output(&output, 650, 250);
    f.run();
    f.run();
    assert_eq!(
        (
            f.connection().window(root).dims.x,
            f.connection().window(root).dims.y
        ),
        (650, 250)
    );
    assert_eq!(
        (
            f.connection().window(first).dims.x,
            f.connection().window(first).dims.y
        ),
        (665, 265)
    );
    assert_eq!(
        (
            f.connection().window(nested).dims.x,
            f.connection().window(nested).dims.y
        ),
        (645, 250)
    );
}

#[test]
fn popup_coordinates_parent_move_when_child_is_on_another_output() {
    let mut f = TestFixture::new_pre_connect(|wl| wl.enable_fractional_scale());
    let comp = f.compositor();
    f.new_output(0, 0);
    let (_, left) = f.new_output(500, 100);
    let (_, right) = f.new_output(1500, 100);
    let root = Window::new(1);
    let (_, root_id) = f.create_toplevel(&comp, root);
    f.testwl.move_surface_to_output(root_id, &left);
    f.run();
    f.run();
    let child = Window::new(2);
    let (_, child_id) =
        f.create_popup(&comp, PopupBuilder::new(child, root, root_id).x(510).y(110));
    f.testwl.move_surface_to_output(child_id, &right);
    f.run();
    f.run();
    assert_eq!(
        (
            f.connection().window(child).dims.x,
            f.connection().window(child).dims.y
        ),
        (510, 110)
    );
    f.testwl.move_output(&right, 1600, 200);
    f.run();
    f.run();
    assert_eq!(
        (
            f.connection().window(child).dims.x,
            f.connection().window(child).dims.y
        ),
        (510, 110)
    );
    f.testwl.move_output(&left, 650, 250);
    f.run();
    f.run();
    assert_eq!(
        (
            f.connection().window(child).dims.x,
            f.connection().window(child).dims.y
        ),
        (660, 260)
    );
    // A parent scale change must also update children without a new child configure.
    f.testwl
        .get_surface_data(root_id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(240);
    f.run();
    f.run();
    assert_eq!(
        (
            f.connection().window(child).dims.x,
            f.connection().window(child).dims.y
        ),
        (670, 270)
    );
}

#[test]
fn popup_coordinates_output_move_and_configure_in_one_dispatch() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.new_output(0, 0);
    let (_, output) = f.new_output(500, 100);
    let root = Window::new(1);
    let (_, root_id) = f.create_toplevel(&comp, root);
    f.testwl.move_surface_to_output(root_id, &output);
    f.run();
    f.run();
    let child = Window::new(2);
    let (_, child_id) =
        f.create_popup(&comp, PopupBuilder::new(child, root, root_id).x(510).y(110));
    f.testwl.move_surface_to_output(child_id, &output);
    f.run();
    f.run();
    for configure_first in [true, false] {
        if configure_first {
            f.testwl.configure_toplevel(root_id, 80, 80, vec![]);
        }
        f.testwl.move_output(&output, 650, 250);
        if !configure_first {
            f.testwl.configure_toplevel(root_id, 80, 80, vec![]);
        }
        f.run();
        f.run();
        assert_eq!(
            (
                f.connection().window(root).dims.x,
                f.connection().window(root).dims.y
            ),
            (650, 250)
        );
        assert_eq!(
            (
                f.connection().window(child).dims.x,
                f.connection().window(child).dims.y
            ),
            (660, 260)
        );
        f.testwl.move_output(&output, 500, 100);
        f.run();
        f.run();
    }
}

#[test]
fn maximized_state_tracks_requests_and_configures() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    f.satellite.set_maximized(win, SetState::Add);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        data.toplevel()
            .states
            .contains(&xdg_toplevel::State::Maximized)
    );

    f.satellite.set_maximized(win, SetState::Remove);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        !data
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Maximized)
    );

    f.satellite.set_maximized(win, SetState::Toggle);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        data.toplevel()
            .states
            .contains(&xdg_toplevel::State::Maximized)
    );

    f.satellite.set_maximized(win, SetState::Toggle);
    f.run();
    f.run();

    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        !data
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Maximized)
    );

    f.testwl
        .configure_toplevel(id, 800, 600, vec![xdg_toplevel::State::Maximized]);
    f.run();
    f.run();
    assert!(f.satellite.connection.windows[&win].maximized);

    f.testwl.configure_toplevel(id, 800, 600, vec![]);
    f.run();
    f.run();
    assert!(!f.satellite.connection.windows[&win].maximized);
}

#[test]
fn toplevel_states_are_native_endian_words() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);
    let data = f.testwl.get_surface_data(id).unwrap().toplevel();
    // Unknown state values can contain a known state's byte.
    let states = [0x0102_u32, u32::from(xdg_toplevel::State::Maximized)]
        .into_iter()
        .flat_map(u32::to_ne_bytes)
        .collect();
    data.toplevel.configure(100, 100, states);
    f.testwl.dispatch();
    f.run();
    assert!(f.connection().windows[&win].maximized);
    assert!(!f.connection().windows[&win].fullscreen);
}

#[test]
fn initial_configure_honors_maximized_state() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    f.new_output(0, 0);
    f.run();
    let win = Window::new(2);

    let data = WindowData {
        mapped: true,
        dims: WindowDims {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        },
        fullscreen: false,
        maximized: false,
    };
    f.new_window(win, false, data);

    f.satellite.set_maximized(win, SetState::Add);

    let (buffer, surface) = comp.create_surface();
    f.map_window(&comp, win, &surface.obj, &buffer);
    f.run();
    f.run();

    let id = f.check_new_surface();
    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.toplevel().states, [xdg_toplevel::State::Maximized]);
    assert!(f.connection().windows[&win].maximized);
}

#[test]
fn state_toggles_before_configure() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);

    for _ in 0..2 {
        f.satellite.set_maximized(win, SetState::Toggle);
        f.satellite.set_fullscreen(win, SetState::Toggle);
    }
    f.run();
    f.run();
    let states = &f.testwl.get_surface_data(id).unwrap().toplevel().states;
    assert!(!states.contains(&xdg_toplevel::State::Maximized));
    assert!(!states.contains(&xdg_toplevel::State::Fullscreen));
    assert!(!f.connection().windows[&win].maximized);
    assert!(!f.connection().windows[&win].fullscreen);

    // A compositor-driven change is the starting point for the next request.
    f.testwl
        .configure_toplevel(id, 800, 600, vec![xdg_toplevel::State::Maximized]);
    f.run();
    f.satellite.set_maximized(win, SetState::Toggle);
    f.run();
    f.run();
    assert!(!f.connection().windows[&win].maximized);
}

#[test]
fn withdrawn_window_drops_cached_state() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (surface, _) = f.create_toplevel(&comp, win);
    f.satellite.set_maximized(win, SetState::Add);
    f.satellite.set_fullscreen(win, SetState::Add);
    f.run();
    f.run();
    assert!(f.connection().windows[&win].maximized);
    assert!(f.connection().windows[&win].fullscreen);

    f.satellite.unmap_window(win);
    surface.obj.destroy();
    f.run();
    let (buffer, surface) = comp.create_surface();
    f.map_window(&comp, win, &surface.obj, &buffer);
    f.run();
    let id = f.check_new_surface();
    let states = &f.testwl.get_surface_data(id).unwrap().toplevel().states;
    assert!(!states.contains(&xdg_toplevel::State::Maximized));
    assert!(!states.contains(&xdg_toplevel::State::Fullscreen));
}

#[test]
fn maximized_rapid_toggles_and_idempotence() {
    let (mut f, comp) = TestFixture::new_with_compositor();
    let win = Window::new(1);
    let (_, id) = f.create_toplevel(&comp, win);
    let serial = f
        .testwl
        .get_surface_data(id)
        .unwrap()
        .xdg()
        .last_configure_serial;

    for _ in 0..5 {
        f.satellite.set_maximized(win, SetState::Add);
    }
    f.run();
    f.run();
    let data = f.testwl.get_surface_data(id).unwrap();
    assert_eq!(data.xdg().last_configure_serial, serial + 1);
    assert_eq!(
        data.toplevel()
            .states
            .iter()
            .filter(|&&s| s == xdg_toplevel::State::Maximized)
            .count(),
        1
    );

    for i in 0..4 {
        f.satellite.set_maximized(win, SetState::Toggle);
        f.run();
        f.run();
        let data = f.testwl.get_surface_data(id).unwrap();
        let is_max = data
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Maximized);
        assert_eq!(is_max, i % 2 == 1);
    }

    for _ in 0..5 {
        f.satellite.set_maximized(win, SetState::Remove);
    }
    f.run();
    f.run();
    let data = f.testwl.get_surface_data(id).unwrap();
    assert!(
        !data
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Maximized)
    );
}
