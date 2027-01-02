// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

use core::fmt::Debug;
use std::mem;

use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use serde::{Deserialize, Serialize};

use super::layout_tree::TreeEvent;
use super::selection::Selection;
use super::tree::{NodeId, NodeMap};
use crate::config::Config;
use crate::sys::geometry::{CGRectExt, Round};
use crate::sys::window_server::WindowId;

#[derive(Default, Serialize, Deserialize)]
pub struct Size {
    info: slotmap::SecondaryMap<NodeId, LayoutInfo>,
}

#[allow(unused)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerKind {
    #[default]
    Horizontal,
    Vertical,
    Tabbed,
    Stacked,
}

impl ContainerKind {
    pub fn from(orientation: Orientation) -> Self {
        match orientation {
            Orientation::Horizontal => ContainerKind::Horizontal,
            Orientation::Vertical => ContainerKind::Vertical,
        }
    }

    pub fn group(orientation: Orientation) -> Self {
        match orientation {
            Orientation::Horizontal => ContainerKind::Tabbed,
            Orientation::Vertical => ContainerKind::Stacked,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    Horizontal,
    Vertical,
}

impl ContainerKind {
    pub fn orientation(self) -> Orientation {
        use ContainerKind::*;
        match self {
            Horizontal | Tabbed => Orientation::Horizontal,
            Vertical | Stacked => Orientation::Vertical,
        }
    }

    pub fn is_group(self) -> bool {
        use ContainerKind::*;
        match self {
            Stacked | Tabbed => true,
            _ => false,
        }
    }

    /// Returns the kind with the opposite orientation.
    pub fn flip(self) -> Self {
        use ContainerKind::*;
        match self {
            Horizontal => Vertical,
            Vertical => Horizontal,
            Tabbed => Stacked,
            Stacked => Tabbed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    pub(super) fn orientation(self) -> Orientation {
        use Direction::*;
        match self {
            Left | Right => Orientation::Horizontal,
            Up | Down => Orientation::Vertical,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GroupBarInfo {
    pub node_id: NodeId,
    pub container_kind: ContainerKind,
    /// The window each child shows: the child itself, or the window most
    /// recently selected within it.
    pub windows: Vec<WindowId>,
    /// Index of the currently selected window
    pub selected_index: usize,
    /// Whether this group should be visible
    pub is_visible: bool,
    /// Whether this group is in the selection path
    pub is_selected: bool,
    /// Frame reserved for the indicator bar.
    pub indicator_frame: CGRect,
    /// Whether this bar is on top of other windows in the layout.
    ///
    /// Always set to true by us; higher layers set to false if there are
    /// floating windows.
    pub is_on_top: bool,
}

// TODO:
//
// It'd be much easier to only move specific edges if we keep the min edge
// of each child (relative to the parent, from 0 to 1). Then we just need
// to adjust this edge, and preserve the invariant that no edge is greater
// than the following edge.
//
// Calculating the size of a single node is easy and just needs to look at the
// next sibling.
//
// Proportional changes would no longer happen by default, but should still be
// relatively easy. Just keep a count of children, and we can adjust each child's
// size in a single scan.
//
// This seems *way* simpler than trying to fix up a proportionate representation
// to create a single edge change.
//
// Actually, on second thought, this would still create proportional resizes of
// children. To prevent that we would need the edges to be absolute (relative
// to the root) and traverse *recursively* when one is modified, fixing up any
// edges that violate our invariant.
//
// This might still be overall simpler than the resize logic would need to be
// for the proportionate case, but it feels more like we are distributing the
// complexity rather than reducing it.

#[derive(Default, Debug, Serialize, Deserialize, Clone)]
struct LayoutInfo {
    /// The share of the parent's size taken up by this node; 1.0 by default.
    size: f32,
    /// The total size of all children.
    total: f32,
    /// The orientation of this node. Not used for leaf nodes.
    kind: ContainerKind,
    /// The last ungrouped layout of this node.
    last_ungrouped_kind: ContainerKind,
    /// Whether the node is fullscreen.
    #[serde(default)]
    is_fullscreen: bool,
}

impl Size {
    pub(super) fn handle_event(&mut self, map: &NodeMap, event: TreeEvent) {
        match event {
            TreeEvent::AddedToForest(node) => {
                self.info.insert(node, LayoutInfo::default());
            }
            TreeEvent::AddedToParent(node) => {
                let parent = node.parent(map).unwrap();
                self.info[node].size = 1.0;
                self.info[parent].total += 1.0;
            }
            TreeEvent::Copied { src, dest } => {
                self.info.insert(dest, self.info[src].clone());
            }
            TreeEvent::RemovingFromParent(node) => {
                self.info[node.parent(map).unwrap()].total -= self.info[node].size;
            }
            TreeEvent::RemovedFromForest(node) => {
                self.info.remove(node);
            }
        }
    }

    pub(super) fn assume_size_of(&mut self, new: NodeId, old: NodeId, map: &NodeMap) {
        assert_eq!(new.parent(map), old.parent(map));
        let parent = new.parent(map).unwrap();
        self.info[parent].total -= self.info[new].size;
        self.info[new].size = mem::replace(&mut self.info[old].size, 0.0);
    }

    /// Gives a group the orientation `old` would return to when ungrouped.
    pub(super) fn assume_orientation_of(&mut self, new: NodeId, old: NodeId) {
        if self.info[new].kind.is_group() {
            self.info[new].last_ungrouped_kind = self.info[old].last_ungrouped_kind;
        }
    }

    pub(super) fn set_kind(&mut self, node: NodeId, kind: ContainerKind) {
        self.info[node].kind = kind;
        if !kind.is_group() {
            self.info[node].last_ungrouped_kind = kind;
        }
    }

    pub(super) fn reset_layout(&mut self, node: NodeId) {
        let info = &mut self.info[node];
        info.kind = info.last_ungrouped_kind;
        info.is_fullscreen = false;
    }

    pub(super) fn kind(&self, node: NodeId) -> ContainerKind {
        self.info[node].kind
    }

    pub(super) fn last_ungrouped_kind(&self, node: NodeId) -> ContainerKind {
        self.info[node].last_ungrouped_kind
    }

    pub(super) fn proportion(&self, map: &NodeMap, node: NodeId) -> Option<f64> {
        let Some(parent) = node.parent(map) else { return None };
        Some(f64::from(self.info[node].size) / f64::from(self.info[parent].total))
    }

    pub(super) fn total(&self, node: NodeId) -> f64 {
        f64::from(self.info[node].total)
    }

    pub(super) fn weight(&self, node: NodeId) -> f32 {
        self.info[node].size
    }

    pub(super) fn take_share(&mut self, map: &NodeMap, node: NodeId, from: NodeId, share: f32) {
        assert_eq!(node.parent(map), from.parent(map));
        let share = share.min(self.info[from].size);
        let share = share.max(-self.info[node].size);
        self.info[from].size -= share;
        self.info[node].size += share;
    }

    pub(super) fn set_weight(&mut self, node: NodeId, weight: f32, map: &NodeMap) {
        let old = self.info[node].size;
        self.info[node].size = weight;
        if let Some(parent) = node.parent(map) {
            self.info[parent].total += weight - old;
        }
    }

    pub(super) fn set_fullscreen(&mut self, node: NodeId, is_fullscreen: bool) {
        self.info[node].is_fullscreen = is_fullscreen;
    }

    pub(super) fn is_fullscreen(&mut self, node: NodeId) -> bool {
        self.info[node].is_fullscreen
    }

    pub(super) fn debug(&self, node: NodeId, is_container: bool) -> String {
        let info = &self.info[node];
        let fullscreen = if info.is_fullscreen {
            "; fullscreen"
        } else {
            ""
        };
        if is_container {
            format!(
                "{:?} [size {} total={}{fullscreen}]",
                info.kind, info.size, info.total
            )
        } else {
            format!("[size {}{fullscreen}]", info.size)
        }
    }

    pub(super) fn get_sizes(
        &self,
        map: &NodeMap,
        window: &super::window::Window,
        selection: &Selection,
        config: &Config,
        root: NodeId,
        screen: CGRect,
        is_scroll: bool,
    ) -> Vec<(WindowId, CGRect)> {
        let mut sizes = vec![];
        Visitor {
            map,
            size: self,
            window,
            selection,
            fullscreen_nodes: &[],
            config,
            screen,
            is_scroll,
            sizes: &mut sizes,
            groups: None,
            target: None,
            target_rect: None,
        }
        .visit(root, screen);
        sizes
    }

    /// Returns the rect the layout assigns to `node`.
    ///
    /// `node` must be reachable from `root`.
    pub(super) fn get_node_rect(
        &self,
        map: &NodeMap,
        window: &super::window::Window,
        selection: &Selection,
        config: &Config,
        root: NodeId,
        screen: CGRect,
        is_scroll: bool,
        node: NodeId,
    ) -> Option<CGRect> {
        let mut sizes = vec![];
        Visitor {
            map,
            size: self,
            window,
            selection,
            fullscreen_nodes: &[],
            config,
            screen,
            is_scroll,
            sizes: &mut sizes,
            groups: None,
            target: Some(node),
            target_rect: None,
        }
        .visit(root, screen)
    }

    /// The extent, along `parent`'s orientation, that one unit of `parent`'s
    /// total weight is worth in its children's frames.
    ///
    /// The inner gaps between children are subtracted first, since they are not
    /// distributed by weight.
    pub(super) fn pixels_per_weight(
        &self,
        map: &NodeMap,
        parent: NodeId,
        parent_rect: CGRect,
        config: &Config,
        is_scroll_root: bool,
    ) -> f64 {
        let extent = match self.kind(parent).orientation() {
            Orientation::Horizontal => parent_rect.size.width,
            Orientation::Vertical => parent_rect.size.height,
        };
        let total = self.total(parent);
        // Mirrors the inputs `Visitor` gives to `solve_sizes`.
        let available = if is_scroll_root {
            total * extent
        } else {
            extent
        };
        let count = parent.children(map).count() as f64;
        let usable = available - config.settings.inner_gap * (count - 1.0).max(0.0);
        usable / total
    }

    pub(super) fn get_sizes_and_groups(
        &self,
        map: &NodeMap,
        window: &super::window::Window,
        selection: &Selection,
        config: &Config,
        root: NodeId,
        screen: CGRect,
        is_scroll: bool,
    ) -> (Vec<(WindowId, CGRect)>, Vec<GroupBarInfo>) {
        let mut sizes = vec![];
        let mut groups = vec![];
        let fullscreen_nodes = &self.visible_fullscreen_nodes(map, selection, root);
        Visitor {
            map,
            size: self,
            window,
            selection,
            fullscreen_nodes,
            config,
            screen,
            is_scroll,
            sizes: &mut sizes,
            groups: Some(&mut groups),
            target: None,
            target_rect: None,
        }
        .visit(root, screen);
        (sizes, groups)
    }

    fn visible_fullscreen_nodes(
        &self,
        map: &NodeMap,
        selection: &Selection,
        root: NodeId,
    ) -> Vec<NodeId> {
        let mut fullscreen_nodes = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            // Exclude `root` since it already spans the full screen.
            if node != root && self.info.get(node).is_some_and(|i| i.is_fullscreen) {
                fullscreen_nodes.push(node);
            }
            // Only descend into the selected child of a group so fullscreen
            // windows in unselected tabs don't hide visible group bars.
            if self.info.get(node).is_some_and(|i| i.kind.is_group()) {
                stack.extend(selection.last_selection(map, node));
            } else {
                stack.extend(node.children(map));
            }
        }
        fullscreen_nodes
    }
}

struct Visitor<'a, 'out> {
    map: &'a NodeMap,
    size: &'a Size,
    window: &'a super::window::Window,
    selection: &'a Selection,
    fullscreen_nodes: &'a [NodeId],
    config: &'a Config,
    screen: CGRect,
    is_scroll: bool,
    sizes: &'out mut Vec<(WindowId, CGRect)>,
    groups: Option<&'out mut Vec<GroupBarInfo>>,
    /// If set, the rect assigned to this node is recorded in `target_rect`.
    target: Option<NodeId>,
    target_rect: Option<CGRect>,
}

impl<'a, 'out> Visitor<'a, 'out> {
    fn visit(mut self, root: NodeId, rect: CGRect) -> Option<CGRect> {
        let rect = rect.inset(self.config.settings.outer_gap);
        self.visit_node(root, rect, true, false, true);
        self.target_rect
    }

    /// The window shown for `node`: its own, or that of its last selected
    /// descendant.
    fn shown_window(&self, mut node: NodeId) -> Option<WindowId> {
        loop {
            if let Some(wid) = self.window.at(node) {
                return Some(wid);
            }
            node = self
                .selection
                .last_selection(self.map, node)
                .or_else(|| node.first_child(self.map))?;
        }
    }

    fn visit_node(
        &mut self,
        node: NodeId,
        rect: CGRect,
        is_in_visibility_path: bool,
        in_fullscreen: bool,
        is_selected: bool,
    ) {
        let info = &self.size.info[node];
        let in_fullscreen = in_fullscreen || self.fullscreen_nodes.contains(&node);
        let rect = if info.is_fullscreen {
            self.screen.inset(self.config.settings.outer_gap)
        } else {
            rect
        };

        if self.target == Some(node) {
            self.target_rect = Some(rect);
        }

        if let Some(wid) = self.window.at(node) {
            debug_assert!(
                node.children(self.map).next().is_none(),
                "non-leaf node with window id"
            );
            self.sizes.push((wid, rect));
            return;
        }

        use ContainerKind::*;
        match info.kind {
            Tabbed | Stacked => {
                let (group_frame, indicator_frame) =
                    size_with_group_indicator(rect, info.kind, &self.config.settings.group_bars);

                let has_fullscreen_descendant = self
                    .fullscreen_nodes
                    .iter()
                    .any(|&fs| fs != node && fs.ancestors(self.map).any(|a| a == node));
                // If a node is fullscreen only its descendants can be visible,
                // and a group is obscured if any of its own descendants is
                // fullscreen.
                let is_visible = is_in_visibility_path
                    && !has_fullscreen_descendant
                    && (self.fullscreen_nodes.is_empty() || in_fullscreen);

                let selected_child = self.selection.last_selection(self.map, node);
                let mut selected_index = 0;
                let mut windows = Vec::new();
                for child in node.children(self.map) {
                    let selected = selected_child == Some(child);
                    let shown = self.shown_window(child);
                    debug_assert!(shown.is_some(), "group child {child:?} shows no window");
                    // Tabs are indexed by their position in `windows`, so a
                    // child without a window gets no tab.
                    if selected {
                        selected_index = windows.len();
                    }
                    windows.extend(shown);

                    self.visit_node(
                        child,
                        group_frame,
                        is_in_visibility_path && selected,
                        in_fullscreen,
                        is_selected && selected,
                    );
                }

                debug_assert!(!windows.is_empty(), "empty group {node:?}");
                let selected_index = selected_index.min(windows.len().saturating_sub(1));
                if let Some(groups) = self.groups.as_deref_mut()
                    && let Some(indicator_frame) = indicator_frame
                {
                    groups.push(GroupBarInfo {
                        node_id: node,
                        container_kind: info.kind,
                        indicator_frame,
                        windows,
                        selected_index,
                        is_visible,
                        is_selected,
                        is_on_top: true,
                    });
                }
            }
            Horizontal => {
                let inner_gap = self.config.settings.inner_gap;
                let local_selection = self.selection.local_selection(self.map, node);
                let children: Vec<NodeId> = node.children(self.map).collect();

                let aspect_max_width = if children.len() == 1 {
                    self.config
                        .settings
                        .experimental
                        .scroll
                        .aspect_ratio()
                        .map(|ar| rect.size.height * (ar.width / ar.height))
                } else {
                    None
                };

                let inputs: Vec<super::scroll_constraints::WindowInput> = children
                    .iter()
                    .map(|&child| super::scroll_constraints::WindowInput {
                        weight: f64::from(self.size.info[child].size),
                        min_size: if self.is_scroll {
                            super::scroll_constraints::MIN_WINDOW_SIZE
                        } else {
                            1.0
                        },
                        max_size: aspect_max_width,
                        fixed_size: None,
                    })
                    .collect();

                let total_weight: f64 = inputs.iter().map(|i| i.weight).sum();
                let virtual_width = if self.is_scroll {
                    total_weight * rect.size.width
                } else {
                    rect.size.width
                };
                let outputs =
                    super::scroll_constraints::solve_sizes(&inputs, virtual_width, inner_gap);

                let mut x = rect.origin.x;
                for (&child, output) in children.iter().zip(outputs.iter()) {
                    let rect = CGRect {
                        origin: CGPoint { x, y: rect.origin.y },
                        size: CGSize {
                            width: output.size,
                            height: rect.size.height,
                        },
                    }
                    .round();
                    self.visit_node(
                        child,
                        rect,
                        is_in_visibility_path,
                        in_fullscreen,
                        is_selected && local_selection == Some(child),
                    );
                    x = rect.max().x + inner_gap;
                }
            }
            Vertical => {
                let inner_gap = self.config.settings.inner_gap;
                let local_selection = self.selection.local_selection(self.map, node);
                let children: Vec<NodeId> = node.children(self.map).collect();

                let inputs: Vec<super::scroll_constraints::WindowInput> = children
                    .iter()
                    .map(|&child| super::scroll_constraints::WindowInput {
                        weight: f64::from(self.size.info[child].size),
                        min_size: if self.is_scroll {
                            super::scroll_constraints::MIN_WINDOW_SIZE
                        } else {
                            1.0
                        },
                        max_size: None,
                        fixed_size: None,
                    })
                    .collect();

                let outputs =
                    super::scroll_constraints::solve_sizes(&inputs, rect.size.height, inner_gap);

                let mut y = rect.origin.y;
                for (&child, output) in children.iter().zip(outputs.iter()) {
                    let rect = CGRect {
                        origin: CGPoint { x: rect.origin.x, y },
                        size: CGSize {
                            width: rect.size.width,
                            height: output.size,
                        },
                    }
                    .round();
                    self.visit_node(
                        child,
                        rect,
                        is_in_visibility_path,
                        in_fullscreen,
                        is_selected && local_selection == Some(child),
                    );
                    y = rect.max().y + inner_gap;
                }
            }
        }
    }
}

/// Calculate frames for group and indicator, reserving space for the indicator
fn size_with_group_indicator(
    rect: CGRect,
    container_kind: ContainerKind,
    config: &crate::config::GroupBars,
) -> (CGRect, Option<CGRect>) {
    use crate::config::{HorizontalPlacement, VerticalPlacement};

    if !config.enable {
        return (rect, None);
    }

    let thickness = config.effective_thickness();
    let CGRect { origin, size } = rect;
    // The bar and the gap between it and the group's windows, limited to the
    // space the group has along the bar's axis.
    let available = match container_kind {
        ContainerKind::Stacked => size.width,
        _ => size.height,
    };
    let reserved = (thickness + config.gap).clamp(0.0, available.max(0.0));
    let rect = |x, y, width, height| CGRect::new(CGPoint::new(x, y), CGSize::new(width, height));

    match container_kind {
        ContainerKind::Tabbed => match config.horizontal_placement {
            HorizontalPlacement::Top => (
                rect(origin.x, origin.y + reserved, size.width, size.height - reserved),
                Some(rect(origin.x, origin.y, size.width, thickness)),
            ),
            HorizontalPlacement::Bottom => (
                rect(origin.x, origin.y, size.width, size.height - reserved),
                Some(rect(
                    origin.x,
                    origin.y + size.height - thickness,
                    size.width,
                    thickness,
                )),
            ),
        },
        ContainerKind::Stacked => match config.vertical_placement {
            VerticalPlacement::Left => (
                rect(origin.x + reserved, origin.y, size.width - reserved, size.height),
                Some(rect(origin.x, origin.y, thickness, size.height)),
            ),
            VerticalPlacement::Right => (
                rect(origin.x, origin.y, size.width - reserved, size.height),
                Some(rect(
                    origin.x + size.width - thickness,
                    origin.y,
                    thickness,
                    size.height,
                )),
            ),
        },
        _ => (rect(origin.x, origin.y, size.width, size.height), None),
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::model::LayoutTree;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> CGRect {
        CGRect::new(
            CGPoint::new(f64::from(x), f64::from(y)),
            CGSize::new(f64::from(w), f64::from(h)),
        )
    }

    #[test]
    fn it_lays_out_windows_proportionally() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let _a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let a2 = tree.add_container(root, ContainerKind::Vertical);
        let _b1 = tree.add_window_under(layout, a2, WindowId::new(1, 2));
        let _b2 = tree.add_window_under(layout, a2, WindowId::new(1, 3));
        let _a3 = tree.add_window_under(layout, root, WindowId::new(1, 4));

        let screen = rect(0, 0, 3000, 1000);
        let (mut frames, groups) =
            tree.calculate_layout_and_groups(layout, screen, &Config::default());
        frames.sort_by_key(|&(wid, _)| wid);
        assert_eq!(
            frames,
            vec![
                (WindowId::new(1, 1), rect(0, 0, 1000, 1000)),
                (WindowId::new(1, 2), rect(1000, 0, 1000, 500)),
                (WindowId::new(1, 3), rect(1000, 500, 1000, 500)),
                (WindowId::new(1, 4), rect(2000, 0, 1000, 1000)),
            ]
        );
        assert_eq!(groups.len(), 0);
    }

    #[test]
    fn it_collects_group_information_for_tabbed_containers() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let _a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));

        // Create a tabbed group with 3 windows
        let tabbed_group = tree.add_container(root, ContainerKind::Tabbed);
        let _tab1 = tree.add_window_under(layout, tabbed_group, WindowId::new(2, 1));
        let _tab2 = tree.add_window_under(layout, tabbed_group, WindowId::new(2, 2));
        let _tab3 = tree.add_window_under(layout, tabbed_group, WindowId::new(2, 3));

        let _a3 = tree.add_window_under(layout, root, WindowId::new(3, 1));

        let screen = rect(0, 0, 3000, 1000);
        let config = Config::default();
        let (frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);

        assert_eq!(frames.len(), 5);
        assert_eq!(groups.len(), 1);

        let group = &groups[0];
        assert_eq!(group.node_id, tabbed_group);
        assert_eq!(group.container_kind, ContainerKind::Tabbed);
        assert_eq!(
            group.windows,
            [
                WindowId::new(2, 1),
                WindowId::new(2, 2),
                WindowId::new(2, 3)
            ]
        );
        assert_eq!(group.selected_index, 0); // First child selected by default
        assert_eq!(group.is_visible, true); // Root level group is visible
    }

    #[test]
    fn it_collects_group_information_for_stacked_containers() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Create a stacked group with 2 windows
        let stacked_group = tree.add_container(root, ContainerKind::Stacked);
        let _child1 = tree.add_window_under(layout, stacked_group, WindowId::new(1, 1));
        let _child2 = tree.add_window_under(layout, stacked_group, WindowId::new(1, 2));
        tree.select(_child2);

        let screen = rect(0, 0, 1000, 1000);
        let config = Config::default();
        let (frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);

        assert_eq!(frames.len(), 2);
        assert_eq!(groups.len(), 1);

        let group = &groups[0];
        assert_eq!(group.node_id, stacked_group);
        assert_eq!(group.container_kind, ContainerKind::Stacked);
        assert_eq!(group.windows, [WindowId::new(1, 1), WindowId::new(1, 2)]);
        assert_eq!(group.selected_index, 1);
        assert_eq!(group.is_visible, true);
    }

    #[test]
    fn it_tracks_visibility_for_nested_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Create outer tabbed group
        let outer_group = tree.add_container(root, ContainerKind::Tabbed);
        let _outer_tab1 = tree.add_window_under(layout, outer_group, WindowId::new(1, 1));

        // Create inner stacked group as second tab (not selected)
        let inner_group = tree.add_container(outer_group, ContainerKind::Stacked);
        let _inner_stack1 = tree.add_window_under(layout, inner_group, WindowId::new(2, 1));
        let _inner_stack2 = tree.add_window_under(layout, inner_group, WindowId::new(2, 2));

        let screen = rect(0, 0, 1000, 1000);
        let config = Config::default();
        let (frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);

        assert_eq!(frames.len(), 3);
        assert_eq!(groups.len(), 2);

        // Find groups by kind
        let outer = groups.iter().find(|g| g.container_kind == ContainerKind::Tabbed).unwrap();
        let inner = groups.iter().find(|g| g.container_kind == ContainerKind::Stacked).unwrap();

        // Outer group should be visible
        assert_eq!(outer.is_visible, true);
        // The inner group's tab shows its first window, since none was selected.
        assert_eq!(outer.windows, [WindowId::new(1, 1), WindowId::new(2, 1)]);
        assert_eq!(outer.selected_index, 0); // First tab selected

        // Inner group should not be visible (not the selected tab)
        assert_eq!(inner.is_visible, false);
        assert_eq!(inner.windows, [WindowId::new(2, 1), WindowId::new(2, 2)]);
    }

    #[test]
    fn it_does_not_show_groups_obscured_by_fullscreen_nodes() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Create outer tabbed group
        let outer_group = tree.add_container(root, ContainerKind::Tabbed);
        let _outer_tab1 = tree.add_window_under(layout, outer_group, WindowId::new(1, 1));

        // Create inner stacked group as second tab (selected)
        let inner_group = tree.add_container(outer_group, ContainerKind::Stacked);
        let inner_stack1 = tree.add_window_under(layout, inner_group, WindowId::new(2, 1));
        let _inner_stack2 = tree.add_window_under(layout, inner_group, WindowId::new(2, 2));
        tree.select(inner_stack1);

        let screen = rect(0, 0, 1000, 1000);
        let config = Config::default();

        // If inner_group is fullscreen, only its indicator should be visible.
        tree.set_fullscreen(inner_group, true);
        let (_frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);
        let outer = groups.iter().find(|g| g.container_kind == ContainerKind::Tabbed).unwrap();
        let inner = groups.iter().find(|g| g.container_kind == ContainerKind::Stacked).unwrap();
        assert_eq!(outer.is_visible, false);
        assert_eq!(inner.is_visible, true);

        // If a window inside inner_group is fullscreen, no indicators should be visible.
        tree.set_fullscreen(inner_group, false);
        tree.set_fullscreen(inner_stack1, true);
        let (_frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);
        let outer = groups.iter().find(|g| g.container_kind == ContainerKind::Tabbed).unwrap();
        let inner = groups.iter().find(|g| g.container_kind == ContainerKind::Stacked).unwrap();
        assert_eq!(outer.is_visible, false);
        assert_eq!(inner.is_visible, false);

        // If the root is fullscreen for some reason, it behaves as normal.
        tree.set_fullscreen(inner_stack1, false);
        tree.set_fullscreen(root, true);
        let (_frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);
        let outer = groups.iter().find(|g| g.container_kind == ContainerKind::Tabbed).unwrap();
        let inner = groups.iter().find(|g| g.container_kind == ContainerKind::Stacked).unwrap();
        assert_eq!(outer.is_visible, true);
        assert_eq!(inner.is_visible, true);

        // If both the root and a descendant window are fullscreen, no indicators
        // should be visible.
        tree.set_fullscreen(inner_stack1, true);
        let (_frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);
        let outer = groups.iter().find(|g| g.container_kind == ContainerKind::Tabbed).unwrap();
        let inner = groups.iter().find(|g| g.container_kind == ContainerKind::Stacked).unwrap();
        assert_eq!(outer.is_visible, false);
        assert_eq!(inner.is_visible, false);

        // If both a group and a window inside it are fullscreen, no indicators
        // should be visible.
        tree.set_fullscreen(root, false);
        tree.set_fullscreen(outer_group, true);
        let (_frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);
        let outer = groups.iter().find(|g| g.container_kind == ContainerKind::Tabbed).unwrap();
        let inner = groups.iter().find(|g| g.container_kind == ContainerKind::Stacked).unwrap();
        assert_eq!(outer.is_visible, false);
        assert_eq!(inner.is_visible, false);

        // If a fullscreen window is in an unselected tab, it should not hide
        // visible group bars.
        tree.set_fullscreen(outer_group, false);
        tree.select(_inner_stack2);
        let (_frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);
        let outer = groups.iter().find(|g| g.container_kind == ContainerKind::Tabbed).unwrap();
        let inner = groups.iter().find(|g| g.container_kind == ContainerKind::Stacked).unwrap();
        assert_eq!(outer.is_visible, true);
        assert_eq!(inner.is_visible, true);
    }

    #[test]
    fn it_handles_regular_containers_without_groups() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let _a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));

        // Create a regular vertical container (not a group)
        let vertical_container = tree.add_container(root, ContainerKind::Vertical);
        let _b1 = tree.add_window_under(layout, vertical_container, WindowId::new(2, 1));
        let _b2 = tree.add_window_under(layout, vertical_container, WindowId::new(2, 2));

        let screen = rect(0, 0, 1000, 1000);
        let config = Config::default();
        let (frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);

        assert_eq!(frames.len(), 3);
        assert_eq!(groups.len(), 0);
    }

    #[test]
    fn it_reserves_space_for_indicators_when_enabled() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);

        // Create a tabbed group
        let tabbed_group = tree.add_container(root, ContainerKind::Tabbed);
        let _tab1 = tree.add_window_under(layout, tabbed_group, WindowId::new(1, 1));
        let _tab2 = tree.add_window_under(layout, tabbed_group, WindowId::new(1, 2));

        let screen = rect(0, 0, 1000, 1000);

        // Test with indicators disabled
        let mut config_disabled = Config::default();
        config_disabled.settings.group_bars.enable = false;
        let (frames_disabled, groups_disabled) =
            tree.calculate_layout_and_groups(layout, screen, &config_disabled);

        // Test with indicators enabled
        let mut config_enabled = Config::default();
        config_enabled.settings.group_bars.enable = true;
        config_enabled.settings.group_bars.show_titles = false;
        config_enabled.settings.group_bars.show_icons = false;
        config_enabled.settings.group_bars.thickness = 20.0;
        let (frames_enabled, groups_enabled) =
            tree.calculate_layout_and_groups(layout, screen, &config_enabled);

        // Both should have same number of frames, but no groups when disabled.
        assert_eq!(frames_disabled.len(), frames_enabled.len());
        assert!(groups_disabled.is_empty());
        assert_eq!(groups_enabled.len(), 1);

        // When enabled, indicator frame should be reserved space (top placement by default)
        let group_enabled = &groups_enabled[0];
        assert_eq!(group_enabled.indicator_frame, rect(0, 0, 1000, 20)); // Indicator frame at top

        // Window frames should be smaller when indicators are enabled
        // (accounting for the 20px reserved for indicator)
        let target_wid = WindowId::new(1, 1);
        let window_frame_disabled =
            frames_disabled.iter().find(|(wid, _)| *wid == target_wid).unwrap().1;
        let window_frame_enabled =
            frames_enabled.iter().find(|(wid, _)| *wid == target_wid).unwrap().1;

        assert_eq!(window_frame_disabled, rect(0, 0, 1000, 1000));
        assert_eq!(window_frame_enabled, rect(0, 20, 1000, 980));
    }

    #[test]
    fn it_leaves_a_gap_between_indicators_and_windows() {
        use crate::config::{HorizontalPlacement, VerticalPlacement};

        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let tabbed = tree.add_container(root, ContainerKind::Tabbed);
        tree.add_window_under(layout, tabbed, WindowId::new(1, 1));
        let stacked = tree.add_container(root, ContainerKind::Stacked);
        tree.add_window_under(layout, stacked, WindowId::new(2, 1));

        let screen = rect(0, 0, 2000, 1000);
        let mut config = Config::default();
        config.settings.group_bars.show_titles = false;
        config.settings.group_bars.show_icons = false;
        config.settings.group_bars.thickness = 20.0;
        config.settings.group_bars.gap = 10.0;
        let frame_of =
            |frames: &[(WindowId, CGRect)], wid| frames.iter().find(|(w, _)| *w == wid).unwrap().1;
        let indicator_of = |groups: &[GroupBarInfo], node| {
            groups.iter().find(|g| g.node_id == node).unwrap().indicator_frame
        };

        config.settings.group_bars.horizontal_placement = HorizontalPlacement::Top;
        config.settings.group_bars.vertical_placement = VerticalPlacement::Left;
        let (frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);
        assert_eq!(indicator_of(&groups, tabbed), rect(0, 0, 1000, 20));
        assert_eq!(frame_of(&frames, WindowId::new(1, 1)), rect(0, 30, 1000, 970));
        assert_eq!(indicator_of(&groups, stacked), rect(1000, 0, 20, 1000));
        assert_eq!(frame_of(&frames, WindowId::new(2, 1)), rect(1030, 0, 970, 1000));

        config.settings.group_bars.horizontal_placement = HorizontalPlacement::Bottom;
        config.settings.group_bars.vertical_placement = VerticalPlacement::Right;
        let (frames, groups) = tree.calculate_layout_and_groups(layout, screen, &config);
        assert_eq!(indicator_of(&groups, tabbed), rect(0, 980, 1000, 20));
        assert_eq!(frame_of(&frames, WindowId::new(1, 1)), rect(0, 0, 1000, 970));
        assert_eq!(indicator_of(&groups, stacked), rect(1980, 0, 20, 1000));
        assert_eq!(frame_of(&frames, WindowId::new(2, 1)), rect(1000, 0, 970, 1000));
    }

    #[test]
    fn it_limits_the_indicator_gap_to_the_group_size() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let tabbed = tree.add_container(root, ContainerKind::Tabbed);
        tree.add_window_under(layout, tabbed, WindowId::new(1, 1));
        let stacked = tree.add_container(root, ContainerKind::Stacked);
        tree.add_window_under(layout, stacked, WindowId::new(2, 1));

        let screen = rect(0, 0, 2000, 1000);
        let mut config = Config::default();
        config.settings.group_bars.thickness = 20.0;
        config.settings.group_bars.gap = 5000.0;
        let (frames, _) = tree.calculate_layout_and_groups(layout, screen, &config);
        assert_eq!(
            frames,
            vec![
                (WindowId::new(1, 1), rect(0, 1000, 1000, 0)),
                (WindowId::new(2, 1), rect(1000, 0, 0, 1000)),
            ]
        );
    }

    #[test]
    fn it_makes_labeled_indicators_thicker() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let tabbed = tree.add_container(root, ContainerKind::Tabbed);
        tree.add_window_under(layout, tabbed, WindowId::new(1, 1));

        let screen = rect(0, 0, 1000, 1000);
        let mut config = Config::default();
        let layout_with = |config: &Config| {
            let (frames, groups) = tree.calculate_layout_and_groups(layout, screen, config);
            (groups[0].indicator_frame, frames[0].1)
        };
        let labeled = (rect(0, 0, 1000, 24), rect(0, 24, 1000, 976));
        assert_eq!(layout_with(&config), labeled);

        config.settings.group_bars.show_titles = false;
        config.settings.group_bars.show_icons = false;
        assert_eq!(
            layout_with(&config),
            (rect(0, 0, 1000, 6), rect(0, 6, 1000, 994))
        );

        config.settings.group_bars.show_titles = true;
        assert_eq!(layout_with(&config), labeled);
        config.settings.group_bars.show_titles = false;
        config.settings.group_bars.show_icons = true;
        assert_eq!(layout_with(&config), labeled);

        config.settings.group_bars.labeled_min_thickness = 16.0;
        assert_eq!(
            layout_with(&config),
            (rect(0, 0, 1000, 16), rect(0, 16, 1000, 984))
        );

        config.settings.group_bars.thickness = 30.0;
        assert_eq!(
            layout_with(&config),
            (rect(0, 0, 1000, 30), rect(0, 30, 1000, 970))
        );
    }

    #[test]
    fn it_respects_outer_gap() {
        let mut tree = LayoutTree::new();
        let layout = tree.create_layout();
        let root = tree.root(layout);
        let _a1 = tree.add_window_under(layout, root, WindowId::new(1, 1));
        let _a2 = tree.add_window_under(layout, root, WindowId::new(1, 2));

        let screen = rect(0, 0, 1000, 1000);
        let outer_gap = 10.0;

        // Test with non-fullscreen layout
        let mut config = Config::default();
        config.settings.outer_gap = outer_gap;
        let (frames, _) = tree.calculate_layout_and_groups(layout, screen, &config);

        // Without fullscreen, windows should be split with outer_gap applied at root
        // Screen (0,0,1000,1000) with outer_gap=10 becomes (10,10,980,980)
        // Then split horizontally: each window gets half of 980 = 490
        let window1_frame = frames.iter().find(|(wid, _)| *wid == WindowId::new(1, 1)).unwrap().1;
        let window2_frame = frames.iter().find(|(wid, _)| *wid == WindowId::new(1, 2)).unwrap().1;
        assert_eq!(
            window1_frame,
            rect(10, 10, 490, 980),
            "window1 before fullscreen"
        );
        assert_eq!(
            window2_frame,
            rect(500, 10, 490, 980),
            "window2 before fullscreen"
        );

        // Mark first window as fullscreen
        let node1 = tree.window_node(layout, WindowId::new(1, 1)).unwrap();
        tree.set_fullscreen(node1, true);

        let (frames_fullscreen, _) = tree.calculate_layout_and_groups(layout, screen, &config);

        // Fullscreen window should respect outer_gap (inset on all sides from 0,0,1000,1000)
        let window1_fullscreen_frame =
            frames_fullscreen.iter().find(|(wid, _)| *wid == WindowId::new(1, 1)).unwrap().1;

        // Expected: (10, 10, 980, 980) - fullscreen with outer_gap
        assert_eq!(
            window1_fullscreen_frame,
            rect(10, 10, 980, 980),
            "window1 fullscreen with outer_gap"
        );
    }
}
