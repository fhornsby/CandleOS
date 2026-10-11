//! Screen reader support for the shell's own surfaces, through AccessKit.
//!
//! iced has no accessibility of its own, so each surface that needs it
//! describes itself as an AccessKit tree (what is on it, what has focus)
//! and AccessKit's Linux adapter serves that to screen readers over AT-SPI
//! (pure Rust, on zbus). The tree is rebuilt from the surface's state after
//! every change; AccessKit works out what changed and tells the screen
//! reader. What a screen reader asks for (pressing a button) comes back as
//! [`ActionRequest`]s through [`actions`].
//!
//! The adapter costs nothing until a screen reader is running: it only
//! asks for the tree once one connects.

use std::sync::{Arc, Mutex, OnceLock};

pub use accesskit::{Action, ActionRequest, Live, Node, NodeId, Role, TreeId, TreeInfo, TreeUpdate};
use accesskit_unix::Adapter;
use iced::{
    Subscription,
    futures::{SinkExt, channel::mpsc},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The latest tree, for a screen reader that connects later.
type Latest = Arc<Mutex<Option<TreeUpdate>>>;

struct Activation(Latest);

impl accesskit::ActivationHandler for Activation {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

struct Actions(UnboundedSender<ActionRequest>);

impl accesskit::ActionHandler for Actions {
    fn do_action(&mut self, request: ActionRequest) {
        let _ = self.0.send(request);
    }
}

struct Deactivation;

impl accesskit::DeactivationHandler for Deactivation {
    fn deactivate_accessibility(&mut self) {}
}

static ACTIONS: OnceLock<Mutex<Option<UnboundedReceiver<ActionRequest>>>> = OnceLock::new();

/// One surface's accessibility tree.
pub struct Accessible {
    adapter: Adapter,
    latest: Latest,
}

impl Accessible {
    /// A surface that has the keyboard (the lock screen, the greeter).
    pub fn new() -> Self {
        let (sender, receiver) = unbounded_channel();
        let _ = ACTIONS.set(Mutex::new(Some(receiver)));
        let latest = Latest::default();
        let mut adapter = Adapter::new(Activation(latest.clone()), Actions(sender), Deactivation);
        adapter.update_window_focus_state(true);
        Self { adapter, latest }
    }

    /// The surface changed: here is its whole tree again.
    pub fn update(&mut self, tree: TreeUpdate) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(tree.clone());
        self.adapter.update_if_active(|| tree);
    }
}

/// What screen readers ask the surface to do.
pub fn actions() -> Subscription<ActionRequest> {
    Subscription::run(|| {
        iced::stream::channel(8, async |mut output: mpsc::Sender<ActionRequest>| {
            let receiver = ACTIONS.get().and_then(|r| r.lock().unwrap_or_else(|e| e.into_inner()).take());
            let Some(mut receiver) = receiver else {
                return;
            };
            while let Some(request) = receiver.recv().await {
                if output.send(request).await.is_err() {
                    break;
                }
            }
        })
    })
}

/// A full tree: these nodes, the first being the root, and what has focus.
pub fn tree(nodes: Vec<(NodeId, Node)>, focus: NodeId) -> TreeUpdate {
    let root = nodes.first().map(|(id, _)| *id).unwrap_or(focus);
    let mut info = TreeInfo::new(root);
    info.toolkit_name = Some("Oriel".into());
    info.toolkit_version = Some(env!("CARGO_PKG_VERSION").into());
    TreeUpdate { nodes, tree: Some(info), tree_id: TreeId::ROOT, focus }
}

/// A node with a role and a label.
pub fn labelled(role: Role, label: impl Into<String>) -> Node {
    let mut node = Node::new(role);
    node.set_label(label.into());
    node
}

/// Text on the surface (AccessKit takes a label's text from its value).
pub fn text(text: impl Into<String>) -> Node {
    let mut node = Node::new(Role::Label);
    node.set_value(text.into());
    node
}

/// A button screen readers can press.
pub fn button(label: impl Into<String>) -> Node {
    let mut node = labelled(Role::Button, label);
    node.add_action(Action::Click);
    node.add_action(Action::Focus);
    node
}
