// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{iter, mem};

use objc2_core_foundation::CGRect;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::selection::Selection;
use super::size::{ContainerKind, Direction, Orientation, Size};
use super::tree::{self, Tree};
use super::window::Window;
use crate::config::Config;
use crate::model::tree::{NodeId, NodeMap, OwnedNode};
use crate::sys::app::pid_t;
use crate::sys::window_server::WindowId;

/// The layout tree.
///
/// All interactions with the data model happen through the public APIs on this
/// type.
#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LayoutKind {
    #[default]
    Tree,
    Scroll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SiblingSide {
    Before,
    After,
}

#[derive(Deserialize)]
#[serde(from = "SavedLayoutTree")]
pub struct LayoutTree {
    tree: Tree<Components>,
}

/// The serialized form of [`LayoutTree`], which stores the layouts next to the
/// tree.
#[derive(Deserialize)]
struct SavedLayoutTree {
    tree: Tree<Components>,
    layout_roots: slotmap::SlotMap<LayoutId, OwnedNode>,
    #[serde(default)]
    layout_kinds: slotmap::SecondaryMap<LayoutId, LayoutKind>,
}

impl From<SavedLayoutTree> for LayoutTree {
    fn from(mut saved: SavedLayoutTree) -> Self {
        saved.tree.data.layout_roots = saved.layout_roots;
        saved.tree.data.layout_kinds = saved.layout_kinds;
        LayoutTree { tree: saved.tree }
    }
}

impl Serialize for LayoutTree {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("LayoutTree", 3)?;
        state.serialize_field("tree", &self.tree)?;
        state.serialize_field("layout_roots", &self.tree.data.layout_roots)?;
        state.serialize_field("layout_kinds", &self.tree.data.layout_kinds)?;
        state.end()
    }
}

slotmap::new_key_type! {
    pub struct LayoutId;
}

impl LayoutTree {
    pub fn new() -> LayoutTree {
        LayoutTree {
            tree: Tree::with_observer(Components::default()),
        }
    }

    pub fn create_layout(&mut self) -> LayoutId {
        self.create_layout_with_orientation(Orientation::Horizontal)
    }

    /// Creates a tree layout whose root splits along `orientation`.
    pub fn create_layout_with_orientation(&mut self, orientation: Orientation) -> LayoutId {
        self.create_layout_with_kind(LayoutKind::Tree, ContainerKind::from(orientation))
    }

    pub fn create_scroll_layout(&mut self) -> LayoutId {
        // A scroll layout is a row of columns, so its root is always
        // horizontal regardless of the screen's shape.
        self.create_layout_with_kind(LayoutKind::Scroll, ContainerKind::Horizontal)
    }

    fn create_layout_with_kind(&mut self, kind: LayoutKind, root_kind: ContainerKind) -> LayoutId {
        let root = OwnedNode::new_root_in(&mut self.tree, "layout_root");
        let id = self.tree.data.layout_roots.insert(root);
        self.tree.data.layout_kinds.insert(id, kind);
        self.tree.data.size.set_kind(self.tree.data.layout_roots[id].id(), root_kind);
        id
    }

    pub fn remove_layout(&mut self, layout: LayoutId) {
        self.tree.data.layout_roots.remove(layout).unwrap().remove(&mut self.tree);
        self.tree.data.layout_kinds.remove(layout);
    }

    pub fn layouts(&self) -> impl ExactSizeIterator<Item = LayoutId> {
        self.tree.data.layout_roots.keys()
    }

    pub fn root(&self, layout: LayoutId) -> NodeId {
        self.tree.data.layout_roots[layout].id()
    }

    pub fn layout_kind(&self, layout: LayoutId) -> LayoutKind {
        self.tree.data.layout_kinds.get(layout).copied().unwrap_or_default()
    }

    pub fn is_scroll_layout(&self, layout: LayoutId) -> bool {
        self.layout_kind(layout) == LayoutKind::Scroll
    }

    /// Returns true if `node` is the root node of a scroll layout.
    fn is_scroll_root(&self, node: NodeId) -> bool {
        for (layout_id, &kind) in &self.tree.data.layout_kinds {
            if kind == LayoutKind::Scroll
                && self.tree.data.layout_roots.get(layout_id).map(|r| r.id()) == Some(node)
            {
                return true;
            }
        }
        false
    }

    pub fn add_window_to_scroll_column(
        &mut self,
        layout: LayoutId,
        wid: WindowId,
        new_column: bool,
    ) -> NodeId {
        self.add_window_to_scroll_column_with_visible(layout, wid, new_column, 2)
    }

    pub fn add_window_to_scroll_column_with_visible(
        &mut self,
        layout: LayoutId,
        wid: WindowId,
        new_column: bool,
        visible_columns: u32,
    ) -> NodeId {
        let root = self.root(layout);
        let selection = self.selection(layout);
        let weight = 1.0 / visible_columns.max(1) as f32;
        if new_column {
            let column = if selection == root {
                self.tree.mk_node().push_back(root)
            } else {
                let parent = selection
                    .ancestors(&self.tree.map)
                    .find(|&n| n.parent(&self.tree.map) == Some(root))
                    .unwrap_or(selection);
                self.tree.mk_node().insert_after(parent)
            };
            self.tree.data.size.set_kind(column, ContainerKind::Vertical);
            self.tree.data.size.set_weight(column, weight, &self.tree.map);
            let node = self.tree.mk_node().push_back(column);
            self.tree.data.window.set_window(node, wid);
            node
        } else {
            let column = selection
                .ancestors(&self.tree.map)
                .find(|&n| n.parent(&self.tree.map) == Some(root))
                .unwrap_or(root);
            if column == root {
                let col = self.tree.mk_node().push_back(root);
                self.tree.data.size.set_kind(col, ContainerKind::Vertical);
                self.tree.data.size.set_weight(col, weight, &self.tree.map);
                let node = self.tree.mk_node().push_back(col);
                self.tree.data.window.set_window(node, wid);
                node
            } else {
                let node = self.tree.mk_node().insert_after(selection);
                self.tree.data.window.set_window(node, wid);
                node
            }
        }
    }

    pub fn column_of(&self, layout: LayoutId, node: NodeId) -> Option<NodeId> {
        let root = self.root(layout);
        node.ancestors(&self.tree.map).find(|&n| n.parent(&self.tree.map) == Some(root))
    }

    pub fn columns(&self, layout: LayoutId) -> Vec<NodeId> {
        let root = self.root(layout);
        root.children(&self.tree.map).collect()
    }

    pub fn set_column_weight(&mut self, node: NodeId, weight: f32) {
        self.tree.data.size.set_weight(node, weight, &self.tree.map);
    }

    pub fn weight(&self, node: NodeId) -> f32 {
        self.tree.data.size.weight(node)
    }

    /// Insert a window in a new scroll column with `weight`, optionally placed
    /// next to `anchor`'s column.
    pub fn insert_scroll_column(
        &mut self,
        layout: LayoutId,
        wid: WindowId,
        anchor: Option<(NodeId, SiblingSide)>,
        weight: f32,
    ) -> NodeId {
        let root = self.root(layout);
        let column = match anchor
            .and_then(|(node, side)| Some((self.column_of(layout, node)?, side)))
        {
            Some((anchor_col, SiblingSide::After)) => self.tree.mk_node().insert_after(anchor_col),
            Some((anchor_col, SiblingSide::Before)) => {
                self.tree.mk_node().insert_before(anchor_col)
            }
            None => self.tree.mk_node().push_back(root),
        };
        self.tree.data.size.set_kind(column, ContainerKind::Vertical);
        self.tree.data.size.set_weight(column, weight, &self.tree.map);
        let node = self.tree.mk_node().push_back(column);
        self.tree.data.window.set_window(node, wid);
        node
    }

    pub fn clone_layout(&mut self, layout: LayoutId) -> LayoutId {
        let source_root = self.tree.data.layout_roots[layout].id();
        let cloned = source_root.deep_copy(&mut self.tree).make_root("layout_root");
        let cloned_root = cloned.id();
        let dest_layout = self.tree.data.layout_roots.insert(cloned);
        self.tree.data.layout_kinds.insert(dest_layout, self.layout_kind(layout));
        self.print_tree(layout);
        for (src, dest) in iter::zip(
            source_root.traverse_preorder(&self.tree.map),
            cloned_root.traverse_preorder(&self.tree.map),
        ) {
            self.tree.data.dispatch_event(&self.tree.map, TreeEvent::Copied { src, dest });
        }
        dest_layout
    }

    pub fn add_window_under(&mut self, layout: LayoutId, parent: NodeId, wid: WindowId) -> NodeId {
        debug_assert_eq!(
            parent.ancestors(self.map()).last(),
            Some(self.root(layout)),
            "parent must belong to the given layout"
        );
        let node = self.tree.mk_node().push_back(parent);
        self.tree.data.window.set_window(node, wid);
        node
    }

    pub fn add_window_after(&mut self, layout: LayoutId, sibling: NodeId, wid: WindowId) -> NodeId {
        if sibling.parent(self.map()).is_none() {
            // Don't attempt to add next to the root node.
            return self.add_window_under(layout, sibling, wid);
        }
        let node = self.tree.mk_node().insert_after(sibling);
        self.tree.data.window.set_window(node, wid);
        node
    }

    pub fn add_window_before(
        &mut self,
        layout: LayoutId,
        sibling: NodeId,
        wid: WindowId,
    ) -> NodeId {
        if sibling.parent(self.map()).is_none() {
            // Don't attempt to add next to the root node.
            return self.add_window_under(layout, sibling, wid);
        }
        let node = self.tree.mk_node().insert_before(sibling);
        self.tree.data.window.set_window(node, wid);
        node
    }

    /// Return representative windows for `node`'s immediate previous and next
    /// siblings.
    pub fn sibling_windows(&self, node: NodeId) -> (Option<WindowId>, Option<WindowId>) {
        let map = self.map();
        let representative = |sibling: NodeId| {
            self.selected_window_under(sibling)
                .or_else(|| sibling.traverse_preorder(map).find_map(|n| self.window_at(n)))
        };
        (
            node.prev_sibling(map).and_then(representative),
            node.next_sibling(map).and_then(representative),
        )
    }

    /// Moves `moving_node` to be a sibling after `sibling`.
    ///
    /// `sibling` may be in a different layout, in which case `moving_node` and
    /// its subtree change layouts.
    pub fn move_node_after(&mut self, sibling: NodeId, moving_node: NodeId) {
        let map = &self.tree.map;
        let Some(old_parent) = moving_node.parent(map) else {
            return;
        };
        let is_selection =
            self.tree.data.selection.local_selection(map, old_parent) == Some(moving_node);
        if sibling.parent(self.map()).is_none() {
            // Don't attempt to add next to the root node.
            moving_node.detach(&mut self.tree).push_back(sibling);
        } else {
            moving_node.detach(&mut self.tree).insert_after(sibling);
        }
        if is_selection {
            for node in moving_node.ancestors(&self.tree.map).take_while(|&a| a != old_parent) {
                self.tree.data.selection.select_locally(&self.tree.map, node);
            }
        }
    }

    /// Moves the child of `parent` at index `from` to index `to`, counting
    /// children in their order after the move. Returns whether anything moved.
    pub fn move_child(&mut self, parent: NodeId, from: usize, to: usize) -> bool {
        let map = &self.tree.map;
        if !map.contains(parent) {
            return false;
        }
        let Some(node) = parent.children(map).nth(from) else {
            return false;
        };
        let others: Vec<_> = parent.children(map).filter(|&c| c != node).collect();
        let to = to.min(others.len());
        if to == from {
            return false;
        }
        let is_selection = self.tree.data.selection.last_selection(map, parent) == Some(node);
        if to == 0 {
            node.detach(&mut self.tree).insert_before(others[0]);
        } else {
            node.detach(&mut self.tree).insert_after(others[to - 1]);
        }
        if is_selection {
            self.tree.data.selection.set_last_selection(&self.tree.map, node);
        }
        true
    }

    /// Move the child containing `window` to the position of the child
    /// containing `onto`, in the innermost group that contains the two windows
    /// in different children.
    pub fn move_group_child(&mut self, layout: LayoutId, window: WindowId, onto: WindowId) -> bool {
        match self.group_child_move(layout, window, onto) {
            Some((group, from, to)) => self.move_child(group, from, to),
            None => false,
        }
    }

    /// Whether [`Self::move_group_child`] would move anything.
    pub fn can_move_group_child(&self, layout: LayoutId, window: WindowId, onto: WindowId) -> bool {
        self.group_child_move(layout, window, onto).is_some()
    }

    /// Compute the group, and the old and new index of its child, for
    /// [`Self::move_group_child`].
    fn group_child_move(
        &self,
        layout: LayoutId,
        window: WindowId,
        onto: WindowId,
    ) -> Option<(NodeId, usize, usize)> {
        let map = &self.tree.map;
        let window = self.window_node(layout, window)?;
        let onto = self.window_node(layout, onto)?;
        // The group is the first ancestor the two windows share, and its
        // moved/target children are the ones the windows are under.
        let onto_ancestors: Vec<_> = onto.ancestors(map).collect();
        let mut window_child = window;
        let (group, onto_child) = loop {
            let parent = window_child.parent(map)?;
            if let Some(depth) = onto_ancestors.iter().position(|&n| n == parent) {
                break (parent, onto_ancestors[depth.checked_sub(1)?]);
            }
            window_child = parent;
        };
        if !self.container_kind(group).is_group() {
            return None;
        }
        let index_of = |child| group.children(map).position(|c| c == child);
        let (from, to) = (index_of(window_child)?, index_of(onto_child)?);
        (from != to).then_some((group, from, to))
    }

    #[allow(dead_code)]
    pub fn add_windows_if_missing(
        &mut self,
        layout: LayoutId,
        parent: NodeId,
        wids: impl Iterator<Item = WindowId>,
    ) {
        self.tree.map.reserve(wids.size_hint().1.unwrap_or(0));
        self.tree.data.window.set_capacity(self.tree.map.capacity());
        for wid in wids {
            if self.window_node(layout, wid).is_none() {
                self.add_window_under(layout, parent, wid);
            }
        }
    }

    pub fn remove_window_from(&mut self, layout: LayoutId, wid: WindowId) {
        if let Some(node) = self.window_node(layout, wid) {
            node.detach(&mut self.tree).remove();
        }
    }

    pub fn remove_window(&mut self, wid: WindowId) {
        for node in self.tree.data.window.take_nodes_for(wid) {
            node.detach(&mut self.tree).remove();
        }
    }

    pub fn remove_windows_for_app(&mut self, pid: pid_t) {
        for (_, node) in self.tree.data.window.take_nodes_for_app(pid) {
            node.detach(&mut self.tree).remove();
        }
    }

    pub fn retain_apps(&mut self, filter: impl Fn(pid_t) -> bool) {
        let remove_pids =
            self.tree.data.window.pids().filter(|&pid| !filter(pid)).collect::<Vec<pid_t>>();
        for pid in remove_pids {
            self.remove_windows_for_app(pid);
        }
    }

    /// Adds and removes windows so that the set of windows in a space is exactly `wids`.
    ///
    /// For now, new windows are added directly to the root node.
    pub fn set_windows_for_app(
        &mut self,
        layout: LayoutId,
        app: pid_t,
        mut desired: Vec<WindowId>,
    ) {
        let root = self.root(layout);
        let mut current = root
            .traverse_postorder(self.map())
            .filter_map(|node| self.window_at(node).map(|wid| (wid, node)))
            .filter(|(wid, _)| wid.pid == app)
            .collect::<Vec<_>>();
        desired.sort_unstable();
        current.sort_unstable();
        debug_assert!(desired.iter().all(|wid| wid.pid == app));

        let mut desired = desired.into_iter().peekable();
        let mut current = current.into_iter().peekable();
        loop {
            match (desired.peek(), current.peek()) {
                (Some(des), Some((cur, _))) if des == cur => {
                    desired.next();
                    current.next();
                }
                (Some(des), None) => {
                    self.add_window_under(layout, self.root(layout), *des);
                    desired.next();
                }
                (Some(des), Some((cur, _))) if des < cur => {
                    self.add_window_under(layout, self.root(layout), *des);
                    desired.next();
                }
                (_, Some((_, node))) => {
                    node.detach(&mut self.tree).remove();
                    current.next();
                }
                (None, None) => break,
            }
        }
    }

    pub fn window_node(&self, layout: LayoutId, wid: WindowId) -> Option<NodeId> {
        let root = self.root(layout);
        self.tree
            .data
            .window
            .nodes_for(wid)
            .find(|node| node.ancestors(self.map()).last() == Some(root))
    }

    /// Whether the window is in any layout.
    pub fn has_window(&self, wid: WindowId) -> bool {
        self.tree.data.window.nodes_for(wid).next().is_some()
    }

    pub fn window_at(&self, node: NodeId) -> Option<WindowId> {
        self.tree.data.window.at(node)
    }

    pub fn selected_window_under(&self, mut node: NodeId) -> Option<WindowId> {
        loop {
            if let Some(wid) = self.window_at(node) {
                return Some(wid);
            }
            node = self.tree.data.selection.last_selection(self.map(), node)?;
        }
    }

    #[allow(dead_code)]
    pub fn add_container(&mut self, parent: NodeId, kind: ContainerKind) -> NodeId {
        let node = self.tree.mk_node().push_back(parent);
        self.tree.data.size.set_kind(node, kind);
        node
    }

    pub fn select(&mut self, selection: NodeId) {
        self.tree.data.selection.select(&self.tree.map, selection)
    }

    pub fn selection(&self, layout: LayoutId) -> NodeId {
        self.tree.data.selection.current_selection(self.root(layout))
    }

    pub fn ascend_selection(&mut self, layout: LayoutId) -> bool {
        if let Some(parent) = self.selection(layout).parent(self.map()) {
            self.select(parent);
            return true;
        }
        false
    }

    pub fn descend_selection(&mut self, layout: LayoutId) -> bool {
        if let Some(child) =
            self.tree.data.selection.last_selection(self.map(), self.selection(layout))
        {
            self.select(child);
            return true;
        }
        false
    }

    pub fn set_fullscreen(&mut self, node: NodeId, is_fullscreen: bool) {
        self.tree.data.size.set_fullscreen(node, is_fullscreen)
    }

    pub fn is_fullscreen(&mut self, node: NodeId) -> bool {
        self.tree.data.size.is_fullscreen(node)
    }

    pub fn toggle_fullscreen(&mut self, node: NodeId) -> bool {
        let fullscreen = !self.is_fullscreen(node);
        self.set_fullscreen(node, fullscreen);
        fullscreen
    }

    pub fn calculate_layout(
        &self,
        layout: LayoutId,
        frame: CGRect,
        config: &Config,
    ) -> Vec<(WindowId, CGRect)> {
        self.tree.data.size.get_sizes(
            &self.tree.map,
            &self.tree.data.window,
            &self.tree.data.selection,
            config,
            self.root(layout),
            frame,
            self.is_scroll_layout(layout),
        )
    }

    pub fn calculate_layout_and_groups(
        &self,
        layout: LayoutId,
        frame: CGRect,
        config: &Config,
    ) -> (Vec<(WindowId, CGRect)>, Vec<super::GroupBarInfo>) {
        self.tree.data.size.get_sizes_and_groups(
            &self.tree.map,
            &self.tree.data.window,
            &self.tree.data.selection,
            config,
            self.root(layout),
            frame,
            self.is_scroll_layout(layout),
        )
    }

    pub fn traverse(&self, from: NodeId, direction: Direction) -> Option<NodeId> {
        let map = &self.tree.map;
        let node =
            // Keep going up...
            from.ancestors(map)
            // ...until we can move in the desired direction, then move.
            .flat_map(|n| self.move_over(n, direction)).next();
        // Descend as far down as we can go, keeping close to the direction we're
        // moving from.
        iter::successors(node, |&node| {
            if self.tree.data.size.kind(node).orientation() == direction.orientation() {
                match direction {
                    Direction::Up | Direction::Left => node.last_child(map),
                    Direction::Down | Direction::Right => node.first_child(map),
                }
            } else {
                self.tree.data.selection.local_selection(map, node).or(node.first_child(map))
            }
        })
        .last()
    }

    pub fn focus_next(&self, layout: LayoutId, current: NodeId) -> Option<NodeId> {
        let windows = self.windows_in_order(layout);
        if windows.is_empty() {
            return None;
        }
        let pos = windows.iter().position(|&n| n == current);
        let next_pos = match pos {
            Some(p) => (p + 1) % windows.len(),
            None => 0,
        };
        Some(windows[next_pos])
    }

    pub fn focus_prev(&self, layout: LayoutId, current: NodeId) -> Option<NodeId> {
        let windows = self.windows_in_order(layout);
        if windows.is_empty() {
            return None;
        }
        let pos = windows.iter().position(|&n| n == current);
        let prev_pos = match pos {
            Some(p) if p == 0 => windows.len() - 1,
            Some(p) => p - 1,
            None => windows.len() - 1,
        };
        Some(windows[prev_pos])
    }

    fn windows_in_order(&self, layout: LayoutId) -> Vec<NodeId> {
        self.root(layout)
            .traverse_preorder(self.map())
            .filter(|&node| self.window_at(node).is_some())
            .collect()
    }

    pub fn traverse_scroll_wrapping(
        &self,
        layout: LayoutId,
        from: NodeId,
        direction: Direction,
    ) -> Option<NodeId> {
        let root = self.root(layout);
        let columns: Vec<NodeId> = root.children(&self.tree.map).collect();
        let len = columns.len();
        if len == 0 {
            return None;
        }
        let current_col = from
            .ancestors(&self.tree.map)
            .find(|&n| n.parent(&self.tree.map) == Some(root))?;
        let idx = columns.iter().position(|&c| c == current_col)?;
        let step: isize = match direction {
            Direction::Left => -1,
            Direction::Right => 1,
            _ => return self.traverse(from, direction),
        };
        let new_idx = (idx as isize + step).rem_euclid(len as isize) as usize;
        if new_idx == idx {
            return None;
        }
        let target_col = columns[new_idx];
        let mut node = target_col;
        while let Some(child) = self
            .tree
            .data
            .selection
            .local_selection(&self.tree.map, node)
            .or(node.first_child(&self.tree.map))
        {
            node = child;
        }
        Some(node)
    }

    pub fn select_returning_surfaced_windows(&mut self, selection: NodeId) -> Vec<WindowId> {
        let map = &self.tree.map;
        let mut highest_revealed = selection;
        for (node, parent) in selection.ancestors_with_parent(map) {
            let Some(parent) = parent else { break };
            if self.tree.data.selection.select_locally(map, node) {
                if self.container_kind(parent).is_group() {
                    highest_revealed = node;
                }
            }
        }
        self.visible_windows_under(highest_revealed)
    }

    pub fn visible_windows_under(&self, node: NodeId) -> Vec<WindowId> {
        let mut stack = vec![node];
        let mut windows = vec![];
        while let Some(node) = stack.pop() {
            if self.container_kind(node).is_group() {
                stack.extend(self.tree.data.selection.local_selection(self.map(), node));
            } else {
                stack.extend(node.children(self.map()));
            }
            windows.extend(self.window_at(node));
        }
        windows
    }

    pub fn is_visible(&self, node: NodeId) -> bool {
        for (node, parent) in node.ancestors_with_parent(self.map()) {
            let Some(parent) = parent else { break };
            if self.container_kind(parent).is_group()
                && self.tree.data.selection.local_selection(self.map(), parent) != Some(node)
            {
                return false;
            }
        }
        true
    }

    fn move_over(&self, from: NodeId, direction: Direction) -> Option<NodeId> {
        let Some(parent) = from.parent(&self.tree.map) else {
            return None;
        };
        if self.tree.data.size.kind(parent).orientation() == direction.orientation() {
            match direction {
                Direction::Up | Direction::Left => from.prev_sibling(&self.tree.map),
                Direction::Down | Direction::Right => from.next_sibling(&self.tree.map),
            }
        } else {
            None
        }
    }

    pub fn move_node(
        &mut self,
        layout: LayoutId,
        moving_node: NodeId,
        direction: Direction,
    ) -> bool {
        let map = &self.tree.map;
        let Some(old_parent) = moving_node.parent(map) else {
            return false;
        };
        let is_selection =
            self.tree.data.selection.local_selection(map, old_parent) == Some(moving_node);
        let moved = self.move_node_inner(layout, moving_node, direction);
        if moved && is_selection {
            for node in moving_node.ancestors(&self.tree.map).take_while(|&a| a != old_parent) {
                self.tree.data.selection.select_locally(&self.tree.map, node);
            }
        }
        moved
    }

    fn move_node_inner(
        &mut self,
        layout: LayoutId,
        moving_node: NodeId,
        direction: Direction,
    ) -> bool {
        /// Where to insert the node, along the direction we're moving.
        enum Destination {
            Ahead(NodeId),
            Behind(NodeId),
        }
        let map = &self.tree.map;
        let destination;
        if let Some(sibling) = self.move_over(moving_node, direction) {
            // Traverse down the sibling until we hit the next node with
            // the same orientation we're moving in.
            let mut node = sibling;
            let target = loop {
                let Some(next) =
                    self.tree.data.selection.local_selection(map, node).or(node.first_child(map))
                else {
                    break node;
                };
                if self.tree.data.size.kind(node).orientation() == direction.orientation() {
                    break next;
                }
                node = next;
            };
            if target == sibling {
                // Our sibling is a leaf; we're switching places.
                destination = Destination::Ahead(sibling);
            } else {
                // The target is our new sibling. We have already moved laterally,
                // so don't do that here.
                destination = Destination::Behind(target);
            }
        } else {
            // Traverse up the tree until we can move in the desired direction.
            let target = moving_node
                .ancestors_with_parent(&self.tree.map)
                .skip(1) // We already tried moving at the current level.
                .skip_while(|(_node, parent)| {
                    parent
                        .map(|p| self.container_kind(p).orientation() != direction.orientation())
                        // If we get all the way to the root, give up and skip it too.
                        .unwrap_or(true)
                })
                .next();
            if let Some((target, _parent)) = target {
                // The target is our new sibling. We haven't moved laterally yet, so do that here.
                destination = Destination::Ahead(target);
            } else {
                // We went all the way to the root and couldn't move in the
                // desired direction, so we'll make a new container level above it.
                let old_root = moving_node.ancestors(map).last().unwrap();
                if self.tree.data.size.kind(old_root).orientation() == direction.orientation() {
                    // Arguably it's not that useful to do this in the same direction as the root,
                    // so let's stop here. (This will become a screen move if there are
                    // multiple screens.)
                    return false;
                }
                self.nest_in_container(
                    layout,
                    old_root,
                    ContainerKind::from(direction.orientation()),
                );
                destination = Destination::Ahead(old_root);
            }
        }
        match (destination, direction) {
            (Destination::Ahead(target), Direction::Right | Direction::Down) => {
                moving_node.detach(&mut self.tree).insert_after(target);
            }
            (Destination::Behind(target), Direction::Right | Direction::Down) => {
                moving_node.detach(&mut self.tree).insert_before(target);
            }
            (Destination::Ahead(target), Direction::Left | Direction::Up) => {
                moving_node.detach(&mut self.tree).insert_before(target);
            }
            (Destination::Behind(target), Direction::Left | Direction::Up) => {
                moving_node.detach(&mut self.tree).insert_after(target);
            }
        }
        true
    }

    pub fn map(&self) -> &NodeMap {
        &self.tree.map
    }

    pub fn container_kind(&self, node: NodeId) -> ContainerKind {
        self.tree.data.size.kind(node)
    }

    pub fn proportion(&self, node: NodeId) -> Option<f64> {
        self.tree.data.size.proportion(&self.tree.map, node)
    }

    /// Return `node`'s share of its parent when it has at least one sibling.
    pub fn node_proportion(&self, node: NodeId) -> Option<f32> {
        let parent = node.parent(&self.tree.map)?;
        if parent.children(&self.tree.map).nth(1).is_none() {
            return None;
        }
        let total = self.tree.data.size.total(parent);
        if total <= 0.0 {
            return None;
        }
        Some((f64::from(self.tree.data.size.weight(node)) / total) as f32)
    }

    /// Adjust `node`'s weight so it takes `proportion` of its parent, leaving
    /// siblings' relative weights unchanged.
    pub fn set_node_proportion(&mut self, node: NodeId, proportion: f32) {
        let Some(parent) = node.parent(&self.tree.map) else {
            return;
        };
        let node_weight = self.tree.data.size.weight(node);
        let other_total = self.tree.data.size.total(parent) as f32 - node_weight;
        if other_total <= 0.0 || !proportion.is_finite() {
            return;
        }
        let p = proportion.clamp(0.05, 0.95);
        let new_weight = other_total * p / (1.0 - p);
        self.tree.data.size.set_weight(node, new_weight, &self.tree.map);
    }

    pub fn last_ungrouped_container_kind(&self, node: NodeId) -> ContainerKind {
        self.tree.data.size.last_ungrouped_kind(node)
    }

    /// Gives every node under `node` the same size as its siblings, so each
    /// container divides its space evenly.
    pub fn balance(&mut self, node: NodeId) {
        let mut stack = vec![node];
        while let Some(node) = stack.pop() {
            for child in node.children(&self.tree.map) {
                self.tree.data.size.set_weight(child, 1.0, &self.tree.map);
                stack.push(child);
            }
        }
    }

    pub fn set_container_kind(&mut self, node: NodeId, kind: ContainerKind) {
        self.tree.data.size.set_kind(node, kind);
    }

    pub fn nest_in_container(
        &mut self,
        layout: LayoutId,
        node: NodeId,
        kind: ContainerKind,
    ) -> NodeId {
        let old_parent = node.parent(&self.tree.map);
        let parent = if node.prev_sibling(&self.tree.map).is_none()
            && node.next_sibling(&self.tree.map).is_none()
            && old_parent.is_some()
        {
            old_parent.unwrap()
        } else {
            let new_parent = if let Some(old_parent) = old_parent {
                let is_selection =
                    self.tree.data.selection.local_selection(self.map(), old_parent) == Some(node);
                let new_parent = self.tree.mk_node().insert_before(node);
                self.tree.data.size.assume_size_of(new_parent, node, &self.tree.map);
                node.detach(&mut self.tree).push_back(new_parent);
                if is_selection {
                    self.tree.data.selection.select_locally(&self.tree.map, new_parent);
                }
                new_parent
            } else {
                // New root.
                let new_root = self.root(layout).wrap_root(&mut self.tree);
                *self.tree.data.layout_roots[layout] = new_root;
                new_root
            };
            self.tree.data.selection.select_locally(&self.tree.map, node);
            new_parent
        };
        self.tree.data.size.set_kind(parent, kind);
        parent
    }

    pub fn swap_windows(&mut self, node_a: NodeId, node_b: NodeId) {
        self.tree.data.window.swap_windows(node_a, node_b);
    }

    /// Picks the ancestor of `node` (possibly `node` itself) to resize, along
    /// with the sibling it exchanges space with.
    fn resize_target(&self, node: NodeId, direction: Direction) -> Option<(NodeId, NodeId)> {
        let can_resize = |&node: &NodeId| -> bool {
            let Some(parent) = node.parent(&self.tree.map) else {
                return false;
            };
            !self.tree.data.size.kind(parent).is_group()
                && self.move_over(node, direction).is_some()
        };
        let resizing_node = node.ancestors(&self.tree.map).filter(can_resize).next()?;
        let sibling = self.move_over(resizing_node, direction).unwrap();
        Some((resizing_node, sibling))
    }

    /// The number of pixels one unit of `parent`'s total weight is worth.
    ///
    /// Returns `None` if `parent` is not laid out on `screen`.
    fn pixels_per_weight(&self, parent: NodeId, screen: CGRect, config: &Config) -> Option<f64> {
        let root = parent.ancestors(&self.tree.map).last().unwrap();
        let parent_rect = self.tree.data.size.get_node_rect(
            &self.tree.map,
            &self.tree.data.window,
            &self.tree.data.selection,
            config,
            root,
            screen,
            self.is_scroll_root(root),
            parent,
        )?;
        Some(self.tree.data.size.pixels_per_weight(
            &self.tree.map,
            parent,
            parent_rect,
            config,
            self.is_scroll_root(parent),
        ))
    }

    /// Resizes `node` by `delta` pixels along `direction`.
    ///
    /// This is not the same as [`Self::resize`] with `delta` as a fraction of
    /// the screen: gaps take up screen space that is not distributed by weight,
    /// so a fraction of the screen is worth fewer pixels in the layout.
    ///
    /// The resulting frame can still land a pixel away from the requested one,
    /// since each child's frame is rounded independently and positions follow
    /// the rounded edge of the previous sibling.
    pub fn resize_by_pixels(
        &mut self,
        node: NodeId,
        delta: f64,
        direction: Direction,
        screen: CGRect,
        config: &Config,
    ) -> bool {
        let Some((resizing_node, sibling)) = self.resize_target(node, direction) else {
            return false;
        };
        let parent = resizing_node.parent(&self.tree.map).unwrap();
        let Some(px_per_weight) = self.pixels_per_weight(parent, screen, config) else {
            return false;
        };
        if px_per_weight <= 0.0 {
            return false;
        }
        self.apply_resize(resizing_node, sibling, parent, delta / px_per_weight);
        true
    }

    /// Grows or shrinks `node` along whichever axis the nearest container
    /// that lays its children out uses, so one key works for both a row and
    /// a column.
    ///
    /// The space always comes from the neighbor after `node`, falling back
    /// to the one before it when `node` is last. A node in the middle of a
    /// row therefore always moves its right edge, rather than picking the
    /// side with more room: which neighbor is larger changes as the layout
    /// changes, so choosing by size would move a different edge on each
    /// press.
    pub fn resize_smart(&mut self, node: NodeId, screen_ratio: f64) -> bool {
        // Space is divided within a group's parent, not the group, so skip
        // past any group the node is inside of.
        let Some(kind) = node
            .ancestors(&self.tree.map)
            .skip(1)
            .map(|container| self.tree.data.size.kind(container))
            .find(|kind| !kind.is_group())
        else {
            return false;
        };
        let (forward, back) = match kind.orientation() {
            Orientation::Horizontal => (Direction::Right, Direction::Left),
            Orientation::Vertical => (Direction::Down, Direction::Up),
        };
        // Prefer the neighbor past the node's far edge, but fall back to the
        // near one.
        if self.resize_target(node, forward).is_some() {
            self.resize(node, screen_ratio, forward)
        } else {
            self.resize(node, screen_ratio, back)
        }
    }

    pub fn resize(&mut self, node: NodeId, screen_ratio: f64, direction: Direction) -> bool {
        let Some((resizing_node, sibling)) = self.resize_target(node, direction) else {
            return false;
        };

        // Compute the share of resizing_node's parent that needs to be taken
        // from the sibling.
        let exchange_rate = resizing_node.ancestors(&self.tree.map).skip(1).fold(1.0, |r, node| {
            match node.parent(&self.tree.map) {
                Some(parent)
                    if self.tree.data.size.kind(parent).orientation()
                        == direction.orientation()
                        && !self.tree.data.size.kind(parent).is_group() =>
                {
                    r * self.tree.data.size.proportion(&self.tree.map, node).unwrap()
                }
                _ => r,
            }
        });
        let parent = resizing_node.parent(&self.tree.map).unwrap();
        let parent_total = self.tree.data.size.total(parent);
        let local_ratio = if self.is_scroll_root(parent) {
            screen_ratio / exchange_rate
        } else {
            screen_ratio * parent_total / exchange_rate
        };
        self.apply_resize(resizing_node, sibling, parent, local_ratio);

        true
    }

    /// Moves `delta_weight` units of `parent`'s total weight to
    /// `resizing_node`, taking it from `sibling`.
    fn apply_resize(
        &mut self,
        resizing_node: NodeId,
        sibling: NodeId,
        parent: NodeId,
        delta_weight: f64,
    ) {
        if self.is_scroll_root(parent) {
            let current_weight = self.tree.data.size.weight(resizing_node);
            self.tree.data.size.set_weight(
                resizing_node,
                current_weight + delta_weight as f32,
                &self.tree.map,
            );
        } else {
            self.tree.data.size.take_share(
                &self.tree.map,
                resizing_node,
                sibling,
                delta_weight as f32,
            );
        }
    }

    /// Call this during a user resize to have the model respond appropriately.
    ///
    /// Only two edges are allowed to change at a time.
    pub fn set_frame_from_resize(
        &mut self,
        node: NodeId,
        old_frame: CGRect,
        new_frame: CGRect,
        screen: CGRect,
        config: &Config,
    ) {
        let mut check_or_resize = |resize: bool| {
            let mut count = 0;
            let mut first_direction: Option<Direction> = None;
            let mut good = true;
            let mut check_and_resize = |direction: Direction, delta| {
                if delta != 0.0 {
                    count += 1;
                    if count > 2 {
                        good = false;
                    }
                    if let Some(first) = first_direction {
                        if first.orientation() == direction.orientation() {
                            good = false;
                        }
                    } else {
                        first_direction = Some(direction);
                    }
                    if resize {
                        self.resize_by_pixels(node, delta, direction, screen, config);
                    }
                }
            };
            check_and_resize(Direction::Left, old_frame.min().x - new_frame.min().x);
            check_and_resize(Direction::Right, new_frame.max().x - old_frame.max().x);
            check_and_resize(Direction::Up, old_frame.min().y - new_frame.min().y);
            check_and_resize(Direction::Down, new_frame.max().y - old_frame.max().y);
            good
        };
        if !check_or_resize(false) {
            // This function doesn't work correctly for anything other than changing one edge or corner at a time.
            warn!(
                "Only resizing in 2 directions is supported, but was asked \
                to resize from {old_frame:?} to {new_frame:?}"
            );
            return;
        }
        check_or_resize(true);
    }

    pub fn print_tree(&self, layout: LayoutId) {
        print!("{}", self.draw_tree(layout))
    }

    pub fn draw_tree(&self, layout: LayoutId) -> String {
        let tree = self.get_ascii_tree(self.root(layout));
        let mut out = String::new();
        ascii_tree::write_tree(&mut out, &tree).unwrap();
        out
    }

    fn get_ascii_tree(&self, node: NodeId) -> ascii_tree::Tree {
        let status = match node.parent(&self.tree.map) {
            None => "", // Root
            Some(parent)
                if self.tree.data.selection.local_selection(&self.tree.map, parent)
                    == Some(node) =>
            {
                "☒ "
            }
            _ => "☐ ",
        };
        let desc = format!("{status}{node:?}",);
        let desc = match self.window_at(node) {
            Some(wid) => format!("{desc} {wid:?} {}", self.tree.data.size.debug(node, false)),
            None => format!("{desc} {}", self.tree.data.size.debug(node, true)),
        };
        let children: Vec<_> =
            node.children(&self.tree.map).map(|c| self.get_ascii_tree(c)).collect();
        if children.is_empty() {
            ascii_tree::Tree::Leaf(vec![desc])
        } else {
            ascii_tree::Tree::Node(desc, children)
        }
    }
}

impl Drop for LayoutTree {
    fn drop(&mut self) {
        for (_, node) in self.tree.data.layout_roots.drain() {
            // It's okay to skip removing these, since we're dropping the map too.
            mem::forget(node);
        }
    }
}

/// The components of our data model own slices of information attached to every
/// node.
///
/// They also own the root and kind of each layout, so that culling can replace
/// the root of a layout when a node is removed.
#[derive(Default, Serialize, Deserialize)]
struct Components {
    selection: Selection,
    #[serde(alias = "layout")]
    size: Size,
    window: Window,
    // The layouts are serialized by `LayoutTree`.
    #[serde(skip)]
    layout_roots: slotmap::SlotMap<LayoutId, OwnedNode>,
    #[serde(skip)]
    layout_kinds: slotmap::SecondaryMap<LayoutId, LayoutKind>,
}

#[derive(Copy, Clone)]
pub(super) enum TreeEvent {
    /// A node was added to the forest.
    AddedToForest(NodeId),
    /// A node was added to its parent. Note that the node may have existed in
    /// the tree previously under a different parent.
    AddedToParent(NodeId),
    /// A node has been copied from one tree to another.
    ///
    /// The destination node will have the same number of parents, siblings,
    /// and children as the source. No other events will fire on this node
    /// until the tree structure changes.
    Copied { src: NodeId, dest: NodeId },
    /// A node will be removed from its parent.
    RemovingFromParent(NodeId),
    /// A node was removed from the forest.
    RemovedFromForest(NodeId),
}

impl Components {
    fn dispatch_event(&mut self, map: &NodeMap, event: TreeEvent) {
        self.selection.handle_event(map, event);
        self.size.handle_event(map, event);
        self.window.handle_event(map, event);
    }

    /// Replace the parent of `node` with `node`, if it's the only child.
    /// Returns whether it was replaced.
    ///
    /// A root is only replaced by a non-empty container, and never in a scroll
    /// layout, whose root's children are its columns. A group replacing the
    /// root keeps the root's orientation.
    fn promote(tree: &mut Tree<Self>, node: NodeId) -> bool {
        let Some(parent) = node.parent(&tree.map) else {
            return false;
        };
        if parent.only_child(&tree.map) != Some(node) {
            return false;
        }
        if parent.parent(&tree.map).is_some() {
            node.detach(tree)
                .insert_after(parent)
                .with(|node_id, tree| {
                    // Assume the size of the parent before culling it.
                    tree.data.size.assume_size_of(node_id, parent, &tree.map)
                })
                // Notify that the node was removed; this will cull the parent.
                .finish();
            return true;
        }
        if node.first_child(&tree.map).is_none() {
            return false;
        }
        let Some(layout) = tree.data.layout_of_root(parent) else {
            return false;
        };
        if tree.data.layout_kinds.get(layout) == Some(&LayoutKind::Scroll) {
            return false;
        }
        let root_was_selected = tree.data.selection.current_selection(parent) == parent;
        tree.data.size.assume_orientation_of(node, parent);
        tree.data.size.set_fullscreen(node, false);
        *tree.data.layout_roots[layout] = parent.replace_root_with_only_child(tree);
        if root_was_selected {
            tree.data.selection.select(&tree.map, node);
        }
        true
    }

    /// Returns the layout whose root is `node`.
    fn layout_of_root(&self, node: NodeId) -> Option<LayoutId> {
        self.layout_roots
            .iter()
            .find(|(_, root)| root.id() == node)
            .map(|(layout, _)| layout)
    }
}

impl tree::Observer for Components {
    fn added_to_forest(&mut self, map: &NodeMap, node: NodeId) {
        self.dispatch_event(map, TreeEvent::AddedToForest(node))
    }

    fn added_to_parent(&mut self, map: &NodeMap, node: NodeId) {
        self.dispatch_event(map, TreeEvent::AddedToParent(node))
    }

    fn removing_from_parent(&mut self, map: &NodeMap, node: NodeId) {
        self.dispatch_event(map, TreeEvent::RemovingFromParent(node))
    }

    /// Cull `parent` after one of its children was removed.
    ///
    /// An empty node is removed, which culls its own parent in turn. An empty
    /// root is reset instead, so there's no group bar.
    ///
    /// A node left with one child is collapsed with [`Self::promote`]. Each
    /// promotion of `parent` deletes one redundant single-child container above
    /// it, so the loop collapses a whole chain of them, and it carries `parent`
    /// up to the root, where the root can be replaced. Where `parent` stops,
    /// its own child replaces it if `promote` allows.
    fn removed_child(tree: &mut Tree<Self>, parent: NodeId) {
        if parent.is_empty(&tree.map) {
            if parent.parent(&tree.map).is_none() {
                tree.data.size.reset_layout(parent);
            } else {
                parent.detach(tree).remove();
            }
        } else if let Some(child) = parent.only_child(&tree.map) {
            while Self::promote(tree, parent) {}
            Self::promote(tree, child);
        }
    }

    fn removed_from_forest(&mut self, map: &NodeMap, node: NodeId) {
        self.dispatch_event(map, TreeEvent::RemovedFromForest(node))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use expect_test::expect;
    use objc2_core_foundation::{CGPoint, CGSize};
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::model::LayoutTree;
    use crate::sys::app::pid_t;
    use crate::testing::scene::Scene;

    fn w(pid: pid_t, idx: u32) -> WindowId {
        WindowId::new(pid, idx)
    }

    #[test]
    fn set_windows_for_app() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, w(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let b1 = tree.add_window_under(layout, a2, w(2, 1));
        let b2 = tree.add_window_after(layout, b1, w(2, 2));
        let b3 = tree.add_window_after(layout, b2, w(2, 3));
        let a3 = tree.add_window_under(layout, root, w(1, 3));

        let get_windows = |tree: &LayoutTree| {
            root.traverse_postorder(tree.map())
                .filter_map(|node| tree.window_at(node))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            [w(1, 1), w(2, 1), w(2, 2), w(2, 3), w(1, 3)],
            *get_windows(&tree)
        );

        tree.set_windows_for_app(layout, 2, vec![w(2, 1), w(2, 3)]);
        assert_eq!([w(1, 1), w(2, 1), w(2, 3), w(1, 3)], *get_windows(&tree));
        assert_eq!(Some(w(1, 1)), tree.window_at(a1));
        assert_eq!(Some(w(2, 1)), tree.window_at(b1));
        assert_eq!(None, tree.window_at(b2));
        assert_eq!(Some(w(2, 3)), tree.window_at(b3));
        assert_eq!(Some(w(1, 3)), tree.window_at(a3));

        tree.set_windows_for_app(layout, 2, vec![]);
        assert_eq!([w(1, 1), w(1, 3)], *get_windows(&tree));
        tree.set_windows_for_app(layout, 1, vec![]);
        assert!(get_windows(&tree).is_empty());

        tree.set_windows_for_app(layout, 2, vec![w(2, 1), w(2, 3)]);
        assert_eq!([w(2, 1), w(2, 3)], *get_windows(&tree));
        assert_eq!(None, tree.window_at(a1));
        assert_eq!(None, tree.window_at(b1));
        assert_eq!(None, tree.window_at(b2));
        assert_eq!(None, tree.window_at(b3));
        assert_eq!(None, tree.window_at(a3));
        assert_eq!(2, root.children(tree.map()).count());
    }

    #[test]
    fn move_node_after_across_layouts_updates_window_mapping() {
        let mut tree = LayoutTree::new();
        let layout1 = tree.create_layout();
        let layout2 = tree.create_layout();
        let root2 = tree.root(layout2);

        let moving = tree.add_window_under(layout1, tree.root(layout1), w(1, 1));
        let sibling = tree.add_window_under(layout2, root2, w(2, 1));

        // Initially the window resolves only under layout1.
        assert_eq!(Some(moving), tree.window_node(layout1, w(1, 1)));
        assert_eq!(None, tree.window_node(layout2, w(1, 1)));

        tree.move_node_after(sibling, moving);

        // The node is reparented into layout2's tree.
        assert_eq!(Some(root2), moving.parent(tree.map()));
        // The node <-> window mapping is unchanged.
        assert_eq!(Some(w(1, 1)), tree.window_at(moving));
        // window_node now resolves the moved node under layout2, not layout1,
        // because the layout is derived from the node's position.
        assert_eq!(None, tree.window_node(layout1, w(1, 1)));
        assert_eq!(Some(moving), tree.window_node(layout2, w(1, 1)));
    }

    #[test]
    fn move_node_after_across_layouts_moves_whole_subtree() {
        let mut tree = LayoutTree::new();
        let layout1 = tree.create_layout();
        let layout2 = tree.create_layout();
        let root2 = tree.root(layout2);

        // A container in layout1 holding two windows.
        let container = tree.add_container(tree.root(layout1), ContainerKind::Vertical);
        let c1 = tree.add_window_under(layout1, container, w(1, 1));
        let _c2 = tree.add_window_after(layout1, c1, w(1, 2));
        let sibling = tree.add_window_under(layout2, root2, w(2, 1));

        tree.move_node_after(sibling, container);

        // The container moved under layout2's root, taking its windows with it.
        assert_eq!(Some(root2), container.parent(tree.map()));
        // Every descendant window now resolves under layout2, not just the
        // moved node itself.
        for wid in [w(1, 1), w(1, 2)] {
            assert_eq!(None, tree.window_node(layout1, wid));
            assert!(tree.window_node(layout2, wid).is_some());
        }
    }

    #[test]
    fn focus_next_prev_with_wraparound() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let n1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let n2 = tree.add_window_under(layout, root, WindowId::new(1, 2));
        let n3 = tree.add_window_under(layout, root, WindowId::new(1, 3));

        // Test next
        assert_eq!(tree.focus_next(layout, n1), Some(n2));
        assert_eq!(tree.focus_next(layout, n2), Some(n3));
        assert_eq!(tree.focus_next(layout, n3), Some(n1)); // wraparound

        // Test prev
        assert_eq!(tree.focus_prev(layout, n3), Some(n2));
        assert_eq!(tree.focus_prev(layout, n2), Some(n1));
        assert_eq!(tree.focus_prev(layout, n1), Some(n3)); // wraparound

        // Test with container selection
        assert_eq!(tree.focus_next(layout, root), Some(n1));
        assert_eq!(tree.focus_prev(layout, root), Some(n3));
    }

    #[test]
    fn focus_next_prev_nested() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let n1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let c1 = tree.add_container(root, ContainerKind::Vertical);
        let n2 = tree.add_window_under(layout, c1, WindowId::new(1, 2));
        let n3 = tree.add_window_under(layout, c1, WindowId::new(1, 3));

        // Order should be n1, n2, n3 (pre-order)
        assert_eq!(tree.focus_next(layout, n1), Some(n2));
        assert_eq!(tree.focus_next(layout, n2), Some(n3));
        assert_eq!(tree.focus_next(layout, n3), Some(n1));

        assert_eq!(tree.focus_prev(layout, n1), Some(n3));
        assert_eq!(tree.focus_prev(layout, n3), Some(n2));
        assert_eq!(tree.focus_prev(layout, n2), Some(n1));
    }

    #[test]
    fn retain_apps() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Create a layout with windows from three different apps
        let a1 = tree.add_window_under(layout, root, w(1, 1));
        let a2 = tree.add_window_under(layout, root, w(1, 2));
        let b1 = tree.add_window_under(layout, root, w(2, 1));
        let b2 = tree.add_window_under(layout, root, w(2, 2));
        let c1 = tree.add_window_under(layout, root, w(3, 1));

        let get_windows = |tree: &LayoutTree| {
            root.traverse_postorder(tree.map())
                .filter_map(|node| tree.window_at(node))
                .collect::<Vec<_>>()
        };

        // Verify all windows are present
        assert_eq!(
            [w(1, 1), w(1, 2), w(2, 1), w(2, 2), w(3, 1)],
            *get_windows(&tree)
        );

        // Simulate app 2 being terminated - retain only apps 1 and 3
        tree.retain_apps(|pid| pid == 1 || pid == 3);

        // Verify windows from app 2 are gone, but apps 1 and 3 remain
        assert_eq!([w(1, 1), w(1, 2), w(3, 1)], *get_windows(&tree));
        assert_eq!(Some(w(1, 1)), tree.window_at(a1));
        assert_eq!(Some(w(1, 2)), tree.window_at(a2));
        assert_eq!(None, tree.window_at(b1));
        assert_eq!(None, tree.window_at(b2));
        assert_eq!(Some(w(3, 1)), tree.window_at(c1));

        // Simulate all apps being terminated
        tree.retain_apps(|_| false);

        // Verify all windows are gone
        assert!(get_windows(&tree).is_empty());
        assert_eq!(None, tree.window_at(a1));
        assert_eq!(None, tree.window_at(a2));
        assert_eq!(None, tree.window_at(c1));
    }

    #[test]
    fn traverse() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let b2 = tree.add_window_under(layout, a2, WindowId::new(2, 2));
        let b3 = tree.add_window_under(layout, a2, WindowId::new(2, 3));
        let a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        tree.select(b2);

        use Direction::*;
        assert_eq!(tree.traverse(a1, Left), None);
        assert_eq!(tree.traverse(a1, Up), None);
        assert_eq!(tree.traverse(a1, Down), None);
        assert_eq!(tree.traverse(a1, Right), Some(b2));
        assert_eq!(tree.traverse(a2, Left), Some(a1));
        assert_eq!(tree.traverse(a2, Up), None);
        assert_eq!(tree.traverse(a2, Down), None);
        assert_eq!(tree.traverse(a2, Right), Some(a3));
        assert_eq!(tree.traverse(b1, Left), Some(a1));
        assert_eq!(tree.traverse(b1, Up), None);
        assert_eq!(tree.traverse(b1, Down), Some(b2));
        assert_eq!(tree.traverse(b1, Right), Some(a3));
        assert_eq!(tree.traverse(b2, Left), Some(a1));
        assert_eq!(tree.traverse(b2, Up), Some(b1));
        assert_eq!(tree.traverse(b2, Down), Some(b3));
        assert_eq!(tree.traverse(b2, Right), Some(a3));
        assert_eq!(tree.traverse(b3, Left), Some(a1));
        assert_eq!(tree.traverse(b3, Up), Some(b2));
        assert_eq!(tree.traverse(b3, Down), None);
        assert_eq!(tree.traverse(b3, Right), Some(a3));
        assert_eq!(tree.traverse(a3, Left), Some(b2));
        assert_eq!(tree.traverse(a3, Up), None);
        assert_eq!(tree.traverse(a3, Down), None);
        assert_eq!(tree.traverse(a3, Right), None);
    }

    #[test]
    fn traverse_nested_same_orientation() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Horizontal);
        let b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let b2 = tree.add_window_under(layout, a2, WindowId::new(2, 2));
        let b3 = tree.add_window_under(layout, a2, WindowId::new(2, 3));
        let a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        tree.select(b2);

        use Direction::*;
        assert_eq!(tree.traverse(a1, Left), None);
        assert_eq!(tree.traverse(a2, Left), Some(a1));
        assert_eq!(tree.traverse(b1, Left), Some(a1));
        assert_eq!(tree.traverse(b2, Left), Some(b1));
        assert_eq!(tree.traverse(b2, Left), Some(b1));
        assert_eq!(tree.traverse(b3, Left), Some(b2));
        assert_eq!(tree.traverse(a3, Left), Some(b3));
        assert_eq!(tree.traverse(a1, Right), Some(b1));
        assert_eq!(tree.traverse(a2, Right), Some(a3));
        assert_eq!(tree.traverse(b1, Right), Some(b2));
        assert_eq!(tree.traverse(b2, Right), Some(b3));
        assert_eq!(tree.traverse(b3, Right), Some(a3));
        assert_eq!(tree.traverse(a3, Right), None);
    }

    impl LayoutTree {
        #[track_caller]
        fn assert_children_are<const N: usize>(&self, children: [NodeId; N], parent: NodeId) {
            let actual: Vec<_> = parent.children(&self.tree.map).collect();
            assert_eq!(&children, actual.as_slice());
        }
    }

    #[test]
    fn move_node() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let b2 = tree.add_window_under(layout, a2, WindowId::new(2, 2));
        let b3 = tree.add_window_under(layout, a2, WindowId::new(2, 3));
        let a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        tree.select(b2);
        tree.assert_children_are([a1, a2, a3], root);
        assert_eq!(b2, tree.selection(layout));

        tree.move_node(layout, b2, Direction::Left);
        tree.assert_children_are([a1, b2, a2, a3], root);
        assert_eq!(b2, tree.selection(layout));

        tree.move_node(layout, b2, Direction::Left);
        tree.assert_children_are([b2, a1, a2, a3], root);
        assert_eq!(b2, tree.selection(layout));

        tree.move_node(layout, a2, Direction::Left);
        tree.assert_children_are([b2, a2, a1, a3], root);
        assert_eq!(b2, tree.selection(layout));

        tree.select(a3);
        tree.move_node(layout, a3, Direction::Left);
        tree.assert_children_are([b2, a2, a3, a1], root);
        assert_eq!(a3, tree.selection(layout));

        tree.move_node(layout, a3, Direction::Left);
        tree.assert_children_are([b2, a2, a1], root);
        tree.assert_children_are([b1, b3, a3], a2);
        assert_eq!(a3, tree.selection(layout));

        tree.move_node(layout, a3, Direction::Right);
        tree.assert_children_are([b2, a2, a3, a1], root);
        tree.assert_children_are([b1, b3], a2);
        assert_eq!(a3, tree.selection(layout));

        tree.move_node(layout, b1, Direction::Down);
        tree.assert_children_are([b3, b1], a2);
        assert_eq!(a3, tree.selection(layout));

        tree.move_node(layout, b1, Direction::Up);
        tree.assert_children_are([b1, b3], a2);
        assert_eq!(a3, tree.selection(layout));

        tree.move_node(layout, b1, Direction::Up);
        let (old_root, root) = (root, tree.root(layout));
        tree.assert_children_are([b1, old_root], root);
        tree.assert_children_are([b2, b3, a3, a1], old_root);
        assert_eq!(ContainerKind::Vertical, tree.container_kind(root));
        assert_eq!(a3, tree.selection(layout));
        assert_eq!(Some(b1), tree.window_node(layout, WindowId::new(2, 1)));

        assert!(!tree.move_node(layout, root, Direction::Right));
    }

    #[test]
    fn move_child() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let group = tree.add_container(root, ContainerKind::Tabbed);
        let a = tree.add_window_under(layout, group, WindowId::new(1, 1));
        let b = tree.add_window_under(layout, group, WindowId::new(1, 2));
        let c = tree.add_window_under(layout, group, WindowId::new(1, 3));
        tree.select(b);

        assert!(tree.move_child(group, 0, 2));
        tree.assert_children_are([b, c, a], group);
        assert_eq!(b, tree.selection(layout));

        assert!(tree.move_child(group, 0, 1));
        tree.assert_children_are([c, b, a], group);
        assert_eq!(b, tree.selection(layout));

        assert!(tree.move_child(group, 2, 0));
        tree.assert_children_are([a, c, b], group);
        assert_eq!(b, tree.selection(layout));

        // Out of range indices.
        assert!(tree.move_child(group, 0, 10));
        tree.assert_children_are([c, b, a], group);
        assert!(!tree.move_child(group, 3, 0));
        assert!(!tree.move_child(group, 1, 1));
        tree.assert_children_are([c, b, a], group);
        assert_eq!(b, tree.selection(layout));

        // With the group itself selected, it keeps showing the moved child.
        tree.select(group);
        assert!(tree.move_child(group, 1, 2));
        tree.assert_children_are([c, a, b], group);
        assert_eq!(group, tree.selection(layout));
        assert_eq!(
            Some(b),
            tree.tree.data.selection.last_selection(tree.map(), group)
        );
    }

    #[test]
    fn move_group_child() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let wid = |idx| WindowId::new(1, idx);
        let outer = tree.add_container(root, ContainerKind::Tabbed);
        let a = tree.add_window_under(layout, outer, wid(1));
        let inner = tree.add_container(outer, ContainerKind::Stacked);
        let b = tree.add_window_under(layout, inner, wid(2));
        let c = tree.add_window_under(layout, inner, wid(3));
        let d = tree.add_window_under(layout, outer, wid(4));
        let e = tree.add_window_under(layout, root, wid(5));

        // Windows in the same group move within it.
        assert!(tree.move_group_child(layout, wid(3), wid(2)));
        tree.assert_children_are([c, b], inner);
        tree.assert_children_are([a, inner, d], outer);

        // A window in a nested group moves the outer group's child containing it.
        assert!(tree.move_group_child(layout, wid(2), wid(1)));
        tree.assert_children_are([inner, a, d], outer);
        assert!(tree.move_group_child(layout, wid(4), wid(3)));
        tree.assert_children_are([d, inner, a], outer);
        tree.assert_children_are([c, b], inner);

        // Nothing moves onto itself, between windows that only share a
        // container that isn't a group, or for a window not in the layout.
        assert!(tree.can_move_group_child(layout, wid(1), wid(4)));
        assert!(!tree.can_move_group_child(layout, wid(1), wid(1)));
        assert!(!tree.move_group_child(layout, wid(1), wid(1)));
        assert!(!tree.move_group_child(layout, wid(1), wid(5)));
        assert!(!tree.move_group_child(layout, wid(1), wid(9)));
        tree.assert_children_are([outer, e], root);
        tree.assert_children_are([d, inner, a], outer);
    }

    #[test]
    fn move_node_removes_unnecessary_containers() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Horizontal);
        let b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let b2 = tree.add_window_under(layout, a2, WindowId::new(2, 2));
        let a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        tree.assert_children_are([a1, a2, a3], root);

        // Ths resize should not affect the final size, because when the b nodes
        // are reparented they lose their original size.
        tree.resize(b2, 0.10, Direction::Left);

        tree.move_node(layout, b2, Direction::Right);
        tree.assert_children_are([a1, b1, b2, a3], root);
        let screen = rect(0, 0, 1000, 1000);
        assert_frames_are(
            tree.calculate_layout(layout, screen, &Config::default()),
            vec![
                (WindowId::new(1, 1), rect(0, 0, 250, 1000)),
                (WindowId::new(2, 1), rect(250, 0, 250, 1000)),
                (WindowId::new(2, 2), rect(500, 0, 250, 1000)),
                (WindowId::new(1, 3), rect(750, 0, 250, 1000)),
            ],
        );
    }

    #[test]
    fn move_node_removes_empty_containers() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        tree.assert_children_are([a1, a2, a3], root);

        tree.move_node(layout, b1, Direction::Right);
        tree.assert_children_are([a1, b1, a3], root);
    }

    #[test]
    fn remove_window_removes_unnecessary_containers() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let _b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let b2 = tree.add_window_under(layout, a2, WindowId::new(2, 2));
        let a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        tree.assert_children_are([a1, a2, a3], root);

        tree.remove_window(WindowId::new(2, 1));
        tree.assert_children_are([a1, b2, a3], root);
    }

    #[test]
    fn remove_window_removes_empty_containers() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let _b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        tree.assert_children_are([a1, a2, a3], root);

        tree.remove_window(WindowId::new(2, 1));
        tree.assert_children_are([a1, a3], root);
    }

    #[test]
    fn root_left_with_one_container_is_replaced_by_it() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let group = tree.add_container(root, ContainerKind::Stacked);
        let a = tree.add_window_under(layout, group, WindowId::new(1, 1));
        let b = tree.add_window_under(layout, group, WindowId::new(1, 2));
        tree.add_window_under(layout, root, WindowId::new(2, 1));

        tree.remove_window(WindowId::new(2, 1));
        assert_eq!(tree.root(layout), group);
        tree.assert_children_are([a, b], group);
        assert_eq!(tree.container_kind(group), ContainerKind::Stacked);
    }

    #[test]
    fn container_is_kept_over_its_parent() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let group = tree.add_container(root, ContainerKind::Stacked);
        let a = tree.add_window_under(layout, group, WindowId::new(1, 1));
        tree.add_window_under(layout, group, WindowId::new(1, 2));

        tree.remove_window(WindowId::new(1, 2));
        assert_eq!(tree.root(layout), group);
        tree.assert_children_are([a], group);
    }

    #[test]
    fn group_replacing_root_keeps_root_orientation() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout_with_orientation(Orientation::Vertical);
        let root = tree.root(layout);
        let group = tree.add_container(root, ContainerKind::Stacked);
        tree.add_window_under(layout, group, WindowId::new(1, 1));
        tree.add_window_under(layout, root, WindowId::new(2, 1));

        tree.remove_window(WindowId::new(2, 1));
        assert_eq!(tree.root(layout), group);
        tree.remove_window(WindowId::new(1, 1));
        assert_eq!(tree.container_kind(group), ContainerKind::Vertical);
    }

    #[test]
    fn replacing_selected_root_selects_new_root() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let group = tree.add_container(root, ContainerKind::Vertical);
        let a = tree.add_window_under(layout, group, WindowId::new(1, 1));
        tree.add_window_under(layout, root, WindowId::new(2, 1));
        tree.select(a);
        tree.select(root);
        assert_eq!(tree.selection(layout), root);

        tree.remove_window(WindowId::new(2, 1));
        assert_eq!(tree.selection(layout), group);
    }

    #[test]
    fn set_windows_for_app_adds_to_current_root() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let group = tree.add_container(root, ContainerKind::Stacked);
        let a = tree.add_window_under(layout, group, WindowId::new(1, 1));
        tree.add_window_under(layout, root, WindowId::new(1, 2));

        tree.set_windows_for_app(layout, 1, vec![WindowId::new(1, 1), WindowId::new(1, 3)]);
        assert_eq!(tree.root(layout), group);
        let d = tree.window_node(layout, WindowId::new(1, 3)).unwrap();
        tree.assert_children_are([a, d], group);
    }

    #[test]
    fn scroll_root_is_not_replaced() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_scroll_layout();
        let a = tree.add_window_to_scroll_column(layout, WindowId::new(1, 1), true);
        tree.add_window_to_scroll_column(layout, WindowId::new(2, 1), true);
        let column = tree.column_of(layout, a).unwrap();

        tree.remove_window(WindowId::new(2, 1));
        assert_eq!(tree.columns(layout), vec![column]);
        tree.assert_children_are([a], column);
    }

    #[test]
    fn remove_last_window_resets_root() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        tree.set_container_kind(root, ContainerKind::Stacked);
        tree.add_window_under(layout, root, WindowId::new(1, 1));

        tree.remove_window(WindowId::new(1, 1));
        assert_eq!(tree.container_kind(root), ContainerKind::Horizontal);
    }

    #[test]
    fn remove_last_window_keeps_the_root_orientation() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout_with_orientation(Orientation::Vertical);
        let root = tree.root(layout);
        tree.set_container_kind(root, ContainerKind::Stacked);
        tree.add_window_under(layout, root, WindowId::new(1, 1));

        tree.remove_window(WindowId::new(1, 1));
        assert_eq!(tree.container_kind(root), ContainerKind::Vertical);
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> CGRect {
        CGRect::new(
            CGPoint::new(f64::from(x), f64::from(y)),
            CGSize::new(f64::from(w), f64::from(h)),
        )
    }

    fn scene(tree: &LayoutTree, layout: LayoutId, screen: CGRect) -> Scene {
        Scene::of(screen, tree.calculate_layout(layout, screen, &Config::default()))
    }

    #[track_caller]
    fn assert_frames_are(
        left: impl IntoIterator<Item = (WindowId, CGRect)>,
        right: impl IntoIterator<Item = (WindowId, CGRect)>,
    ) {
        // Use BTreeMap for dedup and sorting.
        let left: BTreeMap<_, _> = left.into_iter().collect();
        let right: BTreeMap<_, _> = right.into_iter().collect();
        assert_eq!(left, right);
    }

    #[test]
    fn nest_in_container() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));

        // Calling on only child updates the (root) parent.
        assert_eq!(root, tree.nest_in_container(layout, a1, ContainerKind::Vertical));
        assert_eq!(ContainerKind::Vertical, tree.tree.data.size.kind(root));

        let a2 = tree.add_window_under(layout, root, WindowId::new(1, 2));
        tree.resize(a2, 0.10, Direction::Up);
        let orig_frames = tree.calculate_layout(layout, rect(0, 0, 1000, 1000), &Config::default());

        // Calling on child with siblings creates a new parent.
        // To keep the naming scheme consistent, rename the node a1 to b1
        // once it's nested a level deeper.
        tree.select(a1);
        let (b1, a1) = (a1, tree.nest_in_container(layout, a1, ContainerKind::Horizontal));
        tree.assert_children_are([a1, a2], root);
        tree.assert_children_are([b1], a1);
        assert_eq!(b1, tree.selection(layout));

        tree.select(a2);
        let (b2, a2) = (a2, tree.nest_in_container(layout, a2, ContainerKind::Horizontal));
        assert_eq!(b2, tree.selection(layout));
        tree.assert_children_are([a1, a2], root);
        tree.assert_children_are([b2], a2);
        assert_frames_are(
            orig_frames,
            tree.calculate_layout(layout, rect(0, 0, 1000, 1000), &Config::default()),
        );
        assert_eq!(b2, tree.selection(layout));

        // Calling on only child updates the (non-root) parent.
        assert_eq!(a2, tree.nest_in_container(layout, b2, ContainerKind::Horizontal));
        tree.assert_children_are([a1, a2], root);
        tree.assert_children_are([b2], a2);
        assert_eq!(b2, tree.selection(layout));

        // Calling on root works too.
        let (old_root, root) = (
            root,
            tree.nest_in_container(layout, root, ContainerKind::Vertical),
        );
        tree.assert_children_are([old_root], root);
        tree.assert_children_are([a1, a2], old_root);
        assert_eq!(b2, tree.selection(layout));

        let a3 = tree.add_window_under(layout, old_root, WindowId::new(1, 3));
        tree.assert_children_are([a1, a2, a3], old_root);
        assert_eq!(b2, tree.selection(layout));
    }

    #[test]
    fn balance() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let _b2 = tree.add_window_under(layout, a2, WindowId::new(2, 2));
        let screen = rect(0, 0, 1000, 1000);

        // Skew both levels of the tree.
        tree.resize(a1, 0.2, Direction::Right);
        tree.resize(b1, 0.2, Direction::Down);
        expect![[r#"
            ┌────────────────┬──────┐
            │ a1             │ b1   │
            │                │      │
            │                │      │
            │                │      │
            │                │      │
            │                │      │
            │                │      │
            │                ├──────┤
            │                │ b2   │
            │                │      │
            │                │      │
            └────────────────┴──────┘
        "#]]
        .assert_eq(&scene(&tree, layout, screen).draw());

        // Balancing the root evens out the nested container too.
        tree.balance(root);
        let scene = scene(&tree, layout, screen);
        scene.assert("a1").same_width_as("b1");
        scene.assert("b1").above("b2").same_size_as("b2");
    }

    #[test]
    fn resize_smart_resizes_the_group_a_window_is_in() {
        // ┌─────────┬─────┐
        // │ b1 / b2 │ a1  │
        // └─────────┴─────┘
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let group = tree.add_container(root, ContainerKind::Tabbed);
        let b1 = tree.add_window_under(layout, group, WindowId::new(2, 1));
        let _b2 = tree.add_window_under(layout, group, WindowId::new(2, 2));
        tree.add_window_under(layout, root, WindowId::new(1, 1));
        let screen = rect(0, 0, 1000, 1000);
        scene(&tree, layout, screen).assert("b1").left_of("a1").same_width_as("a1");

        // The window can't be resized within its group, so its group grows.
        assert!(tree.resize_smart(b1, 0.2));
        let scene = scene(&tree, layout, screen);
        scene.assert("b1").same_size_as("b2").wider_than("a1", 400.0);
    }

    #[test]
    fn resize() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let _b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let b2 = tree.add_container(a2, ContainerKind::Horizontal);
        let _c1 = tree.add_window_under(layout, b2, WindowId::new(3, 1));
        let c2 = tree.add_window_under(layout, b2, WindowId::new(3, 2));
        let _b3 = tree.add_window_under(layout, a2, WindowId::new(2, 3));
        let _a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        let screen = rect(0, 0, 3000, 3000);
        let config = &Config::default();

        let orig = tree.calculate_layout(layout, screen, config);
        expect![[r#"
            ┌───────┬───────┬───────┐
            │ a1    │ b1    │ a3    │
            │       │       │       │
            │       │       │       │
            │       ├───┬───┤       │
            │       │ c1│ c2│       │
            │       │   │   │       │
            │       │   │   │       │
            │       ├───┴───┤       │
            │       │ b3    │       │
            │       │       │       │
            │       │       │       │
            └───────┴───────┴───────┘
        "#]]
        .assert_eq(&scene(&tree, layout, screen).draw());

        // We may want to have a mode that adjusts sizes so that only the
        // requested edge is resized. Notice that the width is redistributed
        // between c1 and c2 here.
        tree.resize(c2, 0.01, Direction::Right);
        assert_frames_are(
            tree.calculate_layout(layout, screen, config),
            [
                (WindowId::new(1, 1), rect(0, 0, 1000, 3000)),
                (WindowId::new(2, 1), rect(1000, 0, 1030, 1000)),
                (WindowId::new(3, 1), rect(1000, 1000, 515, 1000)),
                (WindowId::new(3, 2), rect(1515, 1000, 515, 1000)),
                (WindowId::new(2, 3), rect(1000, 2000, 1030, 1000)),
                (WindowId::new(1, 3), rect(2030, 0, 970, 3000)),
            ],
        );

        tree.resize(c2, -0.01, Direction::Right);
        assert_frames_are(tree.calculate_layout(layout, screen, config), orig.clone());

        tree.resize(c2, 0.01, Direction::Left);
        assert_frames_are(
            tree.calculate_layout(layout, screen, config),
            [
                (WindowId::new(1, 1), rect(0, 0, 1000, 3000)),
                (WindowId::new(2, 1), rect(1000, 0, 1000, 1000)),
                (WindowId::new(3, 1), rect(1000, 1000, 470, 1000)),
                (WindowId::new(3, 2), rect(1470, 1000, 530, 1000)),
                (WindowId::new(2, 3), rect(1000, 2000, 1000, 1000)),
                (WindowId::new(1, 3), rect(2000, 0, 1000, 3000)),
            ],
        );

        tree.resize(c2, -0.01, Direction::Left);
        assert_frames_are(tree.calculate_layout(layout, screen, config), orig.clone());

        tree.resize(b2, 0.01, Direction::Right);
        assert_frames_are(
            tree.calculate_layout(layout, screen, config),
            [
                (WindowId::new(1, 1), rect(0, 0, 1000, 3000)),
                (WindowId::new(2, 1), rect(1000, 0, 1030, 1000)),
                (WindowId::new(3, 1), rect(1000, 1000, 515, 1000)),
                (WindowId::new(3, 2), rect(1515, 1000, 515, 1000)),
                (WindowId::new(2, 3), rect(1000, 2000, 1030, 1000)),
                (WindowId::new(1, 3), rect(2030, 0, 970, 3000)),
            ],
        );

        tree.resize(b2, -0.01, Direction::Right);
        assert_frames_are(tree.calculate_layout(layout, screen, config), orig.clone());

        tree.resize(a1, 0.01, Direction::Right);
        assert_frames_are(
            tree.calculate_layout(layout, screen, config),
            [
                (WindowId::new(1, 1), rect(0, 0, 1030, 3000)),
                (WindowId::new(2, 1), rect(1030, 0, 970, 1000)),
                (WindowId::new(3, 1), rect(1030, 1000, 485, 1000)),
                (WindowId::new(3, 2), rect(1515, 1000, 485, 1000)),
                (WindowId::new(2, 3), rect(1030, 2000, 970, 1000)),
                (WindowId::new(1, 3), rect(2000, 0, 1000, 3000)),
            ],
        );

        tree.resize(a1, -0.01, Direction::Right);
        assert_frames_are(tree.calculate_layout(layout, screen, config), orig.clone());

        tree.resize(a1, 0.01, Direction::Left);
        assert_frames_are(tree.calculate_layout(layout, screen, config), orig.clone());
        tree.resize(a1, -0.01, Direction::Left);
        assert_frames_are(tree.calculate_layout(layout, screen, config), orig.clone());
    }

    #[test]
    fn set_frame_from_resize() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let _b1 = tree.add_window_under(layout, a2, WindowId::new(2, 1));
        let b2 = tree.add_container(a2, ContainerKind::Horizontal);
        let c1 = tree.add_window_under(layout, b2, WindowId::new(3, 1));
        let _c2 = tree.add_window_under(layout, b2, WindowId::new(3, 2));
        let _b3 = tree.add_window_under(layout, a2, WindowId::new(2, 3));
        let _a3 = tree.add_window_under(layout, root, WindowId::new(1, 3));
        let screen = rect(0, 0, 3000, 3000);
        let config = &Config::default();
        println!("{}", tree.draw_tree(layout));

        let orig = tree.calculate_layout(layout, screen, config);
        let scene = scene(&tree, layout, screen);
        scene.assert("a1").left_of("b1").same_width_as("b1").same_width_as("a3");
        scene.assert("c1").below("b1").above("b3").same_size_as("c2");

        // Moves should be rejected and ignored.
        tree.set_frame_from_resize(
            c1,
            rect(1000, 1000, 500, 1000),
            rect(1000, 1100, 500, 1000),
            screen,
            config,
        );
        assert_frames_are(tree.calculate_layout(layout, screen, config), orig.clone());

        tree.set_frame_from_resize(
            a1,
            rect(0, 0, 1000, 3000),
            rect(0, 0, 1010, 3000),
            screen,
            config,
        );
        assert_frames_are(
            tree.calculate_layout(layout, screen, config),
            [
                (WindowId::new(1, 1), rect(0, 0, 1010, 3000)),
                (WindowId::new(2, 1), rect(1010, 0, 990, 1000)),
                (WindowId::new(3, 1), rect(1010, 1000, 495, 1000)),
                (WindowId::new(3, 2), rect(1505, 1000, 495, 1000)),
                (WindowId::new(2, 3), rect(1010, 2000, 990, 1000)),
                (WindowId::new(1, 3), rect(2000, 0, 1000, 3000)),
            ],
        );

        tree.set_frame_from_resize(
            a1,
            rect(0, 0, 1010, 3000),
            rect(0, 0, 1000, 3000),
            screen,
            config,
        );
        assert_frames_are(tree.calculate_layout(layout, screen, config), orig.clone());

        tree.set_frame_from_resize(
            c1,
            rect(1000, 1000, 500, 1000),
            rect(900, 900, 600, 1100),
            screen,
            config,
        );
        assert_frames_are(
            tree.calculate_layout(layout, screen, config),
            [
                (WindowId::new(1, 1), rect(0, 0, 900, 3000)),
                (WindowId::new(2, 1), rect(900, 0, 1100, 900)),
                // This may not be what we actually want; notice the width
                // increase is redistributed across c1 and c2. In any case it's
                // confusing to have something called set_frame that results in
                // a different frame than requested..
                (WindowId::new(3, 1), rect(900, 900, 550, 1100)),
                (WindowId::new(3, 2), rect(1450, 900, 550, 1100)),
                (WindowId::new(2, 3), rect(900, 2000, 1100, 1000)),
                (WindowId::new(1, 3), rect(2000, 0, 1000, 3000)),
            ],
        );
    }

    /// A drag moves the edge by as many pixels as the user dragged it, whatever
    /// the gap settings. Regression test for #227.
    #[test]
    fn set_frame_from_resize_tracks_the_user_with_gaps() {
        for gap in [0.0, 8.0, 40.0] {
            for &vertical in &[false, true] {
                let mut tree = LayoutTree::new();
                let layout = tree.create_layout();
                let root = tree.root(layout);
                if vertical {
                    tree.set_container_kind(root, ContainerKind::Vertical);
                }
                let _a = tree.add_window_under(layout, root, WindowId::new(1, 1));
                let _b = tree.add_window_under(layout, root, WindowId::new(1, 2));
                let _c = tree.add_window_under(layout, root, WindowId::new(1, 3));
                let screen = rect(0, 39, 1800, 1130);
                let mut config = Config::default();
                config.settings.outer_gap = gap;
                config.settings.inner_gap = gap;
                let node = tree.window_node(layout, WindowId::new(1, 2)).unwrap();

                let frame_of = |tree: &LayoutTree, wid| {
                    tree.calculate_layout(layout, screen, &config)
                        .into_iter()
                        .find(|&(w, _)| w == wid)
                        .unwrap()
                        .1
                };

                // Drag the middle window's leading edge in increments, as a
                // stream of AXWindowResized notifications would report it.
                let mut cur = frame_of(&tree, WindowId::new(1, 2));
                for _ in 0..5 {
                    let new = if vertical {
                        CGRect::new(
                            CGPoint::new(cur.origin.x, cur.origin.y + 17.),
                            CGSize::new(cur.size.width, cur.size.height - 17.),
                        )
                    } else {
                        CGRect::new(
                            CGPoint::new(cur.origin.x + 34., cur.origin.y),
                            CGSize::new(cur.size.width - 34., cur.size.height),
                        )
                    };
                    tree.set_frame_from_resize(node, cur, new, screen, &config);
                    assert_eq!(
                        frame_of(&tree, WindowId::new(1, 2)),
                        new,
                        "gap={gap} vertical={vertical}: layout disagrees with the user's frame"
                    );
                    cur = new;
                }
            }
        }
    }

    #[test]
    fn visible_windows_under_simple() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let _a1 = tree.add_window_under(layout, root, w(1, 1));
        let _a2 = tree.add_window_under(layout, root, w(1, 2));
        let _a3 = tree.add_window_under(layout, root, w(1, 3));

        let mut windows = tree.visible_windows_under(root);
        windows.sort();
        assert_eq!(windows, vec![w(1, 1), w(1, 2), w(1, 3)]);

        let windows = tree.visible_windows_under(_a1);
        assert_eq!(windows, vec![w(1, 1)]);
    }

    #[test]
    fn visible_windows_under_with_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        let group = tree.add_container(root, ContainerKind::Stacked);
        let _tab1 = tree.add_window_under(layout, group, w(1, 1));
        let tab2 = tree.add_window_under(layout, group, w(1, 2));
        let _tab3 = tree.add_window_under(layout, group, w(1, 3));

        tree.select(tab2);

        // visible_windows_under should only return the selected tab from the group
        let windows = tree.visible_windows_under(group);
        assert_eq!(windows, vec![w(1, 2)]);

        // Add another non-group window
        let _a1 = tree.add_window_under(layout, root, w(2, 1));

        let mut windows = tree.visible_windows_under(root);
        windows.sort();
        assert_eq!(windows, vec![w(1, 2), w(2, 1)]);
    }

    #[test]
    fn visible_windows_under_nested_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Create nested group structure
        let outer_group = tree.add_container(root, ContainerKind::Stacked);
        let inner_group = tree.add_container(outer_group, ContainerKind::Tabbed);
        let tab1 = tree.add_window_under(layout, inner_group, w(1, 1));
        let _tab2 = tree.add_window_under(layout, inner_group, w(1, 2));
        let _outer_tab = tree.add_window_under(layout, outer_group, w(2, 1));

        // Select tab1 in inner group - this should set up the selection path so
        // that outer_group has inner_group selected, and inner_group has tab1
        // selected.
        tree.select(tab1);

        let windows = tree.visible_windows_under(outer_group);
        assert_eq!(windows, vec![w(1, 1)]);
    }

    #[test]
    fn select_returning_surfaced_windows_no_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, w(1, 1));
        let a2 = tree.add_window_under(layout, root, w(1, 2));

        // Selecting in a non-group structure should return only the selected window.
        let windows = tree.select_returning_surfaced_windows(a1);
        assert_eq!(windows, vec![w(1, 1)]);

        let windows = tree.select_returning_surfaced_windows(a2);
        assert_eq!(windows, vec![w(1, 2)]);
    }

    #[test]
    fn select_returning_surfaced_windows_with_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        let group = tree.add_container(root, ContainerKind::Stacked);
        let tab1 = tree.add_window_under(layout, group, w(1, 1));
        let tab2 = tree.add_window_under(layout, group, w(1, 2));
        let _tab3 = tree.add_window_under(layout, group, w(1, 3));
        tree.select(tab1);

        // Selecting tab2 should return all visible windows under the group
        let windows = tree.select_returning_surfaced_windows(tab2);
        assert_eq!(windows, vec![w(1, 2)]);
        assert_eq!(tree.selection(layout), tab2);
    }

    #[test]
    fn select_returning_surfaced_windows_nested_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Create nested structure with groups
        let container = tree.add_container(root, ContainerKind::Horizontal);
        let group1 = tree.add_container(container, ContainerKind::Tabbed);
        let tab1 = tree.add_window_under(layout, group1, w(1, 1));
        let _tab2 = tree.add_window_under(layout, group1, w(1, 2));

        let group2 = tree.add_container(container, ContainerKind::Stacked);
        let tab3 = tree.add_container(group2, ContainerKind::Horizontal);
        let tab3_1 = tree.add_window_under(layout, tab3, w(2, 1));
        let _tab3_2 = tree.add_window_under(layout, tab3, w(2, 2));
        let _tab4 = tree.add_window_under(layout, group2, w(2, 3));

        tree.select(tab1);

        // Now select tab3 in group2 - this should reveal the group containing tab3
        let mut windows = tree.select_returning_surfaced_windows(tab3_1);
        windows.sort();
        assert_eq!(windows, vec![w(2, 1), w(2, 2)]);
        assert_eq!(tree.selection(layout), tab3_1);
    }

    #[test]
    fn select_returning_surfaced_windows_highest_group_revealed() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Create deeply nested groups
        let outer_group = tree.add_container(root, ContainerKind::Stacked);
        let middle_container = tree.add_container(outer_group, ContainerKind::Horizontal);
        let inner_group = tree.add_container(middle_container, ContainerKind::Stacked);
        let tab1 = tree.add_window_under(layout, inner_group, w(1, 1));
        let tab2 = tree.add_window_under(layout, inner_group, w(1, 2));
        let _other_window = tree.add_window_under(layout, middle_container, w(2, 1));
        let outer_tab = tree.add_window_under(layout, outer_group, w(3, 1));

        tree.select(tab1);

        // Should surface windows from the inner group since that's the highest
        // group that changed.
        let windows = tree.select_returning_surfaced_windows(tab2);
        assert_eq!(windows, vec![w(1, 2)]);

        tree.select(outer_tab);

        // Should surface any visible windows in middle_container.
        let mut windows = tree.select_returning_surfaced_windows(tab2);
        windows.sort();
        assert_eq!(windows, vec![w(1, 2), w(2, 1)]);
    }

    #[test]
    fn traverse_scroll_wrapping_wraps_right() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_scroll_layout();
        let w1 = tree.add_window_to_scroll_column(layout, w(1, 1), true);
        tree.select(w1);
        let w2 = tree.add_window_to_scroll_column(layout, w(1, 2), true);
        tree.select(w2);
        let w3 = tree.add_window_to_scroll_column(layout, w(1, 3), true);
        tree.select(w3);

        let result = tree.traverse_scroll_wrapping(layout, w3, Direction::Right);
        assert_eq!(result, Some(w1));
    }

    #[test]
    fn traverse_scroll_wrapping_wraps_left() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_scroll_layout();
        let w1 = tree.add_window_to_scroll_column(layout, w(1, 1), true);
        tree.select(w1);
        let w2 = tree.add_window_to_scroll_column(layout, w(1, 2), true);
        tree.select(w2);
        let _w3 = tree.add_window_to_scroll_column(layout, w(1, 3), true);

        let result = tree.traverse_scroll_wrapping(layout, w1, Direction::Left);
        assert!(result.is_some());
    }

    #[test]
    fn traverse_scroll_wrapping_single_column_returns_none() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_scroll_layout();
        let w1 = tree.add_window_to_scroll_column(layout, w(1, 1), true);

        let result = tree.traverse_scroll_wrapping(layout, w1, Direction::Right);
        assert_eq!(result, None);
    }

    #[test]
    fn traverse_scroll_wrapping_empty_returns_none() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_scroll_layout();
        let root = tree.root(layout);

        let result = tree.traverse_scroll_wrapping(layout, root, Direction::Right);
        assert_eq!(result, None);
    }

    #[test]
    fn is_visible_without_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let a1 = tree.add_window_under(layout, root, w(1, 1));
        let a2 = tree.add_window_under(layout, root, w(1, 2));

        assert!(tree.is_visible(root));
        assert!(tree.is_visible(a1));
        assert!(tree.is_visible(a2));
    }

    #[test]
    fn is_visible_with_group() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let group = tree.add_container(root, ContainerKind::Stacked);
        let tab1 = tree.add_window_under(layout, group, w(1, 1));
        let tab2 = tree.add_window_under(layout, group, w(1, 2));
        let tab3 = tree.add_window_under(layout, group, w(1, 3));

        tree.select(tab2);

        assert!(tree.is_visible(root));
        assert!(tree.is_visible(group));
        assert!(!tree.is_visible(tab1));
        assert!(tree.is_visible(tab2));
        assert!(!tree.is_visible(tab3));
    }

    #[test]
    fn is_visible_nested_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let outer_group = tree.add_container(root, ContainerKind::Stacked);
        let inner_group = tree.add_container(outer_group, ContainerKind::Tabbed);
        let tab1 = tree.add_window_under(layout, inner_group, w(1, 1));
        let tab2 = tree.add_window_under(layout, inner_group, w(1, 2));
        let outer_tab = tree.add_window_under(layout, outer_group, w(2, 1));

        // Select tab1: inner_group selects tab1, outer_group selects inner_group.
        tree.select(tab1);
        assert!(tree.is_visible(tab1));
        assert!(!tree.is_visible(tab2));
        assert!(!tree.is_visible(outer_tab));

        // Select outer_tab: outer_group no longer selects inner_group.
        tree.select(outer_tab);
        assert!(!tree.is_visible(tab1));
        assert!(!tree.is_visible(tab2));
        assert!(tree.is_visible(outer_tab));
    }

    #[test]
    fn add_window_before_and_restore_proportion() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Sole window has no sibling proportion to preserve.
        let w1 = tree.add_window_under(layout, root, w(1, 1));
        assert_eq!(tree.node_proportion(w1), None);
        assert_eq!(tree.sibling_windows(w1), (None, None));

        let w2 = tree.add_window_after(layout, w1, w(1, 2));
        tree.set_node_proportion(w1, 0.3);
        let prop = tree.node_proportion(w1).unwrap();
        assert!((prop - 0.3).abs() < 1e-4, "got {prop}");
        assert_eq!(tree.sibling_windows(w1), (None, Some(w(1, 2))));

        tree.remove_window_from(layout, w(1, 1));
        let restored = tree.add_window_before(layout, w2, w(1, 1));
        tree.set_node_proportion(restored, prop);
        let screen = rect(0, 0, 1000, 1000);
        assert_eq!(
            tree.calculate_layout(layout, screen, &Config::default()),
            vec![
                (w(1, 1), rect(0, 0, 300, 1000)),
                (w(1, 2), rect(300, 0, 700, 1000)),
            ]
        );
    }

    #[test]
    fn insert_scroll_column_places_next_to_anchor_with_weight() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_scroll_layout();
        let w1 = tree.insert_scroll_column(layout, w(1, 1), None, 0.4);
        let w2 = tree.insert_scroll_column(layout, w(1, 2), Some((w1, SiblingSide::After)), 0.6);
        let w3 = tree.insert_scroll_column(layout, w(1, 3), Some((w2, SiblingSide::Before)), 0.5);
        let weights: Vec<_> =
            tree.columns(layout).into_iter().map(|col| tree.weight(col)).collect();
        let ordered: Vec<_> = tree
            .windows_in_order(layout)
            .into_iter()
            .filter_map(|n| tree.window_at(n))
            .collect();
        assert_eq!(tree.window_at(w3), Some(w(1, 3)));
        assert_eq!(ordered, vec![w(1, 1), w(1, 3), w(1, 2)]);
        assert_eq!(weights.len(), 3);
        assert!((weights[0] - 0.4).abs() < 1e-6);
        assert!((weights[1] - 0.5).abs() < 1e-6);
        assert!((weights[2] - 0.6).abs() < 1e-6);
    }
}
