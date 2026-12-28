//! Wayland layer-shell host: one background surface per output, namespace
//! `loon:blood-wallpaper`. Raw wayland-client dispatch; sizes arrive via
//! layer-surface configure events.

use wayland_client::protocol::wl_compositor::{WlCompositor, Event as WlCompositorEvent};
use wayland_client::protocol::wl_output::{Event as WlOutputEvent, WlOutput};
use wayland_client::protocol::wl_registry::{Event as WlRegistryEvent, WlRegistry};
use wayland_client::protocol::wl_surface::{Event as WlSurfaceEvent, WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{Event as ZwlrLayerShellV1Event, Layer, ZwlrLayerShellV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{Anchor, Event as ZwlrLayerSurfaceV1Event, KeyboardInteractivity, ZwlrLayerSurfaceV1};

pub const NAMESPACE: &str = "loon:blood-wallpaper";

/// Namespace override per instance (`HYPEREMIA_NAMESPACE`): lets a second
/// daemon instance (e.g. animated video in the Background layer) coexist
/// with the static-backdrop one under a different layer-shell namespace,
/// so compositor layer-rules can tell them apart.
pub fn namespace() -> String {
    std::env::var("HYPEREMIA_NAMESPACE").unwrap_or_else(|_| NAMESPACE.to_string())
}

pub struct OutputSlot {
    pub name: String,
    pub output: Option<WlOutput>,
    pub surface: Option<WlSurface>,
    pub layer_surface: Option<ZwlrLayerSurfaceV1>,
    pub configured_size: (u32, u32),
    pub configured: bool,
    pub dirty_size: bool,
}

impl OutputSlot {
    fn new(output: WlOutput) -> Self {
        OutputSlot { name: String::new(), output: Some(output), surface: None, layer_surface: None, configured_size: (0, 0), configured: false, dirty_size: false }
    }
}

pub struct HostState {
    pub compositor: Option<WlCompositor>,
    pub layer_shell: Option<ZwlrLayerShellV1>,
    pub outputs: Vec<OutputSlot>,
}

impl HostState {
    fn slot_index_by_output(&self, output: &WlOutput) -> Option<usize> {
        self.outputs.iter().position(|s| s.output.as_ref().map(|o| o.id().protocol_id()) == Some(output.id().protocol_id()))
    }
    fn slot_index_by_layer(&self, layer: &ZwlrLayerSurfaceV1) -> Option<usize> {
        self.outputs.iter().position(|s| s.layer_surface.as_ref().map(|o| o.id().protocol_id()) == Some(layer.id().protocol_id()))
    }
}

impl Dispatch<WlRegistry, ()> for HostState {
    fn event(state: &mut Self, registry: &WlRegistry, event: WlRegistryEvent, _data: &(), _conn: &Connection, qh: &QueueHandle<Self>) {
        match event {
            WlRegistryEvent::Global { name, interface, version } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind::<WlCompositor, _, _>(name, version.min(6), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind::<ZwlrLayerShellV1, _, _>(name, version.min(4), qh, ()));
                }
                "wl_output" => {
                    let output = registry.bind::<WlOutput, _, _>(name, version.min(4), qh, ());
                    state.outputs.push(OutputSlot::new(output));
                }
                _ => {}
            },
            WlRegistryEvent::GlobalRemove { name } => {
                state.outputs.retain(|s| s.output.as_ref().map(|o| o.id().protocol_id()) != Some(name));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for HostState {
    fn event(state: &mut Self, output: &WlOutput, event: WlOutputEvent, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        let Some(idx) = state.slot_index_by_output(output) else { return };
        if let WlOutputEvent::Name { name } = event {
            state.outputs[idx].name = name;
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for HostState {
    fn event(state: &mut Self, layer: &ZwlrLayerSurfaceV1, event: ZwlrLayerSurfaceV1Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        let Some(idx) = state.slot_index_by_layer(layer) else { return };
        match event {
            ZwlrLayerSurfaceV1Event::Configure { serial, width, height } => {
                layer.ack_configure(serial);
                state.outputs[idx].configured_size = (width, height);
                state.outputs[idx].configured = true;
                state.outputs[idx].dirty_size = true;
            }
            ZwlrLayerSurfaceV1Event::Closed => {
                state.outputs[idx].layer_surface = None;
                state.outputs[idx].surface = None;
                state.outputs[idx].configured = false;
                state.outputs[idx].configured_size = (0, 0);
                state.outputs[idx].dirty_size = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCompositor, ()> for HostState {
    fn event(_state: &mut Self, _proxy: &WlCompositor, _event: WlCompositorEvent, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {}
}

impl Dispatch<ZwlrLayerShellV1, ()> for HostState {
    fn event(_state: &mut Self, _proxy: &ZwlrLayerShellV1, _event: ZwlrLayerShellV1Event, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {}
}

impl Dispatch<WlSurface, ()> for HostState {
    fn event(_state: &mut Self, _proxy: &WlSurface, _event: WlSurfaceEvent, _data: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {}
}

pub struct WaylandHost {
    pub connection: Connection,
    pub queue: EventQueue<HostState>,
    pub state: HostState,
}

impl WaylandHost {
    pub fn connect() -> Result<WaylandHost, String> {
        let connection = Connection::connect_to_env().map_err(|e| format!("wayland connect: {e}"))?;
        let mut queue = connection.new_event_queue::<HostState>();
        let qh = queue.handle();
        let display = connection.display();
        let _registry = display.get_registry(&qh, ());
        let mut state = HostState { compositor: None, layer_shell: None, outputs: Vec::new() };
        queue.roundtrip(&mut state).map_err(|e| format!("wayland roundtrip: {e}"))?;
        Ok(WaylandHost { connection, queue, state })
    }

    pub fn create_layer_surfaces(&mut self) -> Result<(), String> {
        let (Some(compositor), Some(layer_shell)) = (self.state.compositor.clone(), self.state.layer_shell.clone()) else {
            return Err("compositor or zwlr_layer_shell_v1 not available (is a layer-shell compositor running?)".into());
        };
        let qh = self.queue.handle();
        for slot in &mut self.state.outputs {
            if slot.surface.is_some() { continue; }
            let surface = compositor.create_surface(&qh, ());
            let Some(output) = slot.output.clone() else { continue };
            let layer_surface = layer_shell.get_layer_surface(&surface, Some(&output), Layer::Background, namespace(), &qh, ());
            layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
            // Ignore exclusive zones of panels/bars so the wallpaper fills the full output.
            layer_surface.set_exclusive_zone(-1);
            layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer_surface.set_size(0, 0);
            surface.commit();
            slot.surface = Some(surface);
            slot.layer_surface = Some(layer_surface);
            slot.configured = false;
            slot.configured_size = (0, 0);
        }
        Ok(())
    }

    /// True once the layer surface got its initial configure+ack and has a real size.
    pub fn is_slot_ready(slot: &OutputSlot) -> bool {
        slot.configured && slot.configured_size != (0, 0) && WaylandHost::surface_ptr(slot).is_some()
    }

    pub fn display_ptr(&self) -> usize {
        self.connection.backend().display_id().as_ptr() as usize
    }

    pub fn surface_ptr(slot: &OutputSlot) -> Option<usize> {
        slot.surface.as_ref().map(|s| s.id().as_ptr() as usize)
    }

    pub fn all_outputs_configured(&self) -> bool {
        self.state.outputs.iter().all(|o| o.configured && o.configured_size != (0, 0))
    }
}
