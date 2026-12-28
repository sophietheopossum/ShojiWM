//! A real xdg-toplevel client talking to an in-process smithay server over a
//! socket pair, for presentation tests that need genuine `wl_surface` state.
#![cfg(test)]

use std::{collections::HashMap, fs::File, os::fd::AsFd, os::unix::net::UnixStream, sync::Arc};

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    desktop::{LayerSurface, PopupKind, PopupManager, Window},
    reexports::rustix::fs::{MemfdFlags, memfd_create},
    utils::Serial,
    wayland::{
        buffer::BufferHandler,
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        shell::wlr_layer::{self, WlrLayerShellHandler, WlrLayerShellState},
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
        },
        shm::{ShmHandler, ShmState},
    },
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool,
        wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::wp::alpha_modifier::v1::client::{
    wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1, wp_alpha_modifier_v1::WpAlphaModifierV1,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
};
use wayland_server::{Client, Display, Resource, backend::ClientData, protocol as server};

pub(crate) struct TestClient {
    display: Display<Server>,
    server: Server,
    connection: Connection,
    queue: EventQueue<ClientState>,
    client: ClientState,
    registry: wl_registry::WlRegistry,
    surface: Option<wl_surface::WlSurface>,
    xdg: Option<xdg_surface::XdgSurface>,
    buffer: Option<wl_buffer::WlBuffer>,
}

impl TestClient {
    pub(crate) fn new() -> Self {
        // A socket pair keeps the real protocol exchange independent of the
        // desktop's display and IPC namespace.
        let display = Display::new().unwrap();
        let mut handle = display.handle();
        let server = Server {
            compositor: CompositorState::new::<Server>(&handle),
            shell: XdgShellState::new::<Server>(&handle),
            layer_shell: WlrLayerShellState::new::<Server>(&handle),
            shm: ShmState::new::<Server>(&handle, []),
            window: None,
            layers: Vec::new(),
            popups: PopupManager::default(),
        };
        smithay::wayland::alpha_modifier::AlphaModifierState::new::<Server>(&handle);
        smithay::wayland::viewporter::ViewporterState::new::<Server>(&handle);
        let (server_socket, client_socket) = UnixStream::pair().unwrap();
        handle
            .insert_client(server_socket, Arc::new(ServerClient::default()))
            .unwrap();
        let connection = Connection::from_socket(client_socket).unwrap();
        let queue = connection.new_event_queue();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let mut test = Self {
            display,
            server,
            connection,
            queue,
            client: ClientState::default(),
            registry: registry.clone(),
            surface: None,
            xdg: None,
            buffer: None,
        };
        test.sync();
        let globals = &test.client.globals;
        let compositor = registry.bind::<wl_compositor::WlCompositor, _, _>(
            globals["wl_compositor"],
            1,
            &qh,
            (),
        );
        let shell =
            registry.bind::<xdg_wm_base::XdgWmBase, _, _>(globals["xdg_wm_base"], 1, &qh, ());
        let shm = registry.bind::<wl_shm::WlShm, _, _>(globals["wl_shm"], 1, &qh, ());
        let surface = compositor.create_surface(&qh, ());
        let xdg = shell.get_xdg_surface(&surface, &qh, ());
        let _toplevel = xdg.get_toplevel(&qh, ());
        surface.commit();
        test.sync();

        let file = File::from(memfd_create(c"presentation-test", MemfdFlags::CLOEXEC).unwrap());
        file.set_len(100 * 100 * 4).unwrap();
        let pool = shm.create_pool(file.as_fd(), 100 * 100 * 4, &qh, ());
        let buffer = pool.create_buffer(0, 100, 100, 400, wl_shm::Format::Argb8888, &qh, ());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        test.sync();
        assert_eq!(test.window().bbox().size, (100, 100).into());
        test.surface = Some(surface);
        test.xdg = Some(xdg);
        test.buffer = Some(buffer);
        test
    }

    /// Adds a subsurface with a buffer of its own.
    pub(crate) fn add_subsurface(&mut self) {
        let qh = self.queue.handle();
        let globals = &self.client.globals;
        let compositor = self.registry.bind::<wl_compositor::WlCompositor, _, _>(
            globals["wl_compositor"],
            1,
            &qh,
            (),
        );
        let subcompositor = self
            .registry
            .bind::<wl_subcompositor::WlSubcompositor, _, _>(
                globals["wl_subcompositor"],
                1,
                &qh,
                (),
            );
        let surface = compositor.create_surface(&qh, ());
        let parent = self.surface.as_ref().unwrap();
        let _subsurface = subcompositor.get_subsurface(&surface, parent, &qh, ());
        surface.attach(self.buffer.as_ref(), 0, 0);
        surface.commit();
        parent.commit();
        self.sync();
    }

    /// Another global of the server's, for requests this client has no method for.
    pub(crate) fn bind<I>(&self) -> I
    where
        I: wayland_client::Proxy + 'static,
        ClientState: Dispatch<I, ()>,
    {
        let name = self.client.globals[I::interface().name];
        self.registry.bind(name, 1, &self.queue.handle(), ())
    }

    /// The toplevel's surfaces and its buffer, and the queue to make more objects on.
    pub(crate) fn toplevel(
        &self,
    ) -> (
        &wl_surface::WlSurface,
        &xdg_surface::XdgSurface,
        &wl_buffer::WlBuffer,
        QueueHandle<ClientState>,
    ) {
        (
            self.surface.as_ref().unwrap(),
            self.xdg.as_ref().unwrap(),
            self.buffer.as_ref().unwrap(),
            self.queue.handle(),
        )
    }

    /// Adds a layer surface, not drawn yet.
    pub(crate) fn add_layer(&mut self) {
        let qh = self.queue.handle();
        let globals = &self.client.globals;
        let compositor = self.registry.bind::<wl_compositor::WlCompositor, _, _>(
            globals["wl_compositor"],
            1,
            &qh,
            (),
        );
        let shell = self.registry.bind::<ZwlrLayerShellV1, _, _>(
            globals["zwlr_layer_shell_v1"],
            1,
            &qh,
            (),
        );
        let surface = compositor.create_surface(&qh, ());
        let layer = zwlr_layer_shell_v1::Layer::Top;
        shell.get_layer_surface(&surface, None, layer, "test".into(), &qh, ());
        self.sync();
    }

    /// Opens a popup on the toplevel.
    pub(crate) fn open_popup(&mut self) -> xdg_popup::XdgPopup {
        let qh = self.queue.handle();
        let globals = &self.client.globals;
        let compositor = self.registry.bind::<wl_compositor::WlCompositor, _, _>(
            globals["wl_compositor"],
            1,
            &qh,
            (),
        );
        let shell =
            self.registry
                .bind::<xdg_wm_base::XdgWmBase, _, _>(globals["xdg_wm_base"], 1, &qh, ());
        let positioner = shell.create_positioner(&qh, ());
        positioner.set_size(10, 10);
        positioner.set_anchor_rect(0, 0, 1, 1);
        let surface = compositor.create_surface(&qh, ());
        let xdg = shell.get_xdg_surface(&surface, &qh, ());
        let popup = xdg.get_popup(self.xdg.as_ref(), &positioner, &qh, ());
        surface.commit();
        self.sync();
        popup
    }

    pub(crate) fn close_popup(&mut self, popup: xdg_popup::XdgPopup) {
        popup.destroy();
        self.sync();
        self.server.popups.cleanup();
    }

    pub(crate) fn layers(&self) -> &[LayerSurface] {
        &self.server.layers
    }

    /// Ends the client from the server's side. Nothing can be asked of it after this.
    pub(crate) fn kill(&self) {
        let window = self.window();
        let client = window.toplevel().unwrap().wl_surface().client().unwrap();
        let error = wayland_server::backend::protocol::ProtocolError {
            code: 0,
            object_id: 1,
            object_interface: "wl_display".into(),
            message: "end of the test".into(),
        };
        client.kill(&self.display.handle(), error);
    }

    /// Takes the toplevel's own buffer away.
    pub(crate) fn detach_buffer(&mut self) {
        let surface = self.surface.as_ref().unwrap();
        surface.attach(None, 0, 0);
        surface.commit();
        self.sync();
    }

    /// Sets the toplevel's `wp_alpha_modifier_v1` multiplier and commits it.
    pub(crate) fn set_alpha_multiplier(&mut self, multiplier: f32) {
        let qh = self.queue.handle();
        let manager = self.registry.bind::<WpAlphaModifierV1, _, _>(
            self.client.globals["wp_alpha_modifier_v1"],
            1,
            &qh,
            (),
        );
        let surface = self.surface.as_ref().unwrap();
        let modifier = manager.get_surface(surface, &qh, ());
        modifier.set_multiplier((f64::from(multiplier) * f64::from(u32::MAX)).round() as u32);
        surface.commit();
        self.sync();
    }

    pub(crate) fn window(&self) -> Window {
        self.server.window.as_ref().unwrap().clone()
    }

    /// Has the server handle what was asked of it.
    pub(crate) fn sync(&mut self) {
        self.connection.display().sync(&self.queue.handle(), ());
        self.connection.flush().unwrap();
        self.display.dispatch_clients(&mut self.server).unwrap();
        self.display.flush_clients().unwrap();
        self.queue.prepare_read().unwrap().read().unwrap();
        self.queue.dispatch_pending(&mut self.client).unwrap();
    }
}

struct Server {
    compositor: CompositorState,
    shell: XdgShellState,
    layer_shell: WlrLayerShellState,
    shm: ShmState,
    window: Option<Window>,
    layers: Vec<LayerSurface>,
    popups: PopupManager,
}

#[derive(Default)]
struct ServerClient(CompositorClientState);
impl ClientData for ServerClient {}

impl CompositorHandler for Server {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ServerClient>().unwrap().0
    }
    fn commit(&mut self, surface: &server::wl_surface::WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.popups.commit(surface);
        if let Some(window) = &self.window {
            window.on_commit();
        }
    }
}
impl BufferHandler for Server {
    fn buffer_destroyed(&mut self, _: &server::wl_buffer::WlBuffer) {}
}
impl ShmHandler for Server {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}
impl XdgShellHandler for Server {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.shell
    }
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        surface.send_configure();
        self.window = Some(Window::new_wayland_window(surface));
    }
    fn new_popup(&mut self, popup: PopupSurface, _: PositionerState) {
        self.popups.track_popup(PopupKind::Xdg(popup)).unwrap();
    }
    fn grab(&mut self, _: PopupSurface, _: server::wl_seat::WlSeat, _: Serial) {}
    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
}
impl WlrLayerShellHandler for Server {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell
    }
    fn new_layer_surface(
        &mut self,
        surface: wlr_layer::LayerSurface,
        _: Option<server::wl_output::WlOutput>,
        _: wlr_layer::Layer,
        namespace: String,
    ) {
        self.layers.push(LayerSurface::new(surface, namespace));
    }
}
smithay::delegate_dispatch2!(Server);

#[derive(Default)]
pub(crate) struct ClientState {
    globals: HashMap<String, u32>,
}
impl Dispatch<wl_registry::WlRegistry, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            state.globals.insert(interface, name);
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for ClientState {
    fn event(
        _: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
        }
    }
}
wayland_client::delegate_noop!(ClientState: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(ClientState: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(ClientState: ignore wl_subcompositor::WlSubcompositor);
wayland_client::delegate_noop!(ClientState: ignore wl_subsurface::WlSubsurface);
wayland_client::delegate_noop!(ClientState: ignore wl_callback::WlCallback);
wayland_client::delegate_noop!(ClientState: ignore wl_region::WlRegion);
wayland_client::delegate_noop!(ClientState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(ClientState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(ClientState: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(ClientState: ignore xdg_wm_base::XdgWmBase);
wayland_client::delegate_noop!(ClientState: ignore xdg_toplevel::XdgToplevel);
wayland_client::delegate_noop!(ClientState: ignore xdg_positioner::XdgPositioner);
wayland_client::delegate_noop!(ClientState: ignore xdg_popup::XdgPopup);
wayland_client::delegate_noop!(ClientState: ignore ZwlrLayerShellV1);
wayland_client::delegate_noop!(ClientState: ignore ZwlrLayerSurfaceV1);
wayland_client::delegate_noop!(ClientState: ignore WpViewporter);
wayland_client::delegate_noop!(ClientState: ignore WpViewport);
wayland_client::delegate_noop!(ClientState: ignore WpAlphaModifierV1);
wayland_client::delegate_noop!(ClientState: ignore WpAlphaModifierSurfaceV1);
