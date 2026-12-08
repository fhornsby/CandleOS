//! `ext-workspace-v1`: the desktops for the taskbar (and any pager).
//!
//! One workspace group spans every output, as all screens switch desktop
//! together. Each desktop can be activated and removed, and the group can
//! create new ones; requests take effect on `commit`. Privileged clients
//! only.

use std::collections::HashSet;

use smithay::{
    reexports::wayland_server::{
        Client, DataInit, DisplayHandle, GlobalDispatch, New, Resource, Weak,
        backend::{ClientId, GlobalId},
        protocol::wl_output::WlOutput,
    },
    wayland::{Dispatch2, GlobalDispatch2},
};
use tracing::debug;
use wayland_protocols::ext::workspace::v1::server::{
    ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1, GroupCapabilities},
    ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1, WorkspaceCapabilities},
    ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
};

use crate::state::{Candle, State};

const VERSION: u32 = 1;

pub struct WorkspaceManagerState {
    #[allow(dead_code)]
    global: GlobalId,
    instances: Vec<Instance>,
}

/// One bound manager and what it was told.
struct Instance {
    manager: ExtWorkspaceManagerV1,
    group: ExtWorkspaceGroupHandleV1,
    outputs: HashSet<Weak<WlOutput>>,
    /// Desktop id, its handle, and the name and state last sent.
    workspaces: Vec<(u32, ExtWorkspaceHandleV1, String, u32)>,
    pending: Vec<Pending>,
}

#[derive(Debug, Clone, Copy)]
enum Pending {
    Activate(u32),
    Remove(u32),
    Create,
}

pub struct ManagerGlobalData {
    filter: Box<dyn Fn(&Client) -> bool + Send + Sync>,
}

pub struct ManagerData;

pub struct GroupData {
    manager: ExtWorkspaceManagerV1,
}

pub struct WorkspaceData {
    manager: ExtWorkspaceManagerV1,
    id: u32,
}

impl WorkspaceManagerState {
    pub fn new<D, F>(dh: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<ExtWorkspaceManagerV1, ManagerGlobalData> + 'static,
        F: Fn(&Client) -> bool + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, ExtWorkspaceManagerV1, _>(
            VERSION,
            ManagerGlobalData { filter: Box::new(filter) },
        );
        Self { global, instances: Vec::new() }
    }
}

/// The client's `wl_output`s for every output in the layout.
fn client_outputs(candle: &Candle, client: &Client) -> HashSet<Weak<WlOutput>> {
    candle.space.outputs().flat_map(|o| o.client_outputs(client)).map(|o| o.downgrade()).collect()
}

fn state_bits(candle: &Candle, id: u32) -> u32 {
    if candle.workspaces.active_id() == id { ext_workspace_handle_v1::State::Active.bits() } else { 0 }
}

/// Tell every manager about changed desktops and outputs.
pub fn refresh(candle: &mut Candle) {
    let dh = candle.display_handle.clone();
    let mut instances = std::mem::take(&mut candle.workspace_manager_state.instances);
    for instance in &mut instances {
        sync_instance(candle, &dh, instance);
    }
    candle.workspace_manager_state.instances = instances;
}

fn sync_instance(candle: &Candle, dh: &DisplayHandle, instance: &mut Instance) {
    let Some(client) = instance.manager.client() else {
        return;
    };
    let mut changed = false;

    let outputs = client_outputs(candle, &client);
    for gone in instance.outputs.difference(&outputs) {
        if let Ok(output) = gone.upgrade() {
            instance.group.output_leave(&output);
            changed = true;
        }
    }
    for new in outputs.difference(&instance.outputs) {
        if let Ok(output) = new.upgrade() {
            instance.group.output_enter(&output);
            changed = true;
        }
    }
    instance.outputs = outputs;

    let ids = candle.workspaces.ids().to_vec();
    instance.workspaces.retain(|(id, handle, _, _)| {
        if ids.contains(id) {
            return true;
        }
        instance.group.workspace_leave(handle);
        handle.removed();
        changed = true;
        false
    });
    for (index, id) in ids.iter().copied().enumerate() {
        let name = candle.workspaces.name(index);
        let state = state_bits(candle, id);
        match instance.workspaces.iter_mut().find(|(i, _, _, _)| *i == id) {
            Some((_, handle, sent_name, sent_state)) => {
                if *sent_name != name {
                    handle.name(name.clone());
                    *sent_name = name;
                    changed = true;
                }
                if *sent_state != state {
                    handle.state(ext_workspace_handle_v1::State::from_bits_truncate(state));
                    *sent_state = state;
                    changed = true;
                }
            }
            None => {
                let Ok(handle) = client.create_resource::<ExtWorkspaceHandleV1, _, State>(
                    dh,
                    instance.manager.version(),
                    WorkspaceData { manager: instance.manager.clone(), id },
                ) else {
                    continue;
                };
                instance.manager.workspace(&handle);
                handle.id(id.to_string());
                handle.name(name.clone());
                handle.coordinates((index as u32).to_ne_bytes().to_vec());
                handle.state(ext_workspace_handle_v1::State::from_bits_truncate(state));
                handle.capabilities(WorkspaceCapabilities::Activate | WorkspaceCapabilities::Remove);
                instance.group.workspace_enter(&handle);
                instance.workspaces.push((id, handle, name, state));
                changed = true;
            }
        }
    }
    // Coordinates follow the order, which changes when one is removed.
    for (index, (_, handle, _, _)) in instance.workspaces.iter().enumerate() {
        handle.coordinates((index as u32).to_ne_bytes().to_vec());
    }
    if changed {
        instance.manager.done();
    }
}

impl GlobalDispatch2<ExtWorkspaceManagerV1, State> for ManagerGlobalData {
    fn bind(
        &self,
        state: &mut State,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ExtWorkspaceManagerV1>,
        data_init: &mut DataInit<'_, State>,
    ) {
        let manager = data_init.init(resource, ManagerData);
        let Ok(group) = client.create_resource::<ExtWorkspaceGroupHandleV1, _, State>(
            dh,
            manager.version(),
            GroupData { manager: manager.clone() },
        ) else {
            return;
        };
        manager.workspace_group(&group);
        group.capabilities(GroupCapabilities::CreateWorkspace);
        let mut instance =
            Instance { manager, group, outputs: HashSet::new(), workspaces: Vec::new(), pending: Vec::new() };
        let candle = &mut state.candle;
        sync_instance(candle, dh, &mut instance);
        // An empty update still ends with done.
        instance.manager.done();
        candle.workspace_manager_state.instances.push(instance);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl Dispatch2<ExtWorkspaceManagerV1, State> for ManagerData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        resource: &ExtWorkspaceManagerV1,
        request: ext_workspace_manager_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        let candle = &mut state.candle;
        match request {
            ext_workspace_manager_v1::Request::Commit => {
                let pending = candle
                    .workspace_manager_state
                    .instances
                    .iter_mut()
                    .find(|i| i.manager == *resource)
                    .map(|i| std::mem::take(&mut i.pending))
                    .unwrap_or_default();
                for request in pending {
                    debug!(?request, "Workspace request");
                    match request {
                        Pending::Activate(id) => {
                            if let Some(index) = candle.workspaces.index_of(id) {
                                crate::shell::workspaces::switch_to(candle, index);
                            }
                        }
                        Pending::Remove(id) => {
                            if let Some(index) = candle.workspaces.index_of(id) {
                                crate::shell::workspaces::remove(candle, index);
                            }
                        }
                        Pending::Create => crate::shell::workspaces::add(candle),
                    }
                }
            }
            ext_workspace_manager_v1::Request::Stop => {
                candle.workspace_manager_state.instances.retain(|i| i.manager != *resource);
                resource.finished();
            }
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut State, _client: ClientId, resource: &ExtWorkspaceManagerV1) {
        state.candle.workspace_manager_state.instances.retain(|i| i.manager != *resource);
    }
}

fn queue(state: &mut State, manager: &ExtWorkspaceManagerV1, request: Pending) {
    if let Some(instance) =
        state.candle.workspace_manager_state.instances.iter_mut().find(|i| i.manager == *manager)
    {
        instance.pending.push(request);
    }
}

impl Dispatch2<ExtWorkspaceGroupHandleV1, State> for GroupData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        _resource: &ExtWorkspaceGroupHandleV1,
        request: ext_workspace_group_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        if let ext_workspace_group_handle_v1::Request::CreateWorkspace { .. } = request {
            queue(state, &self.manager, Pending::Create);
        }
    }
}

impl Dispatch2<ExtWorkspaceHandleV1, State> for WorkspaceData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        _resource: &ExtWorkspaceHandleV1,
        request: ext_workspace_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            ext_workspace_handle_v1::Request::Activate => {
                queue(state, &self.manager, Pending::Activate(self.id))
            }
            ext_workspace_handle_v1::Request::Remove => queue(state, &self.manager, Pending::Remove(self.id)),
            // One group, and switching away is done by activating another.
            _ => {}
        }
    }
}
