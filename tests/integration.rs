use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{Pid, Signal, WaitOptions};
use std::collections::HashMap;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use testwl::SelectionKind::{Clipboard, Primary};
use wayland_protocols::xdg::{
    decoration::zv1::server::zxdg_toplevel_decoration_v1, shell::server::xdg_toplevel,
};
use wayland_server::Resource;
use wayland_server::protocol::{wl_output, wl_pointer};
use xcb::{Xid, x};
use xwayland_satellite as xwls;
use xwayland_satellite::xstate::{MoveResizeDirection, SetState, WmSizeHintsFlags, WmState};
use xwls::timespec_from_millis;

/// Where the tests' X clients and satellite look for cursor themes.
const CURSOR_PATH: &str = concat!(env!("CARGO_TARGET_TMPDIR"), "/cursor-themes");

#[derive(Default)]
struct TestDataInner {
    compositor_scaling: bool,
    server_created: AtomicBool,
    server_connected: AtomicBool,
    display: Mutex<Option<String>>,
    server: Mutex<Option<UnixStream>>,
    pid: Mutex<Option<u32>>,
    quit_rx: Mutex<Option<UnixStream>>,
}

#[derive(Default, Clone)]
struct TestData(Arc<TestDataInner>);

impl TestData {
    fn new(server: UnixStream, quit_rx: UnixStream, compositor_scaling: bool) -> Self {
        Self(Arc::new(TestDataInner {
            compositor_scaling,
            server: Mutex::new(server.into()),
            quit_rx: Mutex::new(Some(quit_rx)),
            ..Default::default()
        }))
    }
}

impl std::ops::Deref for TestData {
    type Target = Arc<TestDataInner>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl xwls::RunData for TestData {
    fn compositor_scaling(&self) -> bool {
        self.compositor_scaling
    }

    fn created_server(&self) {
        self.server_created.store(true, Ordering::Relaxed);
    }

    fn connected_server(&self) {
        self.server_connected.store(true, Ordering::Relaxed);
    }

    fn quit_rx(&self) -> Option<UnixStream> {
        self.quit_rx.lock().unwrap().take()
    }

    fn xwayland_ready(&self, display: String, pid: u32) {
        *self.display.lock().unwrap() = Some(display);
        *self.pid.lock().unwrap() = Some(pid);
    }

    fn display(&self) -> Option<&str> {
        None
    }

    fn listenfds(&mut self) -> Vec<OwnedFd> {
        Vec::new()
    }

    fn server(&self) -> Option<UnixStream> {
        let mut server = self.server.lock().unwrap();
        assert!(server.is_some());
        server.take()
    }

    fn max_req_len_bytes(&self) -> Option<usize> {
        Some(500)
    }
}

struct Fixture {
    testwl: testwl::Server,
    thread: ManuallyDrop<JoinHandle<Option<()>>>,
    pollfd: PollFd<'static>,
    display: String,
    pid: Pid,
    quit_tx: UnixStream,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let thread = unsafe { ManuallyDrop::take(&mut self.thread) };
        // Sending anything to the quit receiver to stop the main loop. Then we guarantee a main
        // thread does not use file descriptors which outlive the Fixture's BorrowedFd
        // If the receiver end of the pipe closed, the main thread dropped it, which means that
        // thread already terminated
        if self
            .quit_tx
            .write_all(&0_i32.to_ne_bytes())
            .is_err_and(|e| e.kind() != std::io::ErrorKind::BrokenPipe)
        {
            panic!("could not message the main thread to terminate");
        }
        if thread.join().is_err() {
            log::error!("main thread panicked");
        }
        if rustix::process::test_kill_process(self.pid).is_ok() {
            rustix::process::kill_process(self.pid, Signal::TERM).unwrap();
            rustix::process::waitpid(Some(self.pid), WaitOptions::NOHANG).unwrap();
        }
    }
}

impl Fixture {
    fn new_preset(pre_connect: impl FnOnce(&mut testwl::Server)) -> Self {
        Self::new_with_scaling(false, pre_connect)
    }

    fn new_with_scaling(
        compositor_scaling: bool,
        pre_connect: impl FnOnce(&mut testwl::Server),
    ) -> Self {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            pretty_env_logger::formatted_timed_builder()
                .is_test(true)
                .filter_level(log::LevelFilter::Debug)
                .parse_default_env()
                .init();
            // SAFETY: the first fixture sets it, before anything reads it.
            unsafe { std::env::set_var("XCURSOR_PATH", CURSOR_PATH) };
        });

        let (quit_tx, quit_rx) = UnixStream::pair().unwrap();

        let (a, b) = UnixStream::pair().unwrap();
        let mut testwl = testwl::Server::new(false);
        pre_connect(&mut testwl);
        testwl.connect(a);
        let our_data = TestData::new(b, quit_rx, compositor_scaling);
        let data = our_data.clone();
        let thread = std::thread::spawn(move || xwls::main(data));

        // wait for connection
        let fd = unsafe { BorrowedFd::borrow_raw(testwl.poll_fd().as_raw_fd()) };
        let pollfd = PollFd::from_borrowed_fd(fd, PollFlags::IN);
        let timeout = timespec_from_millis(1000);
        assert!(poll(&mut [pollfd.clone()], Some(&timeout)).unwrap() > 0);
        testwl.dispatch();

        let try_bool_timeout = |b: &AtomicBool| {
            let timeout = Duration::from_secs(1);
            let mut res = b.load(Ordering::Relaxed);
            let start = Instant::now();
            while !res && start.elapsed() < timeout {
                res = b.load(Ordering::Relaxed);
            }

            res
        };
        assert!(
            try_bool_timeout(&our_data.server_created),
            "creating server"
        );
        assert!(
            try_bool_timeout(&our_data.server_connected),
            "connecting to server"
        );

        let mut f = [pollfd.clone()];
        let start = std::time::Instant::now();
        // Give Xwayland time to do its thing

        let mut ready = our_data.display.lock().unwrap().is_some();
        while !ready && start.elapsed() < Duration::from_millis(20000) {
            let timeout = timespec_from_millis(100);
            let n = poll(&mut f, Some(&timeout)).unwrap();
            if n > 0 {
                testwl.dispatch();
            }
            ready = our_data.display.lock().unwrap().is_some();
        }

        assert!(ready, "connecting to xwayland failed");

        let display = our_data.display.lock().unwrap().take().unwrap();
        let pid = our_data.pid.lock().unwrap().take().unwrap();
        Self {
            testwl,
            thread: ManuallyDrop::new(thread),
            pollfd,
            display,
            pid: Pid::from_raw(pid as _).expect("Xwayland PID was invalid?"),
            quit_tx,
        }
    }
    fn new() -> Self {
        Self::new_preset(|_| {})
    }

    #[track_caller]
    fn wait_and_dispatch(&mut self) {
        let mut pollfd = [self.pollfd.clone()];
        self.testwl.dispatch();
        let timeout = timespec_from_millis(50);

        while poll(&mut pollfd, Some(&timeout)).unwrap() > 0 {
            self.testwl.dispatch();
            self.pollfd.clear_revents();
        }
    }

    #[track_caller]
    fn expect_x11<T: PartialEq + std::fmt::Debug>(&mut self, expected: T, read: impl Fn() -> T) {
        let start = Instant::now();
        loop {
            self.testwl.dispatch();
            let actual = read();
            if actual == expected || start.elapsed() >= Duration::from_secs(2) {
                assert_eq!(actual, expected);
                return;
            }
            let timeout = timespec_from_millis(5);
            poll(&mut [self.pollfd.clone()], Some(&timeout)).unwrap();
        }
    }

    #[track_caller]
    fn expect_primary_output(&mut self, conn: &Connection, expected: xcb::randr::Output) {
        self.expect_x11(expected, || {
            conn.get_reply(&xcb::randr::GetOutputPrimary { window: conn.root })
                .output()
        });
    }

    #[track_caller]
    fn expect_focus(&mut self, conn: &Connection, expected: x::Window) {
        self.expect_x11((expected, vec![expected]), || {
            let focus = conn.get_reply(&x::GetInputFocus {}).focus();
            let active = conn.get_reply(&x::GetProperty {
                delete: false,
                window: conn.root,
                property: conn.atoms.net_active_window,
                r#type: x::ATOM_WINDOW,
                long_offset: 0,
                long_length: 1,
            });
            (focus, active.value::<x::Window>().to_vec())
        });
    }

    fn configure_and_verify_new_toplevel(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
        surface: testwl::SurfaceId,
    ) {
        self.configure_and_verify_new_toplevel_with_scale(connection, window, surface, 1.0);
    }

    fn configure_and_verify_new_toplevel_with_scale(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
        surface: testwl::SurfaceId,
        scale: f32,
    ) {
        let unscaled_geo = connection.get_reply(&x::GetGeometry {
            drawable: x::Drawable::Window(window),
        });
        let (u_width, u_height) = (unscaled_geo.width(), unscaled_geo.height());

        let data = self.testwl.get_surface_data(surface).unwrap();
        assert!(
            matches!(data.role, Some(testwl::SurfaceRole::Toplevel(_))),
            "surface role was wrong: {:?}",
            data.role
        );

        self.testwl.configure_toplevel(
            surface,
            u_width as _,
            u_height as _,
            vec![xdg_toplevel::State::Activated],
        );
        self.testwl.focus_toplevel(surface);
        self.wait_and_dispatch();

        let geometry = connection.get_reply(&x::GetGeometry {
            drawable: x::Drawable::Window(window),
        });
        assert_eq!(geometry.x(), 0);
        assert_eq!(geometry.y(), 0);
        assert_eq!(geometry.width(), (u_width as f32 * scale) as _);
        assert_eq!(geometry.height(), (u_height as f32 * scale) as _);
    }

    /// Maps a window and returns the surface that was made for it, once the
    /// surface has a role. That can take longer than one `wait_and_dispatch`.
    #[track_caller]
    fn map_and_get_surface(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
    ) -> testwl::SurfaceId {
        let before = self.testwl.created_surfaces().len();
        connection.map_window(window);
        let start = Instant::now();
        loop {
            self.wait_and_dispatch();
            let created = self.testwl.created_surfaces()[before..].last().copied();
            let has_role = |surface: &testwl::SurfaceId| {
                let data = self.testwl.get_surface_data(*surface);
                data.is_some_and(|data| data.role.is_some())
            };
            if let Some(surface) = created.filter(has_role) {
                return surface;
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "No surface with a role was created for {window:?}"
            );
        }
    }

    #[track_caller]
    fn map_as_toplevel(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
    ) -> testwl::SurfaceId {
        self.map_as_toplevel_with_scale(connection, window, 1.0)
    }

    #[track_caller]
    fn map_as_toplevel_with_scale(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
        scale: f32,
    ) -> testwl::SurfaceId {
        let surface = self.map_and_get_surface(connection, window);
        self.configure_and_verify_new_toplevel_with_scale(connection, window, surface, scale);
        surface
    }

    #[track_caller]
    fn map_as_popup(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
    ) -> testwl::SurfaceId {
        let surface = self.map_and_get_surface(connection, window);
        let data = self.testwl.get_surface_data(surface).unwrap();
        assert!(
            matches!(data.role, Some(testwl::SurfaceRole::Popup(_))),
            "surface role was wrong: {:?}",
            data.role
        );
        self.testwl.configure_popup(surface);
        self.wait_and_dispatch();
        surface
    }

    /// Triggers a Wayland side toplevel Close event and processes the corresponding
    /// X11 side WM_DELETE_WINDOW client message
    fn wm_delete_window(
        &mut self,
        connection: &mut Connection,
        window: x::Window,
        surface: testwl::SurfaceId,
    ) {
        connection.set_property(
            window,
            x::ATOM_ATOM,
            connection.atoms.wm_protocols,
            &[connection.atoms.wm_delete_window],
        );
        self.testwl.close_toplevel(surface);

        let event = connection.await_event();
        let xcb::Event::X(x::Event::ClientMessage(event)) = event else {
            panic!("Expected ClientMessage event, got {event:?}");
        };

        assert_eq!(event.window(), window);
        assert_eq!(event.format(), 32);
        assert_eq!(event.r#type(), connection.atoms.wm_protocols);
        match event.data() {
            x::ClientMessageData::Data32(d) => {
                assert_eq!(d[0], connection.atoms.wm_delete_window.resource_id())
            }
            other => panic!("wrong data type: {other:?}"),
        }
    }

    fn create_output(&mut self, x: i32, y: i32) -> wayland_server::protocol::wl_output::WlOutput {
        self.testwl.new_output();
        self.wait_and_dispatch();
        self.testwl.finalize_output(x, y)
    }

    fn set_fractional_output_scale(&mut self, output: &wl_output::WlOutput, scale: f64) {
        let physical = (1000.0 * scale) as i32;
        output.mode(wl_output::Mode::Current, physical, physical, 60000);
        output.scale(scale.ceil() as i32);
        self.testwl
            .get_xdg_output(output)
            .unwrap()
            .logical_size(1000, 1000);
        output.done();
        self.wait_and_dispatch();
    }
}

xcb::atoms_struct! {
    struct Atoms {
        wm_protocols => b"WM_PROTOCOLS",
        wm_take_focus => b"WM_TAKE_FOCUS",
        net_active_window => b"_NET_ACTIVE_WINDOW",
        net_client_list => b"_NET_CLIENT_LIST",
        net_client_list_stacking => b"_NET_CLIENT_LIST_STACKING",
        wm_delete_window => b"WM_DELETE_WINDOW",
        net_wm_state => b"_NET_WM_STATE",
        fullscreen => b"_NET_WM_STATE_FULLSCREEN",
        maximized_vert => b"_NET_WM_STATE_MAXIMIZED_VERT",
        maximized_horz => b"_NET_WM_STATE_MAXIMIZED_HORZ",
        skip_taskbar => b"_NET_WM_STATE_SKIP_TASKBAR",
        wm_change_state => b"WM_CHANGE_STATE" only_if_exists = false,
        transient_for => b"WM_TRANSIENT_FOR",
        clipboard => b"CLIPBOARD",
        primary => b"PRIMARY",
        targets => b"TARGETS",
        multiple => b"MULTIPLE",
        wm_state => b"WM_STATE",
        wm_check => b"_NET_SUPPORTING_WM_CHECK",
        win_type => b"_NET_WM_WINDOW_TYPE",
        win_type_normal => b"_NET_WM_WINDOW_TYPE_NORMAL",
        win_type_menu => b"_NET_WM_WINDOW_TYPE_MENU",
        win_type_popup_menu => b"_NET_WM_WINDOW_TYPE_POPUP_MENU",
        win_type_dropdown_menu => b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
        win_type_tooltip => b"_NET_WM_WINDOW_TYPE_TOOLTIP",
        win_type_utility => b"_NET_WM_WINDOW_TYPE_UTILITY",
        win_type_dnd => b"_NET_WM_WINDOW_TYPE_DND",
        win_type_combo => b"_NET_WM_WINDOW_TYPE_COMBO",
        motif_wm_hints => b"_MOTIF_WM_HINTS" only_if_exists = false,
        wm_hints => b"WM_HINTS",
        mime1 => b"text/plain" only_if_exists = false,
        mime2 => b"blah/blah" only_if_exists = false,
        incr => b"INCR",
        xsettings => b"_XSETTINGS_S0",
        xsettings_setting => b"_XSETTINGS_SETTINGS",
        resource_manager => b"RESOURCE_MANAGER",
        moveresize => b"_NET_WM_MOVERESIZE",
    }
}

struct Settings {
    serial: u32,
    data: HashMap<String, Setting>,
}
struct Setting {
    value: i32,
    last_change: u32,
}

struct Connection {
    inner: xcb::Connection,
    pollfd: PollFd<'static>,
    atoms: Atoms,
    root: x::Window,
    visual: u32,
    wm_window: x::Window,
}

impl std::ops::Deref for Connection {
    type Target = xcb::Connection;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Connection {
    fn new(display: &str) -> Self {
        let (inner, _) = xcb::Connection::connect_with_extensions(
            Some(display),
            &[xcb::Extension::XFixes, xcb::Extension::RandR],
            &[],
        )
        .unwrap();
        // xfixes init
        let reply = inner
            .wait_for_reply(inner.send_request(&xcb::xfixes::QueryVersion {
                client_major_version: 1,
                client_minor_version: 0,
            }))
            .unwrap();
        assert_eq!(reply.major_version(), 1);

        let fd = unsafe { BorrowedFd::borrow_raw(inner.as_raw_fd()) };
        let pollfd = PollFd::from_borrowed_fd(fd, PollFlags::IN);
        let atoms = Atoms::intern_all(&inner).unwrap();
        let screen = inner.get_setup().roots().next().unwrap();
        let root = screen.root();
        let visual = screen.root_visual();

        let wm_window: x::Window = inner
            .wait_for_reply(inner.send_request(&x::GetProperty {
                delete: false,
                window: root,
                property: atoms.wm_check,
                r#type: x::ATOM_WINDOW,
                long_offset: 0,
                long_length: 1,
            }))
            .expect("Couldn't get WM window")
            .value()[0];

        Self {
            inner,
            pollfd,
            atoms,
            root,
            visual,
            wm_window,
        }
    }

    fn new_window(
        &self,
        parent: x::Window,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        override_redirect: bool,
    ) -> x::Window {
        let wid = self.inner.generate_id();
        let req = x::CreateWindow {
            depth: 0,
            wid,
            parent,
            x,
            y,
            width,
            height,
            border_width: 0,
            class: x::WindowClass::InputOutput,
            visual: self.visual,
            value_list: &[x::Cw::OverrideRedirect(override_redirect)],
        };
        self.inner
            .send_and_check_request(&req)
            .expect("creating window failed");

        wid
    }

    /// Checks events can be sent and received; useful for testing if main thread crashed
    #[track_caller]
    fn is_alive(&self) -> bool {
        let req = &xcb::x::InternAtom {
            only_if_exists: true,
            name: b"WM_HINTS",
        };
        self.wait_for_reply(self.send_request(req))
            .is_ok_and(|res| res.atom() == self.atoms.wm_hints)
    }

    #[track_caller]
    fn map_window(&self, window: x::Window) {
        self.send_and_check_request(&x::MapWindow { window })
            .unwrap();
    }

    #[track_caller]
    fn unmap_window(&self, window: x::Window) {
        self.send_and_check_request(&x::UnmapWindow { window })
            .unwrap();
    }

    #[track_caller]
    fn destroy_window(&self, window: x::Window) {
        self.send_and_check_request(&x::DestroyWindow { window })
            .unwrap();
    }

    #[track_caller]
    fn set_property<P: x::PropEl>(
        &self,
        window: x::Window,
        r#type: x::Atom,
        property: x::Atom,
        data: &[P],
    ) {
        self.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window,
            r#type,
            property,
            data,
        })
        .unwrap();
    }

    #[track_caller]
    #[must_use]
    fn await_event(&mut self) -> xcb::Event {
        if let Some(event) = self.poll_for_event().expect("Failed to poll for event") {
            return event;
        }
        let timeout = timespec_from_millis(100);
        assert!(
            poll(&mut [self.pollfd.clone()], Some(&timeout)).expect("poll failed") > 0,
            "Did not get any X11 events"
        );
        self.pollfd.clear_revents();
        self.poll_for_event()
            .expect("Failed to poll for event after pollfd")
            .unwrap()
    }

    #[track_caller]
    fn await_configure_notify(
        &mut self,
        window: x::Window,
        synthetic: bool,
    ) -> x::ConfigureNotifyEvent {
        let xcb::Event::X(x::Event::ConfigureNotify(event)) = self.await_event() else {
            panic!("Expected ConfigureNotify");
        };
        assert_eq!(event.response_type() & 0x80 != 0, synthetic, "{event:?}");
        assert_eq!(event.window(), window);
        event
    }

    #[track_caller]
    fn get_reply<R: xcb::Request>(
        &self,
        req: &R,
    ) -> <R::Cookie as xcb::CookieWithReplyChecked>::Reply
    where
        R::Cookie: xcb::CookieWithReplyChecked,
    {
        self.wait_for_reply(self.send_request(req)).unwrap()
    }

    /// The contents of a root window property that lists windows.
    #[track_caller]
    fn get_root_windows(&self, property: x::Atom) -> Vec<x::Window> {
        self.get_reply(&x::GetProperty {
            delete: false,
            window: self.root,
            property,
            r#type: x::ATOM_WINDOW,
            long_offset: 0,
            long_length: 10,
        })
        .value()
        .to_vec()
    }

    #[track_caller]
    fn set_selection_owner(&self, window: x::Window, selection: x::Atom) {
        self.send_and_check_request(&x::SetSelectionOwner {
            owner: window,
            selection,
            time: x::CURRENT_TIME,
        })
        .unwrap();
        let owner = self.get_reply(&x::GetSelectionOwner { selection });

        assert_eq!(window, owner.owner(), "Unexpected selection owner");
    }

    #[track_caller]
    fn await_selection_request(&mut self) -> x::SelectionRequestEvent {
        match self.await_event() {
            xcb::Event::X(x::Event::SelectionRequest(r)) => r,
            other => panic!("Didn't get selection request event, instead got {other:?}"),
        }
    }

    #[track_caller]
    fn await_selection_notify(&mut self) -> x::SelectionNotifyEvent {
        match self.await_event() {
            xcb::Event::X(x::Event::SelectionNotify(r)) => r,
            other => panic!("Didn't get selection notify event, instead got {other:?}"),
        }
    }

    #[track_caller]
    fn send_selection_notify(&self, request: &x::SelectionRequestEvent) {
        self.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(request.requestor()),
            event_mask: x::EventMask::empty(),
            event: &x::SelectionNotifyEvent::new(
                request.time(),
                request.requestor(),
                request.selection(),
                request.target(),
                request.property(),
            ),
        })
        .unwrap();
    }

    #[track_caller]
    fn await_property_notify(&mut self) -> x::PropertyNotifyEvent {
        match self.await_event() {
            xcb::Event::X(x::Event::PropertyNotify(r)) => r,
            other => panic!("Didn't get property notify event, instead got {other:?}"),
        }
    }

    #[track_caller]
    fn await_button_press(&mut self) -> x::ButtonPressEvent {
        match self.await_event() {
            xcb::Event::X(x::Event::ButtonPress(e)) => e,
            other => panic!("Didn't get button press event, instead got {other:?}"),
        }
    }

    #[track_caller]
    fn get_property_change_events(&self, window: x::Window) {
        self.send_and_check_request(&x::ChangeWindowAttributes {
            window,
            value_list: &[x::Cw::EventMask(x::EventMask::PROPERTY_CHANGE)],
        })
        .unwrap();
    }

    #[track_caller]
    fn get_button_press_events(&self, window: x::Window) {
        self.send_and_check_request(&x::ChangeWindowAttributes {
            window,
            value_list: &[x::Cw::EventMask(x::EventMask::BUTTON_PRESS)],
        })
        .unwrap();
    }

    #[track_caller]
    fn verify_clipboard_owner(&self, window: x::Window) {
        let owner = self.get_reply(&x::GetSelectionOwner {
            selection: self.atoms.clipboard,
        });
        assert_eq!(owner.owner(), window, "Clipboard owner does not match");
    }

    #[track_caller]
    fn await_selection_owner_change(&mut self) -> xcb::xfixes::SelectionNotifyEvent {
        match self.await_event() {
            xcb::Event::XFixes(xcb::xfixes::Event::SelectionNotify(e)) => e,
            other => panic!("Expected XFixes SelectionNotify, got {other:?}"),
        }
    }

    #[track_caller]
    fn get_selection_owner_change_events(&self, enable: bool, window: x::Window) {
        let event_mask = if enable {
            xcb::xfixes::SelectionEventMask::SET_SELECTION_OWNER
        } else {
            xcb::xfixes::SelectionEventMask::empty()
        };
        self.send_and_check_request(&xcb::xfixes::SelectSelectionInput {
            window,
            selection: self.atoms.clipboard,
            event_mask,
        })
        .unwrap();
    }

    #[track_caller]
    fn get_crtc_change_events(&mut self) {
        self.send_and_check_request(&xcb::randr::SelectInput {
            window: self.root,
            enable: xcb::randr::NotifyMask::CRTC_CHANGE,
        })
        .unwrap();
    }

    #[track_caller]
    fn await_crtc_change_events(&mut self, count: u32) {
        for _ in 1..=count {
            match self.await_event() {
                xcb::Event::RandR(xcb::randr::Event::Notify(e))
                    if matches!(e.u(), xcb::randr::NotifyData::Cc(_)) => {}
                other => panic!("Didn't get output change event, instead got {other:?}"),
            }
        }
        assert!(
            self.poll_for_event()
                .expect("Failed to poll for event")
                .is_none()
        );
    }

    #[track_caller]
    fn send_client_message(&self, request: &x::ClientMessageEvent) {
        self.send_to_wm(request);
    }

    #[track_caller]
    fn send_to_wm(&self, event: &impl xcb::BaseEvent) {
        self.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(self.root),
            event_mask: x::EventMask::SUBSTRUCTURE_NOTIFY | x::EventMask::SUBSTRUCTURE_REDIRECT,
            event,
        })
        .unwrap();
    }

    fn net_wm_state(&self, window: x::Window) -> x::GetPropertyReply {
        self.get_reply(&x::GetProperty {
            delete: false,
            window,
            property: self.atoms.net_wm_state,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 4096,
        })
    }

    fn get_xsettings(&self) -> Settings {
        let owner = self
            .get_reply(&x::GetSelectionOwner {
                selection: self.atoms.xsettings,
            })
            .owner();

        let reply = self.get_reply(&x::GetProperty {
            delete: false,
            window: owner,
            property: self.atoms.xsettings_setting,
            r#type: self.atoms.xsettings_setting,
            long_offset: 0,
            long_length: 60,
        });
        assert_eq!(reply.r#type(), self.atoms.xsettings_setting);

        let data = reply.value::<u8>();

        let byte_order = data[0];
        assert_eq!(byte_order, 0);
        let serial = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let num_settings = u32::from_le_bytes(data[8..12].try_into().unwrap());

        let mut current_idx = 12;
        let mut settings = HashMap::new();
        for _ in 0..num_settings {
            assert_eq!(&data[current_idx..current_idx + 2], &[0, 0]);
            let name_len =
                u16::from_le_bytes(data[current_idx + 2..current_idx + 4].try_into().unwrap());

            let padding_start = current_idx + 4 + name_len as usize;
            let name = String::from_utf8(data[current_idx + 4..padding_start].to_vec()).unwrap();
            let num_padding_bytes = (4 - (name_len as usize % 4)) % 4;
            let data_start = padding_start + num_padding_bytes;
            let last_change =
                u32::from_le_bytes(data[data_start..data_start + 4].try_into().unwrap());
            let value =
                i32::from_le_bytes(data[data_start + 4..data_start + 8].try_into().unwrap());

            settings.insert(name, Setting { value, last_change });
            current_idx = data_start + 8;
        }

        Settings {
            serial,
            data: settings,
        }
    }

    fn get_resource_manager(&self) -> Vec<u8> {
        self.get_reply(&x::GetProperty {
            delete: false,
            window: self.root,
            property: self.atoms.resource_manager,
            r#type: x::ATOM_STRING,
            long_offset: 0,
            long_length: u32::MAX,
        })
        .value()
        .to_vec()
    }
}

#[test]
fn dispatch_already_queued_request() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    connection.set_property(window, x::ATOM_STRING, x::ATOM_WM_NAME, b"queued");
    let timeout = timespec_from_millis(1000);
    assert!(poll(&mut [f.pollfd.clone()], Some(&timeout)).unwrap() > 0);
    f.wait_and_dispatch();
    assert_eq!(
        f.testwl
            .get_surface_data(surface)
            .unwrap()
            .toplevel()
            .title
            .as_deref(),
        Some("queued")
    );
}

#[test]
fn toplevel_flow() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);

    // Pre-map properties
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        c"window".to_bytes(),
    );
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_CLASS,
        &[
            c"instance".to_bytes_with_nul(),
            c"class".to_bytes_with_nul(),
        ]
        .concat(),
    );

    let flags = (WmSizeHintsFlags::ProgramMaxSize | WmSizeHintsFlags::ProgramMinSize).bits();
    connection.set_property(
        window,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[flags, 0, 0, 0, 0, 50, 100, 300, 400],
    );
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        c"window".to_bytes(),
    );
    connection.map_window(window);
    f.wait_and_dispatch();

    let reply = connection.get_reply(&x::GetProperty {
        delete: false,
        window,
        property: connection.atoms.wm_state,
        r#type: connection.atoms.wm_state,
        long_offset: 0,
        long_length: 1,
    });
    assert_eq!(reply.value::<u32>(), &[WmState::Normal as u32]);

    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);

    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(data.toplevel().title, Some("window".into()));
    assert_eq!(data.toplevel().app_id, Some("class".into()));
    assert_eq!(
        data.toplevel().min_size,
        Some(testwl::Vec2 { x: 50, y: 100 })
    );
    assert_eq!(
        data.toplevel().max_size,
        Some(testwl::Vec2 { x: 300, y: 400 })
    );

    // Post map properties
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        c"bindow".to_bytes(),
    );
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_CLASS,
        c"boink".to_bytes(),
    );
    connection.set_property(
        window,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[flags, 1, 2, 3, 4, 25, 50, 150, 200],
    );
    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    let toplevel = data.toplevel().toplevel.clone();
    assert_eq!(data.toplevel().title, Some("bindow".into()));
    assert_eq!(data.toplevel().app_id, Some("boink".into()));
    assert_eq!(
        data.toplevel().min_size,
        Some(testwl::Vec2 { x: 25, y: 50 })
    );
    assert_eq!(
        data.toplevel().max_size,
        Some(testwl::Vec2 { x: 150, y: 200 })
    );

    connection.unmap_window(window);
    f.wait_and_dispatch();

    let reply = connection.get_reply(&x::GetProperty {
        delete: false,
        window,
        property: connection.atoms.wm_state,
        r#type: connection.atoms.wm_state,
        long_offset: 0,
        long_length: 1,
    });
    assert_eq!(reply.value::<u32>(), &[WmState::Withdrawn as u32]);

    connection.map_window(window);
    f.wait_and_dispatch();
    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);

    f.wm_delete_window(&mut connection, window, surface);

    // Simulate killing client
    drop(connection);
    f.wait_and_dispatch();

    assert!(!toplevel.is_alive());
}

#[test]
fn root_unmap_notify_does_not_disable_new_windows() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let existing_window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, existing_window);

    connection
        .send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(connection.root),
            event_mask: x::EventMask::SUBSTRUCTURE_REDIRECT,
            event: &x::UnmapNotifyEvent::new(connection.root, connection.root, false),
        })
        .unwrap();

    // Send an event which triggers the event loop
    connection.unmap_window(existing_window);
    f.wait_and_dispatch();

    let reply = connection.get_reply(&x::GetWindowAttributes {
        window: connection.root,
    });
    assert!(
        reply
            .all_event_masks()
            .contains(x::EventMask::SUBSTRUCTURE_NOTIFY)
    );
    // Assert the mapping of windows continues to work
    let new_window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, new_window);
}

#[test]
fn reparent() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let parent = connection.new_window(connection.root, 0, 0, 1, 1, false);
    let child = connection.new_window(parent, 0, 0, 20, 20, false);

    connection
        .send_and_check_request(&x::ReparentWindow {
            window: child,
            parent: connection.root,
            x: 0,
            y: 0,
        })
        .unwrap();

    connection.map_window(child);
    f.wait_and_dispatch();
    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, child, surface);
}

#[test]
fn window_properties_after_reparent() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let child = connection.new_window(connection.root, 0, 0, 1, 1, true);
    connection.map_window(child);
    f.wait_and_dispatch();
    let child_surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, child, child_surface);

    let other = connection.new_window(connection.root, 0, 0, 100, 100, false);
    connection.map_window(other);
    f.wait_and_dispatch();
    let other_surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, other, other_surface);

    connection.send_request(&x::UnmapWindow { window: child });
    let parent = connection.new_window(connection.root, 0, 0, 20, 20, false);

    connection.send_request(&x::ReparentWindow {
        window: child,
        parent,
        x: 0,
        y: 0,
    });

    // The server should get the notifications for these properties and shouldn't crash
    connection.set_property(
        child,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[16u32, 0, 0, 0, 0, 200, 400],
    );
    connection.set_property(child, x::ATOM_STRING, x::ATOM_WM_NAME, b"title\0");
    connection.set_property(child, x::ATOM_STRING, x::ATOM_WM_CLASS, c"class".to_bytes());

    f.wait_and_dispatch();
}

#[test]
fn configure_request_notifications() {
    use x::ConfigWindow::{Height, StackMode, Width, X, Y};

    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let toplevel = connection.new_window(connection.root, 0, 0, 100, 100, false);
    f.map_as_toplevel(&mut connection, toplevel);

    // A managed popup can move in response to ConfigureRequest.
    let popup = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.set_property(
        popup,
        x::ATOM_ATOM,
        connection.atoms.win_type,
        &[connection.atoms.win_type_popup_menu],
    );
    f.map_as_popup(&mut connection, popup);

    for window in [toplevel, popup] {
        connection
            .send_and_check_request(&x::ChangeWindowAttributes {
                window,
                value_list: &[x::Cw::EventMask(x::EventMask::STRUCTURE_NOTIFY)],
            })
            .unwrap();
    }

    // The expected events are given as whether each one is synthetic.
    let mut check = |window, request: &[x::ConfigWindow], events: &[bool], geometry| {
        connection
            .send_and_check_request(&x::ConfigureWindow {
                window,
                value_list: request,
            })
            .unwrap();
        for &synthetic in events {
            let e = connection.await_configure_notify(window, synthetic);
            assert_eq!((e.x(), e.y(), e.width(), e.height()), geometry);
        }
    };

    // Nothing changes: only a synthetic event.
    let size = [Width(100), Height(100)];
    check(toplevel, &size, &[true], (0, 0, 100, 100));
    check(toplevel, &[X(50)], &[true], (0, 0, 100, 100));
    let restack = [StackMode(x::StackMode::Above)];
    check(toplevel, &restack, &[true], (0, 0, 100, 100));

    // Resized: only a real event. Another one would fail the next check.
    check(toplevel, &[Width(120)], &[false], (0, 0, 120, 100));
    let size = [Y(10), Height(30)];
    check(popup, &size, &[false], (0, 10, 20, 30));

    // Moved: a real event, then a synthetic one.
    let position = [X(15), Height(30)];
    check(popup, &position, &[false, true], (15, 10, 20, 30));
    check(toplevel, &[X(50)], &[true], (0, 0, 120, 100));
}

#[test]
fn redirected_resize_reports_unchanged_geometry() {
    let f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 30, false);
    connection
        .send_and_check_request(&x::ChangeWindowAttributes {
            window,
            value_list: &[x::Cw::EventMask(
                x::EventMask::STRUCTURE_NOTIFY | x::EventMask::RESIZE_REDIRECT,
            )],
        })
        .unwrap();

    // Xwayland redirects satellite's resize back to us, leaving the size unchanged.
    connection
        .send_and_check_request(&x::ConfigureWindow {
            window,
            value_list: &[x::ConfigWindow::Width(40)],
        })
        .unwrap();
    let xcb::Event::X(x::Event::ResizeRequest(request)) = connection.await_event() else {
        panic!("Expected ResizeRequest");
    };
    assert_eq!(request.width(), 40);
    let event = connection.await_configure_notify(window, true);
    assert_eq!((event.width(), event.height()), (20, 30));
}

#[test]
fn synthetic_configure_notify_uses_requested_border_width() {
    use x::ConfigWindow::{BorderWidth, Width};

    let f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.generate_id();
    connection
        .send_and_check_request(&x::CreateWindow {
            wid: window,
            parent: connection.root,
            depth: 0,
            x: 1,
            y: 7,
            width: 20,
            height: 30,
            border_width: 2,
            class: x::WindowClass::InputOutput,
            visual: connection.visual,
            value_list: &[x::Cw::EventMask(x::EventMask::STRUCTURE_NOTIFY)],
        })
        .unwrap();

    // A request sent by the client itself only counts for the fields in its mask.
    connection.send_to_wm(&x::ConfigureRequestEvent::new(
        x::StackMode::Above,
        connection.root,
        window,
        x::WINDOW_NONE,
        0,
        0,
        0,
        0,
        0,
        x::ConfigWindowMask::STACK_MODE,
    ));
    let event = connection.await_configure_notify(window, true);
    assert_eq!((event.x(), event.y(), event.border_width()), (1, 7, 2));

    // The inner origin stays at (3, 9) even when the requested border changes.
    for (change, expected) in [
        (Width(20), (1, 7, 2)),
        (BorderWidth(4), (-1, 5, 4)),
        (Width(20), (-1, 5, 4)),
        (BorderWidth(0), (3, 9, 0)),
        (Width(20), (3, 9, 0)),
    ] {
        connection
            .send_and_check_request(&x::ConfigureWindow {
                window,
                value_list: &[change],
            })
            .unwrap();
        let event = connection.await_configure_notify(window, true);
        assert!(!event.override_redirect());
        assert_eq!((event.x(), event.y(), event.border_width()), expected);
        assert_eq!((event.width(), event.height()), (20, 30));
    }
}

#[test]
fn synthetic_configure_request_preserves_override_redirect() {
    let f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let request = x::ConfigureRequestEvent::new(
        x::StackMode::Above,
        connection.root,
        window,
        x::WINDOW_NONE,
        0,
        0,
        20,
        20,
        0,
        x::ConfigWindowMask::STACK_MODE,
    );

    for override_redirect in [true, false] {
        connection
            .send_and_check_request(&x::ChangeWindowAttributes {
                window,
                value_list: &[
                    x::Cw::OverrideRedirect(override_redirect),
                    x::Cw::EventMask(x::EventMask::STRUCTURE_NOTIFY),
                ],
            })
            .unwrap();
        connection.send_to_wm(&request);
        let event = connection.await_configure_notify(window, true);
        assert_eq!(event.override_redirect(), override_redirect);
    }
}

#[test]
fn input_focus() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let win1 = conn.new_window(conn.root, 0, 0, 20, 20, false);
    let surface1 = f.map_as_toplevel(&mut conn, win1);
    f.expect_focus(&conn, win1);
    let win2 = conn.new_window(conn.root, 0, 0, 20, 20, false);
    let surface2 = f.map_as_toplevel(&mut conn, win2);
    f.expect_focus(&conn, win2);

    // Some fullscreen clients minimize themselves when they lose focus.
    let wm_state = conn.atoms.wm_state;
    conn.set_property(win1, wm_state, wm_state, &[WmState::Iconic as u32, 0]);
    f.testwl.focus_toplevel(surface1);
    f.expect_focus(&conn, win1);
    f.expect_x11(Some(WmState::Normal), || {
        conn.get_reply(&x::GetProperty {
            delete: false,
            window: win1,
            property: wm_state,
            r#type: wm_state,
            long_offset: 0,
            long_length: 1,
        })
        .value::<u32>()
        .first()
        .and_then(|state| WmState::try_from(*state).ok())
    });

    f.testwl.unfocus_toplevel();
    f.expect_focus(&conn, x::WINDOW_NONE);
    f.testwl.focus_toplevel(surface2);
    f.expect_focus(&conn, win2);
    conn.destroy_window(win2);
    f.expect_focus(&conn, x::WINDOW_NONE);
    f.wm_delete_window(&mut conn, win1, surface1);
}

#[test]
fn client_list() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let client_list =
        |connection: &Connection| connection.get_root_windows(connection.atoms.net_client_list);
    assert!(client_list(&connection).is_empty());

    // In mapping order, not creation order.
    let second = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let first = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, first);
    f.map_as_toplevel(&mut connection, second);
    assert_eq!(client_list(&connection), [first, second]);

    // Neither override-redirect windows nor children of other windows.
    let menu = connection.new_window(connection.root, 0, 0, 20, 20, true);
    let child = connection.new_window(first, 0, 0, 10, 10, false);
    connection.map_window(menu);
    connection.map_window(child);
    f.wait_and_dispatch();
    assert_eq!(client_list(&connection), [first, second]);

    connection
        .send_and_check_request(&x::ReparentWindow {
            window: second,
            parent: first,
            x: 0,
            y: 0,
        })
        .unwrap();
    f.expect_x11(vec![first], || client_list(&connection));

    connection.destroy_window(first);
    f.expect_x11(vec![], || client_list(&connection));
}

#[test]
fn client_list_stacking() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let stacking = |connection: &Connection| {
        connection.get_root_windows(connection.atoms.net_client_list_stacking)
    };
    assert!(stacking(&connection).is_empty());

    let a = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface_a = f.map_as_toplevel(&mut connection, a);
    let b = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface_b = f.map_as_toplevel(&mut connection, b);

    // The window under the pointer is raised, so it has to be last.
    for (surface, order) in [
        (surface_a, [b, a]),
        (surface_b, [a, b]),
        (surface_a, [b, a]),
    ] {
        f.testwl.move_pointer_to(surface, 5.0, 5.0);
        f.expect_x11(order.to_vec(), || stacking(&connection));
    }

    connection.destroy_window(a);
    f.expect_x11(vec![b], || stacking(&connection));
}

#[test]
fn activation_x11_to_x11() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window1 = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface1 = f.map_as_toplevel(&mut connection, window1);
    let window2 = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface2 = f.map_as_toplevel(&mut connection, window2);

    f.testwl.focus_toplevel(surface2);
    f.expect_focus(&connection, window2);
    connection.send_client_message(&x::ClientMessageEvent::new(
        window1,
        connection.atoms.net_active_window,
        x::ClientMessageData::Data32([2, x::CURRENT_TIME, 0, 0, 0]),
    ));
    f.wait_and_dispatch();

    assert_eq!(f.testwl.get_focused(), Some(surface1));
}

#[test]
fn keyboard_focus_tracks_wm_protocols_changes() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 80, 60, false);
    conn.set_property(
        window,
        x::ATOM_ATOM,
        conn.atoms.wm_protocols,
        &[conn.atoms.wm_take_focus],
    );
    let id = f.map_as_toplevel(&mut conn, window);
    let check_take_focus = |conn: &mut Connection| {
        let xcb::Event::X(x::Event::ClientMessage(event)) = conn.await_event() else {
            panic!("expected WM_TAKE_FOCUS");
        };
        assert_eq!(event.window(), window);
        assert_eq!(event.r#type(), conn.atoms.wm_protocols);
        assert!(
            matches!(event.data(), x::ClientMessageData::Data32(data) if data[0] == conn.atoms.wm_take_focus.resource_id())
        );
    };
    check_take_focus(&mut conn);
    conn.send_and_check_request(&x::DeleteProperty {
        window,
        property: conn.atoms.wm_protocols,
    })
    .unwrap();
    f.wait_and_dispatch();
    f.testwl.focus_toplevel(id);
    f.wait_and_dispatch();
    assert!(conn.poll_for_event().unwrap().is_none());
    conn.set_property(
        window,
        x::ATOM_ATOM,
        conn.atoms.wm_protocols,
        &[conn.atoms.wm_take_focus],
    );
    f.wait_and_dispatch();
    f.testwl.focus_toplevel(id);
    check_take_focus(&mut conn);
}

#[test]
fn managed_menu_keeps_focus_on_its_parent() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let parent = conn.new_window(conn.root, 0, 0, 80, 60, false);
    f.map_as_toplevel(&mut conn, parent);
    let menu = conn.new_window(conn.root, 0, 0, 20, 20, false);
    conn.set_property(
        menu,
        x::ATOM_ATOM,
        conn.atoms.win_type,
        &[conn.atoms.win_type_popup_menu],
    );
    conn.set_property(menu, x::ATOM_WM_HINTS, x::ATOM_WM_HINTS, &[1u32, 1]);
    f.map_as_popup(&mut conn, menu);
    assert_eq!(conn.get_reply(&x::GetInputFocus {}).focus(), parent);
}

#[test]
fn malformed_window_properties_do_not_interrupt_mapping() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 80, 60, false);
    conn.set_property(
        window,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[0x30u32],
    );
    conn.set_property(window, x::ATOM_WM_HINTS, x::ATOM_WM_HINTS, &[0x41u32]);
    conn.set_property(
        window,
        conn.atoms.motif_wm_hints,
        conn.atoms.motif_wm_hints,
        &[0x03u32],
    );
    conn.set_property(window, x::ATOM_ATOM, conn.atoms.win_type, b"wrong format");
    let id = f.map_as_toplevel(&mut conn, window);
    conn.set_property(window, x::ATOM_STRING, x::ATOM_WM_NAME, &[123u32]);
    conn.set_property(window, x::ATOM_WM_HINTS, x::ATOM_WM_HINTS, b"wrong format");
    f.wait_and_dispatch();
    conn.set_property(window, x::ATOM_STRING, x::ATOM_WM_NAME, b"valid");
    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(id).unwrap().toplevel();
    assert_eq!(data.title.as_deref(), Some("valid"));
    assert_eq!((data.min_size, data.max_size), (None, None));
}

#[test]
fn unmap_tolerates_an_empty_active_window() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 80, 60, false);
    f.map_as_toplevel(&mut conn, window);
    conn.set_property::<x::Window>(conn.root, x::ATOM_WINDOW, conn.atoms.net_active_window, &[]);
    conn.unmap_window(window);
    f.wait_and_dispatch();
    let next = conn.new_window(conn.root, 0, 0, 80, 60, false);
    f.map_as_toplevel(&mut conn, next);
    assert_eq!(conn.get_reply(&x::GetInputFocus {}).focus(), next);
}

#[test]
fn override_redirect_unmap_releases_property_events() {
    let mut f = Fixture::new();
    let conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 80, 60, true);
    conn.map_window(window);
    f.wait_and_dispatch();
    let mapped = conn.get_reply(&x::GetWindowAttributes { window });
    assert!(
        mapped
            .all_event_masks()
            .contains(x::EventMask::PROPERTY_CHANGE)
    );
    conn.unmap_window(window);
    f.wait_and_dispatch();
    let attrs = conn.get_reply(&x::GetWindowAttributes { window });
    assert!(
        !attrs
            .all_event_masks()
            .contains(x::EventMask::PROPERTY_CHANGE)
    );
    let state = conn.get_reply(&x::GetProperty {
        delete: false,
        window,
        property: conn.atoms.wm_state,
        r#type: x::ATOM_ANY,
        long_offset: 0,
        long_length: 2,
    });
    assert_eq!(state.r#type(), x::ATOM_NONE);
}

#[test]
fn net_wm_state_preserves_unrelated_atoms_and_applies_paired_toggles_once() {
    let mut f = Fixture::new();
    let conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 80, 60, false);
    let a = &conn.atoms;
    conn.set_property(
        window,
        x::ATOM_ATOM,
        a.net_wm_state,
        &[
            a.skip_taskbar,
            a.maximized_vert,
            a.maximized_horz,
            a.fullscreen,
        ],
    );
    conn.map_window(window);
    f.wait_and_dispatch();
    let id = f.testwl.last_created_surface_id().unwrap();
    let states = &f.testwl.get_surface_data(id).unwrap().toplevel().states;
    assert!(states.contains(&xdg_toplevel::State::Fullscreen));
    assert!(states.contains(&xdg_toplevel::State::Maximized));

    let change = |action, first: x::Atom, second: x::Atom| {
        conn.send_client_message(&x::ClientMessageEvent::new(
            window,
            a.net_wm_state,
            x::ClientMessageData::Data32([action, first.resource_id(), second.resource_id(), 1, 0]),
        ));
    };
    change(0, a.fullscreen, x::ATOM_NONE);
    f.wait_and_dispatch();
    assert_eq!(
        conn.net_wm_state(window).value::<x::Atom>(),
        &[a.skip_taskbar, a.maximized_vert, a.maximized_horz]
    );
    change(2, a.maximized_horz, a.maximized_vert);
    f.wait_and_dispatch();
    assert_eq!(
        conn.net_wm_state(window).value::<x::Atom>(),
        &[a.skip_taskbar]
    );
    // xdg-shell has one maximization state for both axes.
    change(1, a.maximized_horz, x::ATOM_NONE);
    f.wait_and_dispatch();
    assert_eq!(
        conn.net_wm_state(window).value::<x::Atom>(),
        &[a.skip_taskbar, a.maximized_vert, a.maximized_horz]
    );
}

#[test]
fn net_wm_state_keeps_malformed_properties_intact() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 80, 60, false);
    conn.set_property(
        window,
        x::ATOM_ATOM,
        conn.atoms.net_wm_state,
        b"wrong format",
    );
    let id = f.map_as_toplevel(&mut conn, window);
    for (ty, state) in [
        (x::ATOM_ATOM, xdg_toplevel::State::Maximized),
        (x::ATOM_STRING, xdg_toplevel::State::Fullscreen),
    ] {
        conn.set_property(window, ty, conn.atoms.net_wm_state, b"wrong format");
        f.testwl.configure_toplevel(id, 120, 90, vec![state]);
        f.wait_and_dispatch();
        let reply = conn.net_wm_state(window);
        assert_eq!(reply.r#type(), ty);
        assert_eq!(reply.value::<u8>(), b"wrong format");
    }
}

#[test]
fn net_wm_state_never_replaces_a_partial_read() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 80, 60, false);
    let id = f.map_as_toplevel(&mut conn, window);
    let mut states = vec![conn.atoms.skip_taskbar; 1024];
    states.push(conn.atoms.fullscreen);
    conn.set_property(window, x::ATOM_ATOM, conn.atoms.net_wm_state, &states);
    f.testwl
        .configure_toplevel(id, 120, 90, vec![xdg_toplevel::State::Maximized]);
    f.wait_and_dispatch();
    let reply = conn.net_wm_state(window);
    assert_eq!(
        reply.value::<x::Atom>().last(),
        Some(&conn.atoms.fullscreen)
    );
    assert_eq!(reply.value::<x::Atom>(), states);
}

#[test]
fn quick_delete() {
    let mut f = Fixture::new();
    let connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.map_window(window);
    f.wait_and_dispatch();
    let surf = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created");
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        c"bindow".to_bytes(),
    );
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_CLASS,
        &[c"f".to_bytes_with_nul(), c"ssalc".to_bytes_with_nul()].concat(),
    );
    let flags = (WmSizeHintsFlags::ProgramMaxSize | WmSizeHintsFlags::ProgramMinSize).bits();
    connection.set_property(
        window,
        x::ATOM_WM_SIZE_HINTS,
        x::ATOM_WM_NORMAL_HINTS,
        &[flags, 1, 2, 3, 4, 25, 50, 150, 200],
    );
    connection
        .send_and_check_request(&x::ConfigureWindow {
            window,
            value_list: &[x::ConfigWindow::X(10), x::ConfigWindow::Y(40)],
        })
        .unwrap();
    f.testwl
        .configure_toplevel(surf, 100, 100, vec![xdg_toplevel::State::Activated]);
    connection.destroy_window(window);
    f.wait_and_dispatch();

    assert_eq!(f.testwl.get_surface_data(surf), None);
}

#[test]
fn copy_from_x11() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, window);

    connection.set_selection_owner(window, connection.atoms.primary);
    connection.set_selection_owner(window, connection.atoms.clipboard);

    for _ in [connection.atoms.primary, connection.atoms.clipboard] {
        let request = connection.await_selection_request();
        assert_eq!(request.target(), connection.atoms.targets);
        connection.set_property(
            request.requestor(),
            x::ATOM_ATOM,
            request.property(),
            &[connection.atoms.mime1, connection.atoms.mime2],
        );
        connection.send_selection_notify(&request);
    }
    f.wait_and_dispatch();

    struct MimeData {
        mime: x::Atom,
        data: testwl::PasteData,
    }
    let mimes_truth = [
        MimeData {
            mime: connection.atoms.mime1,
            data: testwl::PasteData {
                mime_type: "text/plain".to_string(),
                data: b"hello world".to_vec(),
            },
        },
        MimeData {
            mime: connection.atoms.mime2,
            data: testwl::PasteData {
                mime_type: "blah/blah".to_string(),
                data: vec![1, 2, 3, 4],
            },
        },
    ];

    // When requesting both primary and clipboard simultaneously, the first to be requested erases
    // its TARGETS (which is the correct behavior of a GetProperty request), but the second still
    // tried to use this data and would come up empty.
    let primary_mimes = f.testwl.source_mimes(Primary);
    let clipboard_mimes = f.testwl.source_mimes(Clipboard);
    assert_eq!(
        primary_mimes.len(),
        mimes_truth.len(),
        "Wrong number of advertised primary mimes: {primary_mimes:?}"
    );
    assert_eq!(
        clipboard_mimes.len(),
        mimes_truth.len(),
        "Wrong number of advertised clipboard mimes: {clipboard_mimes:?}"
    );
    for MimeData { data, .. } in &mimes_truth {
        assert!(
            primary_mimes.contains(&data.mime_type),
            "Missing mime type {}",
            data.mime_type
        );
        assert!(
            clipboard_mimes.contains(&data.mime_type),
            "Missing mime type {}",
            data.mime_type
        );
    }

    // Type annotations hint the compiler to use HRTBs (needed since this closure is reused).
    // See: https://users.rust-lang.org/t/implementation-of-fnonce-is-not-general-enough/68294/3
    let mut send_data_for_mime = |mime: &str, _: &mut testwl::Server| {
        let request = connection.await_selection_request();
        let data = mimes_truth
            .iter()
            .find(|data| data.data.mime_type == mime)
            .unwrap_or_else(|| panic!("Asked for unknown mime: {mime}"));
        connection.set_property(
            request.requestor(),
            data.mime,
            request.property(),
            &data.data.data,
        );
        connection.send_selection_notify(&request);
        true
    };

    let clipboard_data = f.testwl.paste_data(Clipboard, &mut send_data_for_mime);
    let primary_data = f.testwl.paste_data(Primary, &mut send_data_for_mime);

    for data in [primary_data, clipboard_data] {
        let mut found_mimes = Vec::new();
        for testwl::PasteData { mime_type, data } in data {
            match &mime_type {
                x if x == "text/plain" => {
                    assert_eq!(&data, b"hello world");
                }
                x if x == "blah/blah" => {
                    assert_eq!(&data, &[1, 2, 3, 4]);
                }
                other => panic!("unexpected mime type: {other} ({data:?})"),
            }
            found_mimes.push(mime_type);
        }

        assert!(
            found_mimes.contains(&"text/plain".to_string()),
            "Didn't get mime data for text/plain"
        );
        assert!(
            found_mimes.contains(&"blah/blah".to_string()),
            "Didn't get mime data for blah/blah"
        );
    }
}

#[test]
fn clear_bridged_selection() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, window);

    let contents = vec![testwl::PasteData {
        mime_type: "text/plain".into(),
        data: b"hello".to_vec(),
    }];
    let clipboard = connection.atoms.clipboard;
    let primary = connection.atoms.primary;
    let owner = connection.wm_window;
    let wait_for_owner = |f: &mut Fixture, selection, expected| {
        f.expect_x11(expected, || {
            connection
                .get_reply(&x::GetSelectionOwner { selection })
                .owner()
        });
    };

    f.testwl
        .set_control_offer(Clipboard, Some(contents.clone()));
    f.testwl.set_control_offer(Primary, Some(contents.clone()));
    wait_for_owner(&mut f, clipboard, owner);
    wait_for_owner(&mut f, primary, owner);
    f.testwl.set_control_offer(Clipboard, None);
    wait_for_owner(&mut f, clipboard, x::WINDOW_NONE);
    wait_for_owner(&mut f, primary, owner);

    f.testwl.set_control_offer(Clipboard, Some(contents));
    wait_for_owner(&mut f, clipboard, owner);
    // Queue a clear while the bridge cannot touch X, then give CLIPBOARD to an
    // X client. Clearing PRIMARY afterwards confirms the bridge processed the
    // preceding clipboard notification before we check who still owns it.
    connection
        .send_and_check_request(&x::GrabServer {})
        .unwrap();
    f.testwl.set_control_offer(Clipboard, None);
    connection.set_selection_owner(window, clipboard);
    connection
        .send_and_check_request(&x::UngrabServer {})
        .unwrap();
    f.testwl.set_control_offer(Primary, None);
    wait_for_owner(&mut f, primary, x::WINDOW_NONE);
    connection.verify_clipboard_owner(window);
}

#[test]
fn copy_from_wayland() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);
    f.map_as_toplevel(&mut connection, window);
    let offer = vec![
        testwl::PasteData {
            mime_type: "text/plain;charset=utf-8".into(),
            data: b"boingloings".to_vec(),
        },
        testwl::PasteData {
            mime_type: "UTF8_STRING".into(),
            data: b"native X target".to_vec(),
        },
        testwl::PasteData {
            mime_type: "yah/hah".into(),
            data: vec![1, 2, 3, 2, 1],
        },
    ];

    f.testwl.create_offer(Clipboard, offer.clone());
    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let dest1_atom = connection
        .get_reply(&x::InternAtom {
            name: b"dest1",
            only_if_exists: false,
        })
        .atom();

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: connection.atoms.targets,
            property: dest1_atom,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    let request = connection.await_selection_notify();
    assert_eq!(request.requestor(), window);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), connection.atoms.targets);
    assert_eq!(request.property(), dest1_atom);

    let reply = connection.get_reply(&x::GetProperty {
        delete: true,
        window,
        property: dest1_atom,
        r#type: x::ATOM_ATOM,
        long_offset: 0,
        long_length: 10,
    });
    let targets: &[x::Atom] = reply.value();
    assert_eq!(targets.len(), offer.len() + 1);
    assert!(targets.contains(&connection.atoms.targets));

    for testwl::PasteData { mime_type, data } in offer {
        let atom = connection
            .get_reply(&x::InternAtom {
                only_if_exists: true,
                name: mime_type.as_bytes(),
            })
            .atom();
        assert_ne!(atom, x::ATOM_NONE);
        assert!(targets.contains(&atom));

        connection
            .send_and_check_request(&x::ConvertSelection {
                requestor: window,
                selection: connection.atoms.clipboard,
                target: atom,
                property: dest1_atom,
                time: x::CURRENT_TIME,
            })
            .unwrap();

        f.wait_and_dispatch();
        let request = connection.await_selection_notify();
        assert_eq!(request.requestor(), window);
        assert_eq!(request.selection(), connection.atoms.clipboard);
        assert_eq!(request.target(), atom);
        assert_eq!(request.property(), dest1_atom);

        let val: Vec<u8> = connection
            .get_reply(&x::GetProperty {
                delete: true,
                window,
                property: dest1_atom,
                r#type: x::ATOM_ANY,
                long_offset: 0,
                long_length: 10,
            })
            .value()
            .to_vec();

        assert_eq!(val, data);
    }
}

#[test]
fn incr_copy_from_wayland() {
    check_incr_owner_change(false, false);
}
#[test]
fn selection_clear_while_reading_wayland_offer() {
    check_incr_owner_change(true, false);
}
#[test]
fn selection_clear_during_incr() {
    check_incr_owner_change(false, true);
}
fn check_incr_owner_change(before_read: bool, after_notify: bool) {
    const BYTES: usize = 3000;
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);
    f.map_as_toplevel(&mut connection, window);
    let mut offer = vec![testwl::PasteData {
        mime_type: "text/plain".into(),
        data: std::iter::successors(Some(0u8), |n| Some(n.wrapping_add(1)))
            .take(BYTES)
            .collect(),
    }];

    f.testwl.create_offer(Clipboard, offer.clone());
    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let dest1_atom = connection
        .get_reply(&x::InternAtom {
            name: b"dest1",
            only_if_exists: false,
        })
        .atom();

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: connection.atoms.targets,
            property: dest1_atom,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    let request = connection.await_selection_notify();
    assert_eq!(request.requestor(), window);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), connection.atoms.targets);
    assert_eq!(request.property(), dest1_atom);

    let reply = connection.get_reply(&x::GetProperty {
        delete: true,
        window,
        property: dest1_atom,
        r#type: x::ATOM_ATOM,
        long_offset: 0,
        long_length: 10,
    });
    let targets: &[x::Atom] = reply.value();
    assert_eq!(targets.len(), 2);
    assert!(targets.contains(&connection.atoms.targets));

    let offer_data = offer.pop().unwrap();
    let (mime_type, data) = (offer_data.mime_type, offer_data.data);
    let atom = connection
        .get_reply(&x::InternAtom {
            only_if_exists: true,
            name: mime_type.as_bytes(),
        })
        .atom();
    assert_ne!(atom, x::ATOM_NONE);
    assert!(targets.contains(&atom));

    let delayed = before_read.then(|| f.testwl.hold_next_offer_pipe());
    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: atom,
            property: dest1_atom,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    let change_owner = |connection: &mut Connection| {
        connection.set_selection_owner(window, connection.atoms.clipboard);
        let request = connection.await_selection_request();
        assert_eq!(request.target(), connection.atoms.targets);
    };
    if let Some(delayed) = delayed {
        f.wait_and_dispatch();
        let pipe = delayed.try_recv().unwrap();
        change_owner(&mut connection);
        std::io::PipeWriter::from(pipe).write_all(&data).unwrap();
    }
    f.wait_and_dispatch();
    let request = connection.await_selection_notify();
    assert_eq!(request.requestor(), window);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), atom);
    assert_eq!(request.property(), dest1_atom);

    if after_notify {
        change_owner(&mut connection);
    }
    connection.get_property_change_events(window);
    let reply = connection.get_reply(&x::GetProperty {
        delete: true,
        window,
        property: dest1_atom,
        r#type: x::ATOM_ANY,
        long_offset: 0,
        long_length: (BYTES / 4 + BYTES % 4) as u32,
    });
    assert_eq!(reply.r#type(), connection.atoms.incr);
    assert_eq!(reply.value::<u32>().len(), 1);
    assert!(reply.value::<u32>()[0] <= data.len() as u32);

    let delete_property = connection.await_property_notify();
    assert_eq!(delete_property.state(), x::Property::Delete);
    assert_eq!(delete_property.atom(), dest1_atom);

    for (idx, chunk) in data.chunks(500).chain(std::iter::once(&[][..])).enumerate() {
        let new_property = connection.await_property_notify();
        assert_eq!(new_property.state(), x::Property::NewValue, "chunk {idx}");
        assert_eq!(new_property.atom(), dest1_atom, "chunk {idx}");

        let incr_reply = connection.get_reply(&x::GetProperty {
            delete: true,
            window,
            property: dest1_atom,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: (BYTES / 4 + BYTES % 4) as u32,
        });
        assert_eq!(incr_reply.r#type(), atom, "chunk {idx}");
        assert_eq!(incr_reply.value::<u8>(), chunk, "chunk {idx}");

        let delete_property = connection.await_property_notify();
        assert_eq!(delete_property.state(), x::Property::Delete, "chunk {idx}");
        assert_eq!(delete_property.atom(), dest1_atom, "chunk {idx}");
    }
}

#[test]
fn unplugging_an_entered_output_moves_the_x11_window() {
    let mut f = Fixture::new_with_scaling(true, |_| {});
    let mut connection = Connection::new(&f.display);
    let left = f.create_output(0, 0);
    let right = f.create_output(1000, 0);
    f.wait_and_dispatch();
    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    // Anchor on the right while the window also overlaps the left output.
    f.testwl.move_surface_to_output(surface, &right);
    f.testwl.add_surface_to_output(surface, &left);
    f.wait_and_dispatch();

    let geometry = || {
        connection.get_reply(&x::GetGeometry {
            drawable: x::Drawable::Window(window),
        })
    };
    assert_eq!(geometry().x(), 1000);
    // The global can vanish before the compositor sends wl_surface.leave.
    f.testwl.remove_output(right);
    f.wait_and_dispatch();
    assert_eq!(geometry().x(), 0);
}

// This fixture checks surface-local coordinates with wl_output only.
#[test]
fn different_output_position() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);
    connection.map_window(window);
    f.wait_and_dispatch();
    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);

    let output = f.create_output(0, 0);
    f.testwl.move_surface_to_output(surface, &output);
    f.testwl.move_pointer_to(surface, 10.0, 10.0);
    f.wait_and_dispatch();
    let reply = connection.get_reply(&x::QueryPointer { window });
    assert!(reply.same_screen());
    assert_eq!(reply.win_x(), 10);
    assert_eq!(reply.win_y(), 10);

    let output = f.create_output(100, 0);
    f.testwl.move_surface_to_output(surface, &output);
    f.testwl.move_pointer_to(surface, 150.0, 12.0);
    f.wait_and_dispatch();
    let reply = connection.get_reply(&x::QueryPointer { window });
    assert!(reply.same_screen());
    assert_eq!(reply.win_x(), 150);
    assert_eq!(reply.win_y(), 12);
}

#[test]
fn bad_clipboard_data() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, window);
    connection.set_selection_owner(window, connection.atoms.clipboard);

    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[connection.atoms.mime2],
    );
    connection.send_selection_notify(&request);

    f.wait_and_dispatch();
    let mut data = f.testwl.paste_data(Clipboard, |_, _| {
        let request = connection.await_selection_request();
        assert_eq!(request.target(), connection.atoms.mime2);
        // Don't actually set any data as requested - just report success
        connection.send_selection_notify(&request);
        true
    });

    connection.verify_clipboard_owner(window);
    assert_eq!(data.len(), 1, "Unexpected data: {data:?}");
    let data = data.pop().unwrap();
    assert_eq!(data.mime_type, "blah/blah");
    assert!(data.data.is_empty(), "Unexpected data: {:?}", data.data);
}

// issue #42 for title + #441 for class
#[test]
fn funny_window_title_class() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.set_property(window, x::ATOM_STRING, x::ATOM_WM_NAME, b"title\0\0\0\0");
    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_CLASS,
        b"instance\0class\0\0\0\0",
    );
    connection.map_window(window);
    f.wait_and_dispatch();

    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created!");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(data.toplevel().title, Some("title".into()));
    assert_eq!(data.toplevel().app_id, Some("class".into()));

    connection.set_property(
        window,
        x::ATOM_STRING,
        x::ATOM_WM_NAME,
        b"title\0irrelevantdata\0",
    );
    f.wait_and_dispatch();

    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(data.toplevel().title, Some("title".into()));
}

#[test]
fn close_window() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.map_window(window);
    f.wait_and_dispatch();
    let surface = f
        .testwl
        .last_created_surface_id()
        .expect("No surface created");
    f.configure_and_verify_new_toplevel(&mut connection, window, surface);
    f.wm_delete_window(&mut connection, window, surface);

    connection
        .send_and_check_request(&x::DeleteProperty {
            window,
            property: connection.atoms.wm_protocols,
        })
        .unwrap();
    f.testwl.close_toplevel(surface);
    f.wait_and_dispatch();

    // Connection should no longer work (KillClient)
    assert!(connection.poll_for_event().is_err());
}

#[test]
fn primary_output_after_hotplug_name_change() {
    check_hotplug_primary(false);
}

#[test]
fn primary_output_when_enter_arrives_with_final_name() {
    check_hotplug_primary(true);
}

fn check_hotplug_primary(enter_with_name: bool) {
    let mut f = Fixture::new_preset(|testwl| testwl.new_output());
    let mut conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut conn, window);
    f.testwl.defer_next_output_name();
    let output = f.create_output(1000, 0);
    if !enter_with_name {
        f.testwl.move_surface_to_output(surface, &output);
    }
    f.wait_and_dispatch();

    // RandR can first report a temporary XWAYLAND name for the new output.
    output.name("DP-2".into());
    output.done();
    if enter_with_name {
        f.testwl.move_surface_to_output(surface, &output);
    }
    f.wait_and_dispatch();
    let resources = conn.get_reply(&xcb::randr::GetScreenResources { window: conn.root });
    let renamed = resources
        .outputs()
        .iter()
        .copied()
        .find(|&output| {
            let info = conn.get_reply(&xcb::randr::GetOutputInfo {
                output,
                config_timestamp: resources.config_timestamp(),
            });
            info.name() == b"DP-2"
        })
        .expect("Xwayland did not receive the new output name");

    f.expect_primary_output(&conn, renamed);
}

#[test]
fn primary_output() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.new_output(); // WL-1
        testwl.new_output(); // WL-2
    });
    let mut conn = Connection::new(&f.display);

    let reply = conn.get_reply(&xcb::randr::GetScreenResources { window: conn.root });
    let config_timestamp = reply.config_timestamp();
    let mut it = reply.outputs().iter().copied().map(|output| {
        let reply = conn.get_reply(&xcb::randr::GetOutputInfo {
            output,
            config_timestamp,
        });
        let name = std::str::from_utf8(reply.name()).unwrap();
        (
            f.testwl
                .get_output(name)
                .unwrap_or_else(|| panic!("Couldn't find output {name}")),
            output,
        )
    });
    let (wl_output1, output1) = it.next().expect("Couldn't find first output");
    let (wl_output2, output2) = it.next().expect("Couldn't find second output");
    assert_eq!(it.collect::<Vec<_>>(), vec![]);

    let window1 = conn.new_window(conn.root, 0, 0, 20, 20, false);
    let surface1 = f.map_as_toplevel(&mut conn, window1);
    f.testwl.move_surface_to_output(surface1, &wl_output1);
    let window2 = conn.new_window(conn.root, 0, 0, 20, 20, false);
    let surface2 = f.map_as_toplevel(&mut conn, window2);
    f.testwl.move_surface_to_output(surface2, &wl_output2);
    assert_ne!(surface1, surface2);
    f.wait_and_dispatch();

    f.testwl.focus_toplevel(surface1);
    f.expect_primary_output(&conn, output1);

    f.testwl.focus_toplevel(surface2);
    f.expect_primary_output(&conn, output2);

    let wl_output3 = f.create_output(24, 46);
    f.testwl.move_surface_to_output(surface2, &wl_output3);

    let reply = conn.get_reply(&xcb::randr::GetScreenResources { window: conn.root });
    assert_eq!(reply.outputs().len(), 3);
    let output3 = reply
        .outputs()
        .iter()
        .copied()
        .find(|o| ![output1, output2].contains(o))
        .unwrap();
    f.expect_primary_output(&conn, output3);

    f.testwl.unfocus_toplevel();
    f.expect_primary_output(&conn, xcb::randr::Output::none());
}

#[test]
fn incr_copy_from_x11() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, window);

    connection.set_selection_owner(window, connection.atoms.clipboard);
    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[connection.atoms.targets, connection.atoms.mime1],
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();

    // Also give the window the primary selection.
    // Due to a bug introduced in primary selection support, `XState::selection_state` having both
    // a primary and clipboard X selection prevented clipboard INCR checks from occuring.
    connection.set_selection_owner(window, connection.atoms.primary);
    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.targets);
    assert_eq!(request.selection(), connection.atoms.primary);
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &[connection.atoms.targets, connection.atoms.mime2],
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();

    let mut destination_property = x::Atom::none();
    let mut begin_incr = Some(|connection: &mut Connection| {
        let request = connection.await_selection_request();
        assert_eq!(request.target(), connection.atoms.mime1);

        connection.get_property_change_events(request.requestor());
        connection.set_property(
            request.requestor(),
            connection.atoms.incr,
            request.property(),
            &[3000u32],
        );
        connection.send_selection_notify(&request);
        // skip NewValue
        let notify = connection.await_property_notify();
        assert_eq!(notify.atom(), request.property());
        assert_eq!(notify.state(), x::Property::NewValue);
        request.property()
    });

    let data: Vec<u8> = std::iter::successors(Some(1u8), |n| Some(n.wrapping_add(1)))
        .take(3000)
        .collect();
    let mut it = data.chunks(500).enumerate();
    let mut paste_data = f.testwl.paste_data(Clipboard, |_, testwl| {
        if let Some(begin) = begin_incr.take() {
            destination_property = begin(&mut connection);
            testwl.dispatch();
            return false;
        }
        assert_ne!(destination_property, x::Atom::none());

        let notify = connection.await_property_notify();
        match it.next() {
            Some((idx, chunk)) => {
                assert_eq!(notify.atom(), destination_property, "chunk {idx}");
                assert_eq!(notify.state(), x::Property::Delete, "chunk {idx}");
                connection.set_property(
                    notify.window(),
                    connection.atoms.mime1,
                    destination_property,
                    chunk,
                );
                testwl.dispatch();
                // skip NewValue
                let notify = connection.await_property_notify();
                assert_eq!(notify.atom(), destination_property, "chunk {idx}");
                assert_eq!(notify.state(), x::Property::NewValue, "chunk {idx}");
                false
            }
            None => {
                // INCR completed!
                assert_eq!(notify.atom(), destination_property);
                assert_eq!(notify.state(), x::Property::Delete);
                connection.set_property::<u8>(
                    notify.window(),
                    connection.atoms.mime1,
                    destination_property,
                    &[],
                );
                true
            }
        }
    });

    assert_eq!(f.testwl.source_mimes(Clipboard), vec!["text/plain"]);
    assert_eq!(paste_data.len(), 1);
    let paste_data = paste_data.swap_remove(0);
    assert_eq!(paste_data.mime_type, "text/plain");
    assert_eq!(&paste_data.data, &data);
}

#[test]
fn wayland_then_x11_clipboard_owner() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);

    f.map_as_toplevel(&mut connection, window);
    let offer = vec![
        testwl::PasteData {
            mime_type: "text/plain".into(),
            data: b"boingloings".to_vec(),
        },
        testwl::PasteData {
            mime_type: "yah/hah".into(),
            data: vec![1, 2, 3, 2, 1],
        },
    ];
    f.testwl.create_offer(Clipboard, offer.clone());

    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    connection.set_selection_owner(window, connection.atoms.clipboard);
    f.testwl.dispatch();
    connection.verify_clipboard_owner(window);

    let request = connection.await_selection_request();
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), connection.atoms.targets);
}

#[test]
fn fake_selection_targets() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);

    let data = b"boingloings";
    f.map_as_toplevel(&mut connection, window);
    let offer = vec![testwl::PasteData {
        mime_type: "text/plain;charset=utf-8".into(),
        data: data.to_vec(),
    }];
    f.testwl.create_offer(Clipboard, offer.clone());

    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let utf8_string = connection
        .get_reply(&x::InternAtom {
            only_if_exists: false,
            name: b"UTF8_STRING",
        })
        .atom();

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: utf8_string,
            property: utf8_string,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    f.wait_and_dispatch();
    let notify = connection.await_selection_notify();
    assert_eq!(notify.property(), utf8_string, "ConvertSelection failed");

    let reply = connection.get_reply(&x::GetProperty {
        delete: false,
        window,
        property: utf8_string,
        r#type: utf8_string,
        long_offset: 0,
        long_length: data.len() as u32,
    });
    let paste_data: &[u8] = reply.value();

    assert_eq!(
        std::str::from_utf8(paste_data).unwrap(),
        std::str::from_utf8(data).unwrap()
    );
}

#[test]
fn popup_done() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);
    let toplevel = conn.new_window(conn.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut conn, toplevel);

    let popup = conn.new_window(conn.root, 0, 0, 20, 20, true);
    let surface = f.map_as_popup(&mut conn, popup);
    let geometry = conn.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(popup),
    });

    assert_eq!(geometry.x(), 0);
    assert_eq!(geometry.y(), 0);
    assert_eq!(geometry.width(), 20);
    assert_eq!(geometry.height(), 20);

    f.testwl.popup_done(surface);
    f.wait_and_dispatch();

    let reply = conn
        .wait_for_reply(conn.send_request(&x::GetWindowAttributes { window: popup }))
        .expect("Couldn't get window attributes");

    assert_eq!(reply.map_state(), x::MapState::Unmapped);
}

/// A window that merely overlaps a second output must keep the anchor - and
/// so the X11 position - it already had, and only re-anchor once it actually
/// leaves the output it was anchored to.
///
/// Without this, every `wl_surface.enter` re-anchored the window and rewrote
/// its X11 offset, so a transient overlap (a window straddling a boundary, a
/// bounding box sweeping past during an animation) moved the window out from
/// under the pointer: clicks land offset, and regions of the window stop
/// responding.
#[test]
fn transient_output_overlap_keeps_anchor() {
    let mut f = Fixture::new();
    let output1 = f.create_output(0, 0);
    let output2 = f.create_output(1000, 0);
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);
    let surface = f.map_as_toplevel(&mut connection, window);

    let root_position = |connection: &Connection| {
        let tree = connection.get_reply(&x::QueryTree { window });
        let geo = connection.get_reply(&x::GetGeometry {
            drawable: x::Drawable::Window(window),
        });
        let reply = connection.get_reply(&x::TranslateCoordinates {
            src_window: tree.parent(),
            dst_window: connection.root,
            src_x: geo.x(),
            src_y: geo.y(),
        });
        assert!(reply.same_screen());
        (reply.dst_x(), reply.dst_y())
    };

    // Anchored to output1.
    f.testwl.move_surface_to_output(surface, &output1);
    f.wait_and_dispatch();
    let anchored = root_position(&connection);

    // Now also on output2, without leaving output1. The anchor is still
    // valid, so nothing should move.
    f.testwl.add_surface_to_output(surface, &output2);
    f.wait_and_dispatch();
    assert_eq!(
        root_position(&connection),
        anchored,
        "window re-anchored to an output it had only transiently entered"
    );

    // Leaving output1 invalidates the anchor for real, so the window
    // re-anchors to the output it is still on.
    f.testwl.move_surface_to_output(surface, &output2);
    f.wait_and_dispatch();
    assert_eq!(
        root_position(&connection),
        (anchored.0 + 1000, anchored.1),
        "window did not re-anchor after leaving the output it was anchored to"
    );
}

#[test]
fn negative_output_coordinates() {
    let mut f = Fixture::new();
    let output = f.create_output(-500, -500);
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    f.testwl.move_surface_to_output(surface, &output);
    f.testwl.move_pointer_to(surface, 30.0, 40.0);
    f.wait_and_dispatch();

    let tree = connection.get_reply(&x::QueryTree { window });
    let geo = connection.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(window),
    });
    let reply = connection.get_reply(&x::TranslateCoordinates {
        src_window: tree.parent(),
        dst_window: connection.root,
        src_x: geo.x(),
        src_y: geo.y(),
    });

    assert!(reply.same_screen());
    assert_eq!(reply.dst_x(), 0);
    assert_eq!(reply.dst_y(), 0);

    let ptr_reply = connection.get_reply(&x::QueryPointer {
        window: connection.root,
    });
    assert!(ptr_reply.same_screen());
    assert_eq!(ptr_reply.child(), window);
    assert_eq!(ptr_reply.win_x(), 30);
    assert_eq!(ptr_reply.win_y(), 40);
}

#[test]
fn mode_resends_logical_size() {
    for version in 2..=3 {
        let mut f = Fixture::new_preset(|testwl| {
            testwl.enable_xdg_output_manager_version(version);
        });
        let mut connection = Connection::new(&f.display);
        connection.get_crtc_change_events();

        f.create_output(0, 0);
        let output = f.testwl.get_output("WL-1").unwrap();
        output.mode(wl_output::Mode::Current, 1600, 900, 60);
        output.done();
        f.wait_and_dispatch();

        // 1 event each for zero-initializing the CRTC, setting it to the 1000x1000 default, and responding to the `Mode` event
        connection.await_crtc_change_events(3);

        let resources = connection.get_reply(&xcb::randr::GetScreenResources {
            window: connection.root,
        });
        let output_reply = connection.get_reply(&xcb::randr::GetOutputInfo {
            output: resources.outputs()[0],
            config_timestamp: resources.config_timestamp(),
        });
        let crtc_reply = connection.get_reply(&xcb::randr::GetCrtcInfo {
            crtc: output_reply.crtc(),
            config_timestamp: resources.config_timestamp(),
        });
        assert_eq!((crtc_reply.width(), crtc_reply.height()), (1600, 900));
    }
}

#[test]
fn output_offset_xdg_matches_crtcs() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.enable_xdg_output_manager();
    });
    let mut connection = Connection::new(&f.display);
    connection.get_crtc_change_events();

    #[derive(Debug, PartialEq, Eq)]
    struct OutputInfo {
        name: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    }
    let mut outputs = vec![
        OutputInfo {
            name: "WL-1".into(),
            x: 2560,
            y: 0,
            width: 1920,
            height: 1080,
        },
        OutputInfo {
            name: "WL-2".into(),
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        },
    ];

    // WL-1 is added first, then WL-2. They are positioned so the addition of WL-2 triggers a
    // global output offset change. Additionally, they specify wl_output and zxdg_output
    // simultaneously, meaning when the global offset change code is ran, they will always use the
    // Xdg output codepath. This leaves only the required wl_output::geometry event sent at global
    // binding to be forwarded to Xwayland.
    for info in outputs.iter() {
        let out = f.create_output(info.x, info.y);
        out.geometry(
            info.x,
            info.y,
            16,
            9,
            wl_output::Subpixel::Unknown,
            "satellite".into(),
            info.name.clone(),
            wl_output::Transform::Normal,
        );
        out.mode(wl_output::Mode::Current, info.width, info.height, 60);
        out.name(info.name.clone());
        out.done();
        let out_xdg = f.testwl.get_xdg_output(&out).unwrap();
        out_xdg.logical_position(info.x, info.y);
        out_xdg.logical_size(info.width, info.height);
        out_xdg.done();
        f.testwl.dispatch();
    }

    // 7 events: 2 for each CRTC 0-initialization, 4 for setting each size (2 each for `wl_output`
    // and `xdg_output, 1 for the output offset adjustment
    connection.await_crtc_change_events(7);

    // If the required wl_output::geometry event on binding is not sent, Xwayland will leave the
    // cathode-ray tube controller (CRTC; a representation of the area to be sent to output(s) in
    // RandR) with an uninitialized rotation, which swaps the width and height of the CRTC.
    let resources = connection.get_reply(&xcb::randr::GetScreenResources {
        window: connection.root,
    });
    assert_eq!(resources.outputs().len(), 2);
    for output in resources.outputs().iter().copied() {
        let output_reply = connection.get_reply(&xcb::randr::GetOutputInfo {
            output,
            config_timestamp: resources.config_timestamp(),
        });
        let name = std::str::from_utf8(output_reply.name()).unwrap();
        let info_idx = outputs.iter().position(|o| o.name == name).unwrap();
        let crtc_reply = connection.get_reply(&xcb::randr::GetCrtcInfo {
            crtc: output_reply.crtc(),
            config_timestamp: resources.config_timestamp(),
        });
        let crtc_info = OutputInfo {
            name: name.into(),
            x: crtc_reply.x() as _,
            y: crtc_reply.y() as _,
            width: crtc_reply.width() as _,
            height: crtc_reply.height() as _,
        };
        assert_eq!(crtc_info, outputs[info_idx]);
        assert_eq!(crtc_reply.rotation(), xcb::randr::Rotation::ROTATE_0);
        outputs.swap_remove(info_idx);
    }
}

#[test]
fn xdg_decorations() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    let data = f.testwl.get_surface_data(surface).unwrap();
    // The default decoration mode in x11 is SSD
    assert_eq!(
        data.toplevel()
            .decoration
            .as_ref()
            .and_then(|(_, decoration)| *decoration),
        Some(zxdg_toplevel_decoration_v1::Mode::ServerSide)
    );

    // CSD
    connection.set_property(
        window,
        connection.atoms.motif_wm_hints,
        connection.atoms.motif_wm_hints,
        &[2u32, 0, 0, 0, 0],
    );
    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(
        data.toplevel()
            .decoration
            .as_ref()
            .and_then(|(_, decoration)| *decoration),
        Some(zxdg_toplevel_decoration_v1::Mode::ClientSide)
    );

    // SSD
    connection.set_property(
        window,
        connection.atoms.motif_wm_hints,
        connection.atoms.motif_wm_hints,
        &[2u32, 0, 1, 0, 0],
    );
    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert_eq!(
        data.toplevel()
            .decoration
            .as_ref()
            .and_then(|(_, decoration)| *decoration),
        Some(zxdg_toplevel_decoration_v1::Mode::ServerSide)
    );
}

#[test]
fn forced_1x_scale_consistent_x11_size() {
    let mut f = Fixture::new();
    f.testwl.enable_xdg_output_manager();
    let output = f.create_output(0, 0);
    let xdg_out = f.testwl.get_xdg_output(&output).unwrap();
    xdg_out.logical_position(0, 0);
    xdg_out.logical_size(1000, 1000);
    output.scale(2);
    output.done();

    let mut conn = Connection::new(&f.display);
    let window = conn.new_window(conn.root, 0, 0, 200, 200, false);
    let surface = f.map_as_toplevel_with_scale(&mut conn, window, 2.0);
    f.testwl.move_surface_to_output(surface, &output);
    f.testwl.move_pointer_to(surface, 30.0, 40.0);
    f.wait_and_dispatch();

    let tree = conn.get_reply(&x::QueryTree { window });
    let geo = conn.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(window),
    });
    let reply = conn.get_reply(&x::TranslateCoordinates {
        src_window: tree.parent(),
        dst_window: conn.root,
        src_x: geo.x(),
        src_y: geo.y(),
    });

    assert!(reply.same_screen());
    assert_eq!(reply.dst_x(), 0);
    assert_eq!(reply.dst_y(), 0);

    let ptr_reply = conn.get_reply(&x::QueryPointer { window: conn.root });
    assert!(ptr_reply.same_screen());
    assert_eq!(ptr_reply.child(), window);
    assert_eq!(ptr_reply.win_x(), 60);
    assert_eq!(ptr_reply.win_y(), 80);

    // Update scale
    output.scale(3);
    output.done();
    f.wait_and_dispatch();

    f.testwl
        .configure_toplevel(surface, 100, 100, vec![xdg_toplevel::State::Activated]);
    f.testwl.focus_toplevel(surface);
    f.testwl.move_pointer_to(surface, 30.0, 40.0);
    f.wait_and_dispatch();

    let ptr_reply = conn.get_reply(&x::QueryPointer { window: conn.root });
    assert!(ptr_reply.same_screen());
    assert_eq!(ptr_reply.child(), window);
    assert_eq!(ptr_reply.win_x(), 90);
    assert_eq!(ptr_reply.win_y(), 120);

    // Popup
    let popup = conn.new_window(conn.root, 60, 60, 30, 30, true);
    f.map_as_popup(&mut conn, popup);
    let tree = conn.get_reply(&x::QueryTree { window: popup });
    let geo = conn.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(popup),
    });
    let reply = conn.get_reply(&x::TranslateCoordinates {
        src_window: tree.parent(),
        dst_window: conn.root,
        src_x: geo.x(),
        src_y: geo.y(),
    });

    assert_eq!(reply.dst_x(), 60);
    assert_eq!(reply.dst_y(), 60);
    assert_eq!(geo.width(), 30);
    assert_eq!(geo.height(), 30);
}

#[test]
fn crossing_outputs_keeps_the_highest_dpi() {
    let mut f = Fixture::new_with_scaling(true, |server| {
        server.enable_xdg_output_manager();
        server.enable_fractional_scale();
    });
    let mut connection = Connection::new(&f.display);
    let mut output = |x, scale| {
        let output = f.create_output(x, 0);
        let xdg = f.testwl.get_xdg_output(&output).unwrap();
        output.mode(wl_output::Mode::Current, 1600 * scale, 900 * scale, 60_000);
        output.scale(scale);
        xdg.logical_position(x, 0);
        xdg.logical_size(1600, 900);
        output.done();
        f.wait_and_dispatch();
        output
    };
    let low = output(0, 1);
    let high = output(1600, 2);
    let window = connection.new_window(connection.root, 0, 0, 200, 200, false);
    let id = f.map_as_toplevel_with_scale(&mut connection, window, 2.0);
    let fractional = f
        .testwl
        .get_surface_data(id)
        .unwrap()
        .fractional
        .clone()
        .unwrap();
    fractional.preferred_scale(120);
    f.testwl.move_surface_to_output(id, &low);
    f.wait_and_dispatch();
    let dpi = || connection.get_xsettings().data["Xft/DPI"].value;
    assert_eq!(dpi(), 192 * 1024);

    // A window can overlap the next output before its preferred scale changes.
    f.testwl.add_surface_to_output(id, &high);
    f.wait_and_dispatch();
    assert_eq!(dpi(), 192 * 1024);
    fractional.preferred_scale(240);
    f.wait_and_dispatch();
    fractional.preferred_scale(120);
    f.testwl.move_surface_to_output(id, &low);
    f.wait_and_dispatch();
    assert_eq!(dpi(), 192 * 1024);
    f.testwl.remove_output(high);
    f.wait_and_dispatch();
    assert_eq!(dpi(), 96 * 1024);
}

#[test]
fn mixed_dpi_updates_existing_xdg_output_and_xsettings() {
    let mut f = Fixture::new_with_scaling(true, |server| server.enable_xdg_output_manager());
    let connection = Connection::new(&f.display);

    // Hotplug a higher-DPI output to the right of an existing 1x output.
    // The original output receives no further events from the host.
    for (x, width, height) in [(0, 1600, 900), (1600, 2400, 1350)] {
        let output = f.create_output(x, 0);
        let xdg = f.testwl.get_xdg_output(&output).unwrap();
        output.mode(wl_output::Mode::Current, width, height, 60_000);
        xdg.logical_position(x, 0);
        xdg.logical_size(1600, 900);
        output.done();
        f.wait_and_dispatch();
    }

    let settings = connection.get_xsettings();
    assert_eq!(settings.data["Xft/DPI"].value, 144 * 1024);
    let resources = connection.get_reply(&xcb::randr::GetScreenResources {
        window: connection.root,
    });
    let mut rectangles = Vec::new();
    for &output in resources.outputs() {
        let info = connection.get_reply(&xcb::randr::GetOutputInfo {
            output,
            config_timestamp: resources.config_timestamp(),
        });
        let crtc = connection.get_reply(&xcb::randr::GetCrtcInfo {
            crtc: info.crtc(),
            config_timestamp: resources.config_timestamp(),
        });
        rectangles.push((crtc.x(), crtc.y(), crtc.width(), crtc.height()));
    }
    rectangles.sort_unstable();
    assert_eq!(rectangles, [(0, 0, 2400, 1350), (2400, 0, 2400, 1350)]);
}

#[test]
fn xsettings_scale() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let owner = connection
        .get_reply(&x::GetSelectionOwner {
            selection: connection.atoms.xsettings,
        })
        .owner();
    connection.get_property_change_events(owner);
    f.create_output(0, 0);
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);
    f.testwl.enable_xdg_output_manager();

    let settings = connection.get_xsettings();
    let settings_serial = settings.serial;
    assert_eq!(settings.data["Xft/DPI"].value, 96 * 1024);
    let dpi_serial = settings.data["Xft/DPI"].last_change;
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 1);
    let window_serial = settings.data["Gdk/WindowScalingFactor"].last_change;
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 96 * 1024);
    let unscaled_serial = settings.data["Gdk/UnscaledDPI"].last_change;

    let output = f.testwl.get_output("WL-1").unwrap();
    output.scale(2);
    output.done();
    f.testwl.dispatch();
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);

    let settings = connection.get_xsettings();
    assert!(settings.serial > settings_serial);
    assert_eq!(settings.data["Xft/DPI"].value, 2 * 96 * 1024);
    assert!(settings.data["Xft/DPI"].last_change > dpi_serial);
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 2);
    assert!(settings.data["Gdk/WindowScalingFactor"].last_change > window_serial);
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 96 * 1024);
    assert!(settings.data["Gdk/UnscaledDPI"].last_change > unscaled_serial);

    let output2 = f.create_output(0, 0);
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);
    let settings = connection.get_xsettings();
    assert_eq!(settings.data["Xft/DPI"].value, 96 * 1024);
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 1);
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 96 * 1024);

    output2.scale(2);
    output2.done();
    f.testwl.dispatch();
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);

    let settings = connection.get_xsettings();
    assert_eq!(settings.data["Xft/DPI"].value, 2 * 96 * 1024);
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 2);
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 96 * 1024);
}

#[test]
fn xsettings_fractional_scale() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.enable_fractional_scale();
    });
    let mut connection = Connection::new(&f.display);
    f.testwl.enable_xdg_output_manager();
    let owner = connection
        .get_reply(&x::GetSelectionOwner {
            selection: connection.atoms.xsettings,
        })
        .owner();
    connection.get_property_change_events(owner);
    let output = f.create_output(0, 0); // WL-1
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);

    // Output DPI must reach XSETTINGS before any surface enters the monitor.
    f.set_fractional_output_scale(&output, 1.5);
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);
    let initial = connection.get_xsettings();
    assert_eq!(initial.data["Xft/DPI"].value, 144 * 1024);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel_with_scale(&mut connection, window, 1.5);

    let data = f
        .testwl
        .get_surface_data(surface)
        .expect("Missing surface data");
    let fractional = data
        .fractional
        .as_ref()
        .expect("No fractional scale for surface");

    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(surface, &output);

    f.wait_and_dispatch();
    let settings = connection.get_xsettings();

    assert_eq!(
        settings.data["Xft/DPI"].value,
        (1.5 * 96_f64 * 1024_f64).round() as i32
    );
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 1);
    assert_eq!(
        settings.data["Gdk/UnscaledDPI"].value,
        (1.5 * 96_f64 * 1024_f64).round() as i32
    );

    let data = f.testwl.get_surface_data(surface).unwrap();
    let fractional = data.fractional.as_ref().unwrap();
    fractional.preferred_scale(300); // 2.5 scale
    f.wait_and_dispatch();

    // Only an output DPI change should publish new X11 settings.
    let settings = connection.get_xsettings();
    assert_eq!(settings.serial, initial.serial);
    assert_eq!(settings.data["Xft/DPI"].value, 144 * 1024);
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 1);
    assert_eq!(settings.data["Gdk/UnscaledDPI"].value, 144 * 1024);

    f.set_fractional_output_scale(&output, 2.5);
    let reply = connection.await_property_notify();
    assert_eq!(reply.atom(), connection.atoms.xsettings_setting);

    let settings = connection.get_xsettings();
    assert_eq!(
        settings.data["Xft/DPI"].value,
        (2.5 * 96_f64 * 1024_f64).round() as i32
    );
    assert_eq!(settings.data["Gdk/WindowScalingFactor"].value, 2);
    assert_eq!(
        settings.data["Gdk/UnscaledDPI"].value,
        (2.5 / 2.0 * 96_f64 * 1024_f64).round() as i32
    );
}

#[test]
fn xft_dpi_is_available_before_the_first_output() {
    let f = Fixture::new();
    let conn = Connection::new(&f.display);
    assert_eq!(conn.get_resource_manager(), b"Xft.dpi:\t96\n");
}

#[test]
fn resource_manager_scale() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.enable_fractional_scale();
    });
    let mut connection = Connection::new(&f.display);
    f.testwl.enable_xdg_output_manager();
    let output = f.create_output(0, 0);

    assert_eq!(connection.get_resource_manager(), b"Xft.dpi:\t96\n");
    connection.set_property(
        connection.root,
        x::ATOM_STRING,
        connection.atoms.resource_manager,
        b"Xcursor.theme:\tAdwaita\nXft.dpi:\t96\n",
    );

    // Preserve unrelated resources while updating DPI without a mapped window.
    f.set_fractional_output_scale(&output, 1.5);
    assert_eq!(
        connection.get_resource_manager(),
        b"Xcursor.theme:\tAdwaita\nXft.dpi:\t144\n"
    );

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel_with_scale(&mut connection, window, 1.5);
    let data = f.testwl.get_surface_data(surface).unwrap();
    let fractional = data.fractional.as_ref().unwrap();

    fractional.preferred_scale(180); // 1.5 scale
    f.testwl.move_surface_to_output(surface, &output);
    f.wait_and_dispatch();
    assert_eq!(
        connection.get_resource_manager(),
        b"Xcursor.theme:\tAdwaita\nXft.dpi:\t144\n"
    );

    let data = f.testwl.get_surface_data(surface).unwrap();
    let fractional = data.fractional.as_ref().unwrap();
    fractional.preferred_scale(300); // 2.5 scale
    f.wait_and_dispatch();
    assert_eq!(
        connection.get_resource_manager(),
        b"Xcursor.theme:\tAdwaita\nXft.dpi:\t144\n"
    );

    f.set_fractional_output_scale(&output, 2.5);
    assert_eq!(
        connection.get_resource_manager(),
        b"Xcursor.theme:\tAdwaita\nXft.dpi:\t240\n"
    );
}

#[test]
fn xsettings_switch_owner() {
    let f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let owner = connection
        .get_reply(&x::GetSelectionOwner {
            selection: connection.atoms.xsettings,
        })
        .owner();

    let win = connection.generate_id();
    connection
        .send_and_check_request(&x::CreateWindow {
            wid: win,
            x: 0,
            y: 0,
            parent: connection.root,
            depth: 0,
            width: 1,
            height: 1,
            border_width: 0,
            class: x::WindowClass::InputOnly,
            visual: x::COPY_FROM_PARENT,
            value_list: &[],
        })
        .unwrap();

    connection
        .send_and_check_request(&x::SetSelectionOwner {
            owner: win,
            selection: connection.atoms.xsettings,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    assert_eq!(
        connection
            .get_reply(&x::GetSelectionOwner {
                selection: connection.atoms.xsettings,
            })
            .owner(),
        win
    );

    connection
        .send_and_check_request(&xcb::xfixes::SelectSelectionInput {
            window: connection.root,
            selection: connection.atoms.xsettings,
            event_mask: xcb::xfixes::SelectionEventMask::SET_SELECTION_OWNER
                | xcb::xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
                | xcb::xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE,
        })
        .unwrap();

    connection
        .send_and_check_request(&x::DestroyWindow { window: win })
        .unwrap();

    match connection.await_event() {
        xcb::Event::XFixes(xcb::xfixes::Event::SelectionNotify(x))
            if x.subtype() == xcb::xfixes::SelectionEvent::SelectionWindowDestroy => {}
        other => panic!("unexpected event {other:?}"),
    }
    match connection.await_event() {
        xcb::Event::XFixes(xcb::xfixes::Event::SelectionNotify(x))
            if x.subtype() == xcb::xfixes::SelectionEvent::SetSelectionOwner => {}
        other => panic!("unexpected event {other:?}"),
    }

    assert_eq!(
        connection
            .get_reply(&x::GetSelectionOwner {
                selection: connection.atoms.xsettings,
            })
            .owner(),
        owner
    );
}

#[test]
fn rotated_output() {
    let mut f = Fixture::new_preset(|testwl| {
        testwl.enable_xdg_output_manager();
        testwl.new_output();
    });
    let mut connection = Connection::new(&f.display);

    connection
        .send_and_check_request(&x::ChangeWindowAttributes {
            window: connection.root,
            value_list: &[x::Cw::EventMask(x::EventMask::STRUCTURE_NOTIFY)],
        })
        .unwrap();

    let output = f.testwl.get_output("WL-1").unwrap();
    output.mode(wl_output::Mode::Current, 100, 1000, 60);
    output.geometry(
        0,
        0,
        50,
        50,
        wl_output::Subpixel::Unknown,
        "satellite".to_string(),
        "WL-1".to_string(),
        wl_output::Transform::_90,
    );
    output.done();
    f.testwl.dispatch();

    match connection.await_event() {
        xcb::Event::X(x::Event::ConfigureNotify(e)) => {
            assert_eq!(e.window(), connection.root);
            assert_eq!(e.width(), 1000);
            assert_eq!(e.height(), 100);
        }
        other => panic!("unexpected event {other:?}"),
    }
}

const BTN_LEFT: u32 = 0x110;

/// X cursors shown by real clients, on a compositor with cursor shapes.
mod x_cursors {
    use super::*;
    use std::sync::MutexGuard;
    use testwl::{PointerCursorRequest, ShownCursorImage};
    use wayland_protocols::wp::cursor_shape::v1::server::wp_cursor_shape_device_v1::Shape;
    use xcb_util_cursor::{Cursor, CursorContext};

    /// An Xcursor file with an opaque 24x24 frame for each of `seeds`.
    fn xcursor_file(seeds: &[u32]) -> Vec<u8> {
        const IMAGE: u32 = 0xfffd_0002;
        let frames = seeds.len() as u32;
        let mut words = vec![16, 0x1_0000, frames];
        for frame in 0..frames {
            words.extend([IMAGE, 24, 16 + 12 * frames + frame * (36 + 24 * 24 * 4)]);
        }
        for seed in seeds {
            words.extend([36, IMAGE, 24, 1, 24, 24, 3, 5, 100]);
            words.extend((0..24 * 24).map(|i: u32| 0xff00_0000 | (seed << 12) | i));
        }
        let mut out = b"Xcur".to_vec();
        out.extend(words.into_iter().flat_map(u32::to_le_bytes));
        out
    }

    /// Write the theme every test loads its cursors from, with `default_cursor`
    /// as the file of the default cursor. Nobody else may use it meanwhile.
    fn write_theme(default_cursor: &[u8]) -> MutexGuard<'static, ()> {
        static THEME: Mutex<()> = Mutex::new(());
        let guard = THEME.lock().unwrap_or_else(|err| err.into_inner());
        let cursors = std::path::Path::new(CURSOR_PATH).join("default/cursors");
        let _ = std::fs::remove_dir_all(&cursors);
        std::fs::create_dir_all(&cursors).unwrap();
        std::fs::write(cursors.join("default"), default_cursor).unwrap();
        for (seed, name) in ["text", "grab", "all-resize", "ew-resize"]
            .into_iter()
            .enumerate()
        {
            std::fs::write(cursors.join(name), xcursor_file(&[seed as u32 + 2])).unwrap();
        }
        std::fs::write(cursors.join("wait"), xcursor_file(&[10, 11])).unwrap();
        // Adwaita links `move`, `hand1` and `fleur` like this, Breeze `e-resize`.
        for (name, target) in [
            ("left_ptr", "default"),
            ("move", "default"),
            ("xterm", "text"),
            ("hand1", "grab"),
            ("fleur", "all-resize"),
            ("e-resize", "ew-resize"),
        ] {
            std::os::unix::fs::symlink(target, cursors.join(name)).unwrap();
        }
        guard
    }

    struct Client {
        f: Fixture,
        connection: Connection,
        window: x::Window,
        surface: testwl::SurfaceId,
        _theme: MutexGuard<'static, ()>,
    }

    impl Client {
        /// A window under the pointer.
        fn new(theme: MutexGuard<'static, ()>) -> Self {
            let mut f = Fixture::new_preset(|testwl| testwl.enable_cursor_shape());
            let mut connection = Connection::new(&f.display);
            connection.get_reply(&xcb::xfixes::QueryVersion {
                client_major_version: 2,
                client_minor_version: 0,
            });
            let window = connection.new_window(connection.root, 0, 0, 100, 100, false);
            let surface = f.map_as_toplevel(&mut connection, window);
            f.testwl.move_pointer_to(surface, 10., 10.);
            f.wait_and_dispatch();
            Self {
                f,
                connection,
                window,
                surface,
                _theme: theme,
            }
        }

        fn name_cursor(&self, cursor: x::Cursor, name: &str) {
            self.connection
                .send_and_check_request(&xcb::xfixes::SetCursorName {
                    cursor,
                    name: name.as_bytes(),
                })
                .unwrap();
        }

        /// The theme's cursor `file`, without a name.
        fn theme_cursor(&self, file: &str) -> x::Cursor {
            let screen = self.connection.get_setup().roots().next().unwrap();
            let ctx = CursorContext::new(&self.connection.inner, screen).unwrap();
            let cursor = ctx.load_cursor(Cursor::Custom(file.into()));
            assert!(!cursor.is_none(), "{file} did not load");
            cursor
        }

        /// A black square no theme has, without a name.
        fn custom_cursor(&self, size: u16, hotspot: u16) -> x::Cursor {
            let connection = &self.connection;
            let pixmap: x::Pixmap = connection.generate_id();
            connection
                .send_and_check_request(&x::CreatePixmap {
                    depth: 1,
                    pid: pixmap,
                    drawable: x::Drawable::Window(connection.root),
                    width: size,
                    height: size,
                })
                .unwrap();
            let gc: x::Gcontext = connection.generate_id();
            connection
                .send_and_check_request(&x::CreateGc {
                    cid: gc,
                    drawable: x::Drawable::Pixmap(pixmap),
                    value_list: &[x::Gc::Foreground(1)],
                })
                .unwrap();
            connection
                .send_and_check_request(&x::PolyFillRectangle {
                    drawable: x::Drawable::Pixmap(pixmap),
                    gc,
                    rectangles: &[x::Rectangle {
                        x: 0,
                        y: 0,
                        width: size,
                        height: size,
                    }],
                })
                .unwrap();
            let cid: x::Cursor = connection.generate_id();
            connection
                .send_and_check_request(&x::CreateCursor {
                    cid,
                    source: pixmap,
                    mask: pixmap,
                    fore_red: 0,
                    fore_green: 0,
                    fore_blue: 0,
                    back_red: 0,
                    back_green: 0,
                    back_blue: 0,
                    x: hotspot,
                    y: hotspot,
                })
                .unwrap();
            cid
        }

        /// Use `cursor` on the window and return what the compositor was told.
        fn show(&mut self, cursor: x::Cursor) -> PointerCursorRequest {
            self.connection
                .send_and_check_request(&x::ChangeWindowAttributes {
                    window: self.window,
                    value_list: &[x::Cw::Cursor(cursor)],
                })
                .unwrap();
            self.f.wait_and_dispatch();
            self.f.testwl.pointer_cursor().unwrap()
        }

        /// The themes are read in the background; cursors without a name are
        /// recognized from then on.
        fn wait_for_theme_index(&mut self) {
            for _ in 0..40 {
                let text = self.theme_cursor("text");
                if self.show(text) == PointerCursorRequest::Shape(Shape::Text) {
                    return;
                }
                let other = self.custom_cursor(8, 0);
                self.show(other);
            }
            panic!("the theme's text cursor was never recognized");
        }
    }

    #[test]
    fn named_cursors_become_shapes_that_look_the_same() {
        let mut client = Client::new(write_theme(&xcursor_file(&[1])));
        let text = client.theme_cursor("xterm");
        client.name_cursor(text, "xterm");
        assert_eq!(client.show(text), PointerCursorRequest::Shape(Shape::Text));

        // Four arrows, but `move` is the plain arrow in this theme.
        let fleur = client.theme_cursor("fleur");
        client.name_cursor(fleur, "fleur");
        assert!(matches!(
            client.show(fleur),
            PointerCursorRequest::Surface(_)
        ));
    }

    #[test]
    fn unnamed_theme_cursors_are_recognized() {
        let mut client = Client::new(write_theme(&xcursor_file(&[1])));
        client.wait_for_theme_index();
        for (file, shape) in [
            ("left_ptr", Shape::Default),
            ("grab", Shape::Grab),
            ("ew-resize", Shape::EwResize),
        ] {
            let cursor = client.theme_cursor(file);
            assert_eq!(
                client.show(cursor),
                PointerCursorRequest::Shape(shape),
                "{file}"
            );
        }
        let custom = client.custom_cursor(24, 3);
        assert!(matches!(
            client.show(custom),
            PointerCursorRequest::Surface(_)
        ));
    }

    #[test]
    fn animated_cursors_are_recognized() {
        let mut client = Client::new(write_theme(&xcursor_file(&[1])));
        client.wait_for_theme_index();
        let wait = client.theme_cursor("wait");
        // XFixes reports the frames without this name.
        client.name_cursor(wait, "wait");
        let shape = PointerCursorRequest::Shape(Shape::Wait);
        assert!((0..40).any(|_| client.show(wait) == shape));
    }

    #[test]
    fn unnamed_cursor_after_a_shape_shows_its_own_image() {
        let mut client = Client::new(write_theme(&xcursor_file(&[1])));
        for (name, size) in [("left_ptr", 20), ("xterm", 30)] {
            let cursor = client.custom_cursor(size, 2);
            client.name_cursor(cursor, name);
            assert!(matches!(
                client.show(cursor),
                PointerCursorRequest::Shape(_)
            ));
        }
        let before = client.f.testwl.shown_cursor_images().len();
        let brush = client.custom_cursor(40, 7);
        client.show(brush);
        let shown = &client.f.testwl.shown_cursor_images()[before..];
        assert_eq!(
            shown.last(),
            Some(&ShownCursorImage {
                size: (40, 40),
                hotspot: (7, 7)
            })
        );
        // The one just replaced may still be there for a moment, no older one.
        assert!(
            shown.iter().all(|image| image.size.0 >= 30),
            "an old cursor came back: {shown:?}"
        );
    }

    #[test]
    fn shapes_leave_no_frame_callbacks_behind() {
        let mut client = Client::new(write_theme(&xcursor_file(&[1])));
        let arrow = client.custom_cursor(20, 2);
        client.name_cursor(arrow, "left_ptr");
        client.show(arrow);
        for _ in 0..5 {
            let surface = client.f.testwl.get_surface_data(client.surface).unwrap();
            let surface = surface.surface.clone();
            let pointer = client.f.testwl.pointer();
            pointer.leave(25, &surface);
            pointer.frame();
            client.f.wait_and_dispatch();
            client.f.testwl.move_pointer_to(client.surface, 10., 10.);
            client.f.wait_and_dispatch();
        }
        let held = client.f.testwl.held_frame_callbacks();
        assert!(held <= 1, "{held} callbacks were never answered");
    }

    #[test]
    fn unreadable_default_cursor_is_not_fatal() {
        for contents in [&b""[..], b"not a cursor"] {
            let mut client = Client::new(write_theme(contents));
            let text = client.theme_cursor("xterm");
            client.name_cursor(text, "xterm");
            assert_eq!(client.show(text), PointerCursorRequest::Shape(Shape::Text));
        }
    }
}

#[test]
fn client_init_move() {
    check_client_init_move(1);
}

#[test]
fn client_init_move_unspecified_button() {
    // Chromium and Electron use button 0 for an unspecified button in EWMH.
    check_client_init_move(0);
}

fn check_client_init_move(button: u32) {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let win_toplevel = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, win_toplevel);
    connection.get_button_press_events(win_toplevel);
    f.testwl.move_pointer_to(surface, 10., 10.);
    let ptr = f.testwl.pointer();
    ptr.motion(10, 10.0, 10.0);
    ptr.frame();
    ptr.button(10, 20, BTN_LEFT, wl_pointer::ButtonState::Pressed);
    ptr.frame();
    f.testwl.dispatch();
    let press = connection.await_button_press();
    assert_eq!(press.event(), win_toplevel);
    assert_eq!(press.detail(), 1);

    connection.send_client_message(&x::ClientMessageEvent::new(
        win_toplevel,
        connection.atoms.moveresize,
        x::ClientMessageData::Data32([0, 0, MoveResizeDirection::Move.into(), button, 0]),
    ));

    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert!(data.moving);
}

#[test]
fn client_init_resize() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let win_toplevel = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, win_toplevel);
    connection.get_button_press_events(win_toplevel);
    f.testwl.move_pointer_to(surface, 10., 10.);
    let ptr = f.testwl.pointer();
    ptr.motion(10, 10.0, 10.0);
    ptr.frame();
    ptr.button(10, 20, BTN_LEFT, wl_pointer::ButtonState::Pressed);
    ptr.frame();
    f.testwl.dispatch();
    let press = connection.await_button_press();
    assert_eq!(press.event(), win_toplevel);
    assert_eq!(press.detail(), 1);

    connection.send_client_message(&x::ClientMessageEvent::new(
        win_toplevel,
        connection.atoms.moveresize,
        x::ClientMessageData::Data32([0, 0, MoveResizeDirection::SizeBottomRight.into(), 1, 0]),
    ));

    f.wait_and_dispatch();
    let data = f.testwl.get_surface_data(surface).unwrap();
    assert!(
        matches!(data.resizing, Some(xdg_toplevel::ResizeEdge::BottomRight)),
        "Got wrong resizing edge: {:?}",
        data.resizing
    );
}

#[test]
fn focus_data_unmapped_window() {
    let mut f = Fixture::new();
    let mut conn = Connection::new(&f.display);

    let toplevel = conn.new_window(conn.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut conn, toplevel);

    conn.unmap_window(toplevel);
    f.testwl.focus_toplevel(surface);
    f.wait_and_dispatch();

    // Try to make a pop-up with the last_focused_toplevel being unmapped, and thus stale
    // Current fallback is to make a toplevel, similar to override-redirect root windows
    let win2 = conn.new_window(conn.root, 0, 0, 20, 20, true);
    conn.map_window(win2);
    f.wait_and_dispatch();
    assert!(conn.is_alive());
}

#[test]
fn oversized_clipboard_transfer() {
    check_rejected_wayland_clipboard(vec![b'a'; 17 * 1024 * 1024], false);
}

#[test]
fn stalled_wayland_clipboard_transfer_times_out() {
    check_rejected_wayland_clipboard(b"unread payload".to_vec(), true);
}

fn check_rejected_wayland_clipboard(data: Vec<u8>, stall: bool) {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);
    f.map_as_toplevel(&mut connection, window);
    let offer = vec![testwl::PasteData {
        mime_type: "text/plain".into(),
        data,
    }];

    f.testwl.create_offer(Clipboard, offer);
    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let dest1_atom = connection
        .get_reply(&x::InternAtom {
            name: b"dest_oversized",
            only_if_exists: false,
        })
        .atom();

    let text_atom = connection
        .get_reply(&x::InternAtom {
            name: b"text/plain",
            only_if_exists: false,
        })
        .atom();

    let delayed = stall.then(|| f.testwl.hold_next_offer_pipe());
    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: text_atom,
            property: dest1_atom,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    f.wait_and_dispatch();
    let _held_pipe = delayed.map(|receiver| {
        let pipe = receiver
            .try_recv()
            .expect("satellite must request the offered MIME");
        // Progress should restart the idle timeout, even before EOF.
        let mut pipe = std::io::PipeWriter::from(pipe);
        assert_eq!(
            poll(
                &mut [connection.pollfd.clone()],
                Some(&timespec_from_millis(700))
            )
            .unwrap(),
            0
        );
        pipe.write_all(b"partial").unwrap();
        let last_write = Instant::now();
        let timeout = timespec_from_millis(4000);
        assert!(
            poll(&mut [connection.pollfd.clone()], Some(&timeout)).unwrap() > 0,
            "satellite did not reject the stalled transfer"
        );
        assert!(
            last_write.elapsed() >= Duration::from_millis(1800),
            "satellite rejected the transfer before its two-second timeout"
        );
        pipe
    });
    let request = connection.await_selection_notify();
    assert_eq!(request.requestor(), window);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), text_atom);
    assert_eq!(request.property(), x::ATOM_NONE);
}

#[test]
fn reusing_a_pending_clipboard_property_refuses_the_older_request() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);
    f.map_as_toplevel(&mut connection, window);
    let offer = vec![testwl::PasteData {
        mime_type: "text/plain".into(),
        data: b"superseded test payload".to_vec(),
    }];

    f.testwl.create_offer(Clipboard, offer);
    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let dest1_atom = connection
        .get_reply(&x::InternAtom {
            name: b"dest_superseded",
            only_if_exists: false,
        })
        .atom();

    let text_atom = connection
        .get_reply(&x::InternAtom {
            name: b"text/plain",
            only_if_exists: false,
        })
        .atom();

    for _ in 0..2 {
        connection
            .send_and_check_request(&x::ConvertSelection {
                requestor: window,
                selection: connection.atoms.clipboard,
                target: text_atom,
                property: dest1_atom,
                time: x::CURRENT_TIME,
            })
            .unwrap();
    }

    f.wait_and_dispatch();

    let first = connection.await_selection_notify();
    assert_eq!(first.requestor(), window);
    assert_eq!(first.selection(), connection.atoms.clipboard);
    assert_eq!(first.property(), x::ATOM_NONE);

    let second = connection.await_selection_notify();
    assert_eq!(second.requestor(), window);
    assert_eq!(second.selection(), connection.atoms.clipboard);
    assert_eq!(second.property(), dest1_atom);

    let val: Vec<u8> = connection
        .get_reply(&x::GetProperty {
            delete: true,
            window,
            property: dest1_atom,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 20,
        })
        .value()
        .to_vec();
    assert_eq!(val, b"superseded test payload");
}

#[test]
fn obsolete_client_property_none() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    connection.get_selection_owner_change_events(true, window);
    f.map_as_toplevel(&mut connection, window);
    let offer = vec![testwl::PasteData {
        mime_type: "text/plain".into(),
        data: b"obsolete client data".to_vec(),
    }];

    f.testwl.create_offer(Clipboard, offer);
    connection.await_selection_owner_change();
    connection.verify_clipboard_owner(connection.wm_window);
    connection.get_selection_owner_change_events(false, window);

    let text_atom = connection
        .get_reply(&x::InternAtom {
            name: b"text/plain",
            only_if_exists: false,
        })
        .atom();

    connection
        .send_and_check_request(&x::ConvertSelection {
            requestor: window,
            selection: connection.atoms.clipboard,
            target: text_atom,
            property: x::ATOM_NONE,
            time: x::CURRENT_TIME,
        })
        .unwrap();

    f.wait_and_dispatch();
    let request = connection.await_selection_notify();
    assert_eq!(request.requestor(), window);
    assert_eq!(request.selection(), connection.atoms.clipboard);
    assert_eq!(request.target(), text_atom);
    assert_eq!(request.property(), text_atom);

    let val: Vec<u8> = connection
        .get_reply(&x::GetProperty {
            delete: true,
            window,
            property: text_atom,
            r#type: x::ATOM_ANY,
            long_offset: 0,
            long_length: 10,
        })
        .value()
        .to_vec();
    assert_eq!(val, b"obsolete client data");
}

#[test]
fn clipboard_notifies_matching_requests_in_request_order() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    f.map_as_toplevel(&mut connection, window);
    connection.get_selection_owner_change_events(true, window);
    f.testwl.create_offer(
        Clipboard,
        vec![testwl::PasteData {
            mime_type: "text/plain".into(),
            data: b"second".to_vec(),
        }],
    );
    let time = connection.await_selection_owner_change().timestamp();
    connection.get_selection_owner_change_events(false, window);
    let intern = |name: &[u8]| {
        connection
            .get_reply(&x::InternAtom {
                name,
                only_if_exists: false,
            })
            .atom()
    };
    let target = intern(b"text/plain");
    let first = intern(b"first_clipboard_reply");
    let second = intern(b"second_clipboard_reply");
    let request = |property| {
        connection
            .send_and_check_request(&x::ConvertSelection {
                requestor: window,
                selection: connection.atoms.clipboard,
                target,
                property,
                time,
            })
            .unwrap();
    };
    let held = f.testwl.hold_next_offer_pipe();
    request(first);
    f.wait_and_dispatch();
    let pipe = held.try_recv().expect("first conversion was not requested");
    request(second);
    f.wait_and_dispatch();
    let mut pollfd = [connection.pollfd.clone()];
    assert_eq!(
        poll(&mut pollfd, Some(&timespec_from_millis(150))).unwrap(),
        0
    );
    std::io::PipeWriter::from(pipe).write_all(b"first").unwrap();

    assert_eq!(connection.await_selection_notify().property(), first);
    assert_eq!(connection.await_selection_notify().property(), second);
    for (property, expected) in [(first, b"first".as_slice()), (second, b"second".as_slice())] {
        let data = connection.get_reply(&x::GetProperty {
            delete: true,
            window,
            property,
            r#type: target,
            long_offset: 0,
            long_length: 16,
        });
        assert_eq!(data.value::<u8>(), expected);
    }
}

fn x11_clipboard() -> (Fixture, Connection, x::Window, testwl::SurfaceId) {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);
    let window = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, window);
    connection.set_selection_owner(window, connection.atoms.clipboard);
    let targets = connection.await_selection_request();
    connection.set_property(
        targets.requestor(),
        x::ATOM_ATOM,
        targets.property(),
        &[connection.atoms.mime1],
    );
    connection.send_selection_notify(&targets);
    f.wait_and_dispatch();
    (f, connection, window, surface)
}

#[test]
fn slow_wayland_clipboard_reader_does_not_block_window_configure() {
    use std::io::Read;

    let (mut f, mut connection, window, surface) = x11_clipboard();
    let reader = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    let capacity = rustix::pipe::fcntl_setpipe_size(&reader, 4096).unwrap();
    let request = connection.await_selection_request();
    assert_eq!(request.target(), connection.atoms.mime1);
    let payload = vec![b'w'; capacity + 1];
    connection.set_property(
        request.requestor(),
        connection.atoms.mime1,
        request.property(),
        &payload,
    );
    connection.send_selection_notify(&request);
    // Leave the pipe full while the compositor configures an unrelated window.
    connection
        .send_and_check_request(&x::ChangeWindowAttributes {
            window,
            value_list: &[x::Cw::EventMask(x::EventMask::STRUCTURE_NOTIFY)],
        })
        .unwrap();
    f.testwl
        .configure_toplevel(surface, 140, 95, vec![xdg_toplevel::State::Activated]);
    f.testwl.dispatch();
    let xcb::Event::X(x::Event::ConfigureNotify(event)) = connection.await_event() else {
        panic!("expected X11 window configure while the clipboard reader is paused");
    };
    assert_eq!(
        (event.window(), event.width(), event.height()),
        (window, 140, 95)
    );
    let mut received = Vec::new();
    std::fs::File::from(reader)
        .read_to_end(&mut received)
        .unwrap();
    assert_eq!(received, payload);
}

#[test]
fn late_x11_clipboard_refusal_after_timeout() {
    check_late_x11_clipboard_reply(false);
}

#[test]
fn late_x11_clipboard_data_after_timeout() {
    check_late_x11_clipboard_reply(true);
}

fn check_late_x11_clipboard_reply(data: bool) {
    use std::io::Read;

    let (mut f, mut connection, _, _) = x11_clipboard();
    let first = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    let old = connection.await_selection_request();
    let second = f.testwl.request_selection_pipe(Clipboard, "text/plain");

    let mut fds = [PollFd::new(&first, PollFlags::IN)];
    assert_eq!(
        poll(&mut fds, Some(&timespec_from_millis(4000))).unwrap(),
        1
    );
    assert!(fds[0].revents().contains(PollFlags::HUP));
    let current = connection.await_selection_request();
    assert_eq!(current.target(), old.target());
    assert_eq!(current.selection(), old.selection());

    // Both conversions use the same target and selection timestamp.
    let stale = if data {
        connection.send_and_check_request(&x::ChangeProperty {
            mode: x::PropMode::Replace,
            window: old.requestor(),
            property: old.property(),
            r#type: old.target(),
            data: b"old",
        })
    } else {
        connection.send_and_check_request(&x::SendEvent {
            propagate: false,
            destination: x::SendEventDest::Window(old.requestor()),
            event_mask: x::EventMask::empty(),
            event: &x::SelectionNotifyEvent::new(
                old.time(),
                old.requestor(),
                old.selection(),
                old.target(),
                x::ATOM_NONE,
            ),
        })
    };
    if data && stale.is_ok() {
        connection.send_selection_notify(&old);
    }
    f.wait_and_dispatch();
    connection.set_property(
        current.requestor(),
        current.target(),
        current.property(),
        b"new",
    );
    connection.send_selection_notify(&current);
    let mut received = Vec::new();
    std::fs::File::from(second)
        .read_to_end(&mut received)
        .unwrap();
    assert_eq!(received, b"new");
    assert!(matches!(
        stale,
        Err(xcb::ProtocolError::X(x::Error::Window(_), _))
    ));
}

fn replace_x11_clipboard(f: &mut Fixture) -> Connection {
    let mut replacement = Connection::new(&f.display);
    let window = replacement.new_window(replacement.root, 0, 0, 20, 20, false);
    replacement.set_selection_owner(window, replacement.atoms.clipboard);
    let targets = replacement.await_selection_request();
    assert_eq!(targets.target(), replacement.atoms.targets);
    replacement.set_property(
        targets.requestor(),
        x::ATOM_ATOM,
        targets.property(),
        &[replacement.atoms.mime2],
    );
    replacement.send_selection_notify(&targets);
    f.wait_and_dispatch();
    assert_eq!(f.testwl.source_mimes(Clipboard), ["blah/blah"]);
    replacement
}

#[test]
fn buffered_x11_clipboard_survives_owner_change() {
    check_buffered_x11_clipboard(false);
}

#[test]
fn buffered_x11_clipboard_survives_wayland_offer() {
    check_buffered_x11_clipboard(true);
}

fn check_buffered_x11_clipboard(wayland: bool) {
    use std::io::Read;

    let (mut f, mut connection, _, _) = x11_clipboard();
    let reader = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    let capacity = rustix::pipe::fcntl_setpipe_size(&reader, 4096).unwrap();
    let request = connection.await_selection_request();
    let payload = vec![b'x'; capacity + 1];
    connection.set_property(
        request.requestor(),
        request.target(),
        request.property(),
        &payload,
    );
    connection.send_selection_notify(&request);
    let mut fds = [PollFd::new(&reader, PollFlags::IN)];
    assert_eq!(
        poll(&mut fds, Some(&timespec_from_millis(1000))).unwrap(),
        1
    );
    assert!(fds[0].revents().contains(PollFlags::IN));

    let _replacement = if wayland {
        f.testwl.create_offer(
            Clipboard,
            vec![testwl::PasteData {
                mime_type: "text/plain".into(),
                data: b"new".to_vec(),
            }],
        );
        f.wait_and_dispatch();
        connection.verify_clipboard_owner(connection.wm_window);
        None
    } else {
        Some(replace_x11_clipboard(&mut f))
    };
    let mut received = Vec::new();
    std::fs::File::from(reader)
        .read_to_end(&mut received)
        .unwrap();
    assert_eq!(received.len(), payload.len());
    assert_eq!(received, payload);
}

fn start_x11_incr(
    f: &mut Fixture,
    connection: &mut Connection,
) -> (OwnedFd, x::SelectionRequestEvent) {
    let reader = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    let request = connection.await_selection_request();
    let property = request.property();
    let requestor = request.requestor();
    connection.get_property_change_events(requestor);
    connection.set_property(requestor, connection.atoms.incr, property, &[6u32]);
    connection.send_selection_notify(&request);
    assert_eq!(
        connection.await_property_notify().state(),
        x::Property::NewValue
    );
    assert_eq!(
        connection.await_property_notify().state(),
        x::Property::Delete
    );
    (reader, request)
}

#[test]
fn closed_reader_unblocks_next_x11_conversion_during_incr() {
    use std::io::Read;

    let (mut f, mut connection, _, _) = x11_clipboard();
    let (reader, previous) = start_x11_incr(&mut f, &mut connection);
    let next = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    drop(reader);
    assert_eq!(
        poll(
            &mut [connection.pollfd.clone()],
            Some(&timespec_from_millis(1000))
        )
        .unwrap(),
        1,
        "closing the first pipe should release the selection queue"
    );
    let request = connection.await_selection_request();
    assert_ne!(request.requestor(), previous.requestor());
    connection.set_property(
        request.requestor(),
        request.target(),
        request.property(),
        b"next",
    );
    connection.send_selection_notify(&request);
    let mut received = Vec::new();
    std::fs::File::from(next)
        .read_to_end(&mut received)
        .unwrap();
    assert_eq!(received, b"next");
}

#[test]
fn incr_x11_clipboard_survives_owner_change() {
    use std::io::Read;

    let (mut f, mut connection, window, _) = x11_clipboard();
    let (reader, request) = start_x11_incr(&mut f, &mut connection);
    let property = request.property();
    let requestor = request.requestor();

    let _replacement = replace_x11_clipboard(&mut f);
    let xcb::Event::X(x::Event::SelectionClear(event)) = connection.await_event() else {
        panic!("expected SelectionClear");
    };
    assert_eq!(event.owner(), window);
    for data in [b"old".as_slice(), b"est", b""] {
        connection.set_property(requestor, request.target(), property, data);
        assert_eq!(
            connection.await_property_notify().state(),
            x::Property::NewValue
        );
        let ack = connection.await_property_notify();
        assert_eq!(ack.atom(), property);
        assert_eq!(ack.state(), x::Property::Delete);
    }
    let mut received = Vec::new();
    std::fs::File::from(reader)
        .read_to_end(&mut received)
        .unwrap();
    assert_eq!(received, b"oldest");
}

#[test]
fn x11_owner_change_queued_behind_a_refusal() {
    let (mut f, mut connection, _, _) = x11_clipboard();
    let first = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    let request = connection.await_selection_request();
    let second = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    f.wait_and_dispatch();
    let mut replacement = Connection::new(&f.display);
    let new_owner = replacement.new_window(replacement.root, 0, 0, 20, 20, false);

    // Let the server queue both events before the WM can submit another conversion.
    replacement.send_request(&x::GrabServer {});
    replacement.send_request(&x::SendEvent {
        propagate: false,
        destination: x::SendEventDest::Window(request.requestor()),
        event_mask: x::EventMask::empty(),
        event: &x::SelectionNotifyEvent::new(
            request.time(),
            request.requestor(),
            request.selection(),
            request.target(),
            x::ATOM_NONE,
        ),
    });
    replacement.send_request(&x::SetSelectionOwner {
        owner: new_owner,
        selection: request.selection(),
        time: x::CURRENT_TIME,
    });
    replacement.send_request(&x::UngrabServer {});
    replacement.flush().unwrap();
    assert_eq!(
        replacement.await_selection_request().target(),
        connection.atoms.targets
    );
    for reader in [&first, &second] {
        let mut fds = [PollFd::new(reader, PollFlags::IN)];
        assert_eq!(poll(&mut fds, Some(&timespec_from_millis(500))).unwrap(), 1);
        assert!(fds[0].revents().contains(PollFlags::HUP));
    }
}

#[test]
fn queued_x11_clipboard_requests_do_not_follow_the_owner() {
    use std::io::Read;

    let (mut f, mut connection, _, _) = x11_clipboard();
    let active = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    let request = connection.await_selection_request();
    let queued = f.testwl.request_selection_pipe(Clipboard, "text/plain");
    f.wait_and_dispatch();
    let mut replacement = replace_x11_clipboard(&mut f);
    let mut fds = [PollFd::new(&queued, PollFlags::IN)];
    assert_eq!(poll(&mut fds, Some(&timespec_from_millis(500))).unwrap(), 1);
    assert!(fds[0].revents().contains(PollFlags::HUP));

    let current = f.testwl.request_selection_pipe(Clipboard, "blah/blah");
    connection.set_property(
        request.requestor(),
        request.target(),
        request.property(),
        b"old",
    );
    connection.send_selection_notify(&request);
    let mut received = Vec::new();
    std::fs::File::from(active)
        .read_to_end(&mut received)
        .unwrap();
    assert_eq!(received, b"old");

    let request = replacement.await_selection_request();
    assert_eq!(request.target(), replacement.atoms.mime2);
    replacement.set_property(
        request.requestor(),
        request.target(),
        request.property(),
        b"new",
    );
    replacement.send_selection_notify(&request);
    received.clear();
    std::fs::File::from(current)
        .read_to_end(&mut received)
        .unwrap();
    assert_eq!(received, b"new");
}

#[test]
fn x11_clipboard_offers_more_than_twenty_targets() {
    let (mut f, mut connection, window, _) = x11_clipboard();
    connection.set_selection_owner(window, connection.atoms.clipboard);
    let request = connection.await_selection_request();
    let targets: Vec<_> = (0..24)
        .map(|i| {
            connection
                .get_reply(&x::InternAtom {
                    name: format!("application/x-format-{i}").as_bytes(),
                    only_if_exists: false,
                })
                .atom()
        })
        .collect();
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        &targets,
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();
    assert_eq!(f.testwl.source_mimes(Clipboard).len(), targets.len());
}

#[test]
fn malformed_x11_targets_do_not_break_later_offers() {
    let (mut f, mut connection, window, _) = x11_clipboard();
    connection.set_selection_owner(window, connection.atoms.clipboard);
    let request = connection.await_selection_request();
    connection.set_property(
        request.requestor(),
        x::ATOM_ATOM,
        request.property(),
        b"bad",
    );
    connection.send_selection_notify(&request);
    f.wait_and_dispatch();
    replace_x11_clipboard(&mut f);
}

#[test]
fn client_maximize() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let win_toplevel = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, win_toplevel);

    let set_maximized = |f: &mut Fixture, action: SetState| {
        connection.send_client_message(&x::ClientMessageEvent::new(
            win_toplevel,
            connection.atoms.net_wm_state,
            x::ClientMessageData::Data32([
                action as u32,
                connection.atoms.maximized_vert.resource_id(),
                connection.atoms.maximized_horz.resource_id(),
                0,
                0,
            ]),
        ));
        f.wait_and_dispatch();

        let maximized = f
            .testwl
            .get_surface_data(surface)
            .unwrap()
            .toplevel()
            .states
            .contains(&xdg_toplevel::State::Maximized);

        // The compositor's answer has to make it back onto _NET_WM_STATE, or the client
        // will keep drawing itself (titlebar buttons included) as if it were unmaximized.
        let reply = connection.get_reply(&x::GetProperty {
            delete: false,
            window: win_toplevel,
            property: connection.atoms.net_wm_state,
            r#type: x::ATOM_ATOM,
            long_offset: 0,
            long_length: 8,
        });
        let states = reply.value::<x::Atom>();
        assert_eq!(
            states.contains(&connection.atoms.maximized_vert),
            maximized,
            "_NET_WM_STATE ({states:?}) disagrees with the toplevel state"
        );
        assert_eq!(
            states.contains(&connection.atoms.maximized_horz),
            maximized,
            "_NET_WM_STATE ({states:?}) disagrees with the toplevel state"
        );

        maximized
    };

    assert!(set_maximized(&mut f, SetState::Add));
    assert!(!set_maximized(&mut f, SetState::Remove));
    assert!(set_maximized(&mut f, SetState::Toggle));
    assert!(!set_maximized(&mut f, SetState::Toggle));
}

#[test]
fn client_minimize() {
    let mut f = Fixture::new();
    let mut connection = Connection::new(&f.display);

    let win_toplevel = connection.new_window(connection.root, 0, 0, 20, 20, false);
    let surface = f.map_as_toplevel(&mut connection, win_toplevel);
    assert!(!f.testwl.get_surface_data(surface).unwrap().minimized);

    // This is what XIconifyWindow sends.
    connection.send_client_message(&x::ClientMessageEvent::new(
        win_toplevel,
        connection.atoms.wm_change_state,
        x::ClientMessageData::Data32([WmState::Iconic as u32, 0, 0, 0, 0]),
    ));

    f.wait_and_dispatch();
    assert!(f.testwl.get_surface_data(surface).unwrap().minimized);
}

#[test]
fn popup_parent_frame_survives_mixed_output_enter() {
    let mut f = Fixture::new_preset(|wl| wl.enable_fractional_scale());
    f.testwl.enable_xdg_output_manager();
    f.create_output(2160, 0);
    let left = f.create_output(0, 720);
    let right = f.create_output(3440, 720);
    f.set_fractional_output_scale(&right, 1.5);
    let mut conn = Connection::new(&f.display);
    let root = conn.new_window(conn.root, 0, 0, 2961, 1852, false);
    let root_id = f.map_as_toplevel(&mut conn, root);
    f.testwl.move_surface_to_output(root_id, &left);
    f.testwl
        .get_surface_data(root_id)
        .unwrap()
        .fractional
        .as_ref()
        .unwrap()
        .preferred_scale(180);
    f.wait_and_dispatch();
    let first = conn.new_window(conn.root, 241, 748, 800, 1412, true);
    let first_id = f.map_as_popup(&mut conn, first);
    f.testwl.move_surface_to_output(first_id, &right);
    f.wait_and_dispatch();
    let a = conn.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(first),
    });
    assert_eq!((a.x(), a.y(), a.width(), a.height()), (241, 748, 800, 1412));
    let next_x = (a.x() as i32 + a.width() as i32).min(3440 - 800) as i16;
    let second = conn.new_window(conn.root, next_x, 798, 800, 1317, true);
    let second_id = f.map_as_popup(&mut conn, second);
    f.testwl.move_surface_to_output(second_id, &right);
    f.wait_and_dispatch();
    let b = conn.get_reply(&x::GetGeometry {
        drawable: x::Drawable::Window(second),
    });
    assert!((b.x() as i32 - a.x() as i32 - a.width() as i32).abs() <= 2);
    assert_eq!(conn.get_xsettings().data["Xft/DPI"].value, 96 * 1024);
}
