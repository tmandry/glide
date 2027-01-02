// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Defines the [`LayoutManager`] actor.

use std::sync::Arc;
use std::time::Instant;

use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use redact::Secret;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tracing::{debug, error, warn};

use crate::collections::{BTreeExt, BTreeSet, HashMap, HashSet};
use crate::config::{Config, NewWindowPlacement, ScrollConfig, WindowRule, WindowRuleConditions};
use crate::model::scroll_viewport::ViewportState;
use crate::model::{
    ContainerKind, Direction, LayoutId, LayoutKind, LayoutTree, NodeId, Orientation, SiblingSide,
    SpaceLayoutMapping,
};
use crate::sys::app::pid_t;
use crate::sys::geometry::{CGRectDef, CGRectExt, CGSizeExt};
use crate::sys::screen::SpaceId;
use crate::sys::window_server::WindowId;

#[allow(dead_code)]
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum LayoutCommand {
    NextLayout,
    PrevLayout,
    MoveFocus(#[serde(rename = "direction")] Direction),
    Ascend,
    Descend,
    MoveNode(Direction),
    Split(Orientation),
    ToggleOrientation,
    Group(Orientation),
    Ungroup,
    Balance,
    ToggleFocusFloating,
    ToggleWindowFloating(FloatingPlacement),
    ToggleFullscreen,
    Resize {
        /// The edge to move. Omit to resize along whichever axis the
        /// container lays its children out on.
        #[serde(rename = "direction", default)]
        direction: Option<Direction>,
        #[serde(default = "default_resize_percent")]
        percent: f64,
    },
    CycleColumnWidth,
    ChangeLayoutKind,
    ToggleColumnTabbed,
    FocusNext,
    FocusPrev,
}

fn default_resize_percent() -> f64 {
    5.0
}

impl Serialize for LayoutCommand {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        LayoutCommand::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for LayoutCommand {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Also accepts bare names of commands whose options all default.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Command(#[serde(with = "LayoutCommand")] LayoutCommand),
            Bare(Bare),
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Bare {
            ToggleWindowFloating,
        }
        Ok(match Repr::deserialize(deserializer)? {
            Repr::Command(command) => command,
            Repr::Bare(Bare::ToggleWindowFloating) => {
                LayoutCommand::ToggleWindowFloating(FloatingPlacement::default())
            }
        })
    }
}

/// Where to place a window toggled to floating.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct FloatingPlacement {
    pub position: FloatingPosition,
    pub size: FloatingSize,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum FloatingPosition {
    /// Where the window last floated.
    #[default]
    LastFloating,
    /// Centered on the screen.
    Center,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum FloatingSize {
    /// The size the window last floated at.
    #[default]
    LastFloating,
    /// A percentage of the screen's width and height, e.g. `"50%"`.
    #[serde(untagged)]
    Percent(#[serde(with = "percent")] f64),
    /// Percentages of the screen's width and height.
    #[serde(untagged)]
    Percents {
        #[serde(with = "percent")]
        width: f64,
        #[serde(with = "percent")]
        height: f64,
    },
}

/// Reads and writes a fraction in (0, 1] as a percentage string, e.g. `"50%"`.
mod percent {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{}%", value * 100.0))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        String::deserialize(deserializer)?
            .strip_suffix('%')
            .and_then(|number| number.parse::<f64>().ok())
            .filter(|&percent| percent > 0.0 && percent <= 100.0)
            .map(|percent| percent / 100.0)
            .ok_or_else(|| D::Error::custom("expected a percentage above 0% and up to 100%"))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LayoutEvent {
    /// Used during restoration to make sure we don't retain windows for
    /// terminated apps.
    AppsRunningUpdated(HashSet<pid_t>),
    AppClosed(pid_t),
    /// Updates the set of windows for a given app and space.
    WindowsOnScreenUpdated(SpaceId, pid_t, Vec<(WindowId, LayoutWindowInfo)>),
    WindowAdded(SpaceId, WindowId, LayoutWindowInfo),
    WindowMinimized(WindowId),
    WindowRestored(SpaceId, WindowId, LayoutWindowInfo),
    WindowRemoved(WindowId),
    WindowSpaceChanged {
        wid: WindowId,
        added: Option<SpaceId>,
        removed: Option<SpaceId>,
        info: LayoutWindowInfo,
    },
    WindowFocused(Vec<SpaceId>, WindowId, bool),
    WindowResized {
        wid: WindowId,
        old_frame: CGRect,
        new_frame: CGRect,
        screens: Vec<(SpaceId, CGRect)>,
    },
    /// A user- or app-originated frame change. Floating windows retain this
    /// frame for their next tiled-to-floating transition.
    WindowFrameChanged {
        wid: WindowId,
        frame: CGRect,
    },
    SpaceExposed(SpaceId, CGSize),
    /// Select `wid` in the layout on any matching space in `spaces` and
    /// request focus for it.
    SelectWindow {
        spaces: Vec<SpaceId>,
        wid: WindowId,
    },
    /// In the innermost group on `space_id` containing `window` and `onto` in
    /// different children, move the child containing `window` to the position
    /// of the child containing `onto`.
    MoveGroupChild {
        space_id: SpaceId,
        window: WindowId,
        onto: WindowId,
    },
    MouseMovedOverWindow {
        over: (SpaceId, WindowId),
        current_main: Option<(SpaceId, WindowId)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct LayoutWindowInfo {
    /// Frame reported before Glide first tiles this window.
    pub frame: CGRect,
    pub bundle_id: Option<String>,
    pub app_name: Option<String>,
    pub title: Option<Secret<String>>,
    pub layer: Option<i32>,
    pub is_standard: bool,
    pub is_resizable: bool,
    pub ax_role: String,
    pub ax_subrole: Option<String>,
}

#[must_use]
#[derive(Debug, Clone, Default)]
pub struct EventResponse {
    /// One-shot frame targets for transitions such as restoring a floating
    /// window. The reactor merges these into its next animation.
    pub frame_overrides: Vec<(WindowId, CGRect)>,
    /// Windows to raise quietly. No WindowFocused events will be created for
    /// these.
    pub raise_windows: Vec<WindowId>,
    /// Window to focus. This window will be raised after the windows in
    /// raise_windows and a WindowFocused event will be generated.
    pub focus_window: Option<WindowId>,
}

impl EventResponse {
    pub fn coalesce(mut self, other: Self) -> Self {
        self.frame_overrides.extend(other.frame_overrides);
        self.raise_windows.extend(other.raise_windows);
        match (self.focus_window, other.focus_window) {
            (Some(focus_window), Some(other_focus)) => {
                self.focus_window = Some(focus_window);
                self.raise_windows.push(other_focus);
            }
            (None, Some(other_focus)) => {
                self.focus_window = Some(other_focus);
            }
            _ => {}
        }
        self
    }
}

impl LayoutCommand {
    fn modifies_layout(&self) -> bool {
        use LayoutCommand::*;
        match self {
            MoveNode(_)
            | ToggleOrientation
            | Group(_)
            | Ungroup
            | Balance
            | Resize { .. }
            | CycleColumnWidth
            | ToggleColumnTabbed => true,

            NextLayout
            | PrevLayout
            | MoveFocus(_)
            | Ascend
            | Descend
            | Split(_)
            | ToggleFocusFloating
            | ToggleWindowFloating(_)
            | ToggleFullscreen
            | ChangeLayoutKind
            | FocusNext
            | FocusPrev => false,
        }
    }
}

struct InteractiveScrollMove {
    layout_id: LayoutId,
    window_id: WindowId,
    window_node: NodeId,
    start_mouse: CGPoint,
    drag_active: bool,
}

const RESIZE_EDGE_THRESHOLD: f64 = 8.0;
const MOVE_DRAG_THRESHOLD: f64 = 10.0;

/// Actor that manages the layouts for each space.
///
/// The LayoutManager is the event-driven layer that sits between the Reactor
/// and the LayoutTree model. This actor receives commands and (cleaned up)
/// events from the Reactor, converts them into LayoutTree operations, and
/// calculates the desired position and size of each window. It also manages
/// floating windows.
///
/// LayoutManager keeps a different layout for each screen size a space is used
/// on. See [`SpaceLayoutInfo`] for more details.
//
// TODO: LayoutManager has too many roles. Consider splitting into a few layers:
//
// * Restoration and new/removed windows/apps.
//   * Convert WindowsOnScreenUpdated events into adds/removes.
// * (Virtual workspaces could go around here.)
// * Floating/tiling split.
// * Tiling layout selection (manual and automatic based on size).
// * Tiling layout-specific commands.
//
// If glide core had a true public API I'd expect it to go after the restoration
// or virtual workspaces layer.
#[derive(Serialize, Deserialize)]
pub struct LayoutManager {
    tree: LayoutTree,
    layout_mapping: HashMap<SpaceId, SpaceLayoutMapping>,
    floating_windows: BTreeSet<WindowId>,
    /// The last user-controlled frame for each floating window. This is kept
    /// after a window is tiled so toggling it back to floating can restore it.
    #[serde(default)]
    floating_restore_frames: HashMap<WindowId, FloatingRestoreFrame>,
    #[serde(skip)]
    active_floating_windows: ActiveFloatingWindows,
    #[serde(skip)]
    minimized_windows: HashMap<WindowId, MinimizedWindow>,
    #[serde(skip)]
    focused_window: Option<WindowId>,
    /// Last window focused in floating mode.
    #[serde(skip)]
    // TODO: We should keep a stack for each space.
    last_floating_focus: Option<WindowId>,
    #[serde(skip)]
    viewports: HashMap<LayoutId, ViewportState>,
    #[serde(skip)]
    default_layout_kind: LayoutKind,
    #[serde(skip)]
    scroll_cfg: ScrollConfig,
    #[serde(skip)]
    scroll_enabled: bool,
    #[serde(skip)]
    window_rules: Vec<WindowRule>,
    #[serde(skip)]
    interactive_move: Option<InteractiveScrollMove>,
    #[serde(skip, default = "default_config")]
    config: Arc<Config>,
    /// Incremented whenever serialized state may have changed.
    #[serde(skip)]
    generation: u64,
}

#[derive(Serialize, Deserialize)]
struct FloatingRestoreFrame {
    #[serde(with = "CGRectDef")]
    frame: CGRect,
}

#[derive(Debug, Default)]
struct MinimizedWindow {
    placements: HashMap<LayoutId, SavedTiledPlacement>,
}

#[derive(Debug, Clone, Copy)]
enum SavedTiledPlacement {
    Tree {
        proportion: Option<f32>,
        prev_sibling: Option<WindowId>,
        next_sibling: Option<WindowId>,
    },
    Scroll {
        column_weight: f32,
        prev_col: Option<WindowId>,
        next_col: Option<WindowId>,
        in_col_proportion: Option<f32>,
        prev_in_col: Option<WindowId>,
        next_in_col: Option<WindowId>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum WindowClass {
    Untracked,
    FloatByDefault,
    Regular,
}

/// Returns true if every specified condition of `rule` matches the window. A
/// rule with no conditions matches every window.
fn window_rule_matches(conditions: &WindowRuleConditions, info: &LayoutWindowInfo) -> bool {
    let title = info.title.as_ref().map(|t| t.expose_secret().as_str());
    let eq = |pattern: Option<&str>, value: Option<&str>| {
        pattern.map_or(true, |p| value.is_some_and(|v| v.eq_ignore_ascii_case(p)))
    };
    let contains = |needle: Option<&str>, haystack: Option<&str>| {
        needle.map_or(true, |n| {
            haystack.is_some_and(|v| v.to_lowercase().contains(&n.to_lowercase()))
        })
    };
    let matches = |re: Option<&regex::Regex>, value: Option<&str>| {
        re.map_or(true, |re| value.is_some_and(|v| re.is_match(v)))
    };
    eq(conditions.app_id.as_deref(), info.bundle_id.as_deref())
        && contains(conditions.app_name.as_deref(), info.app_name.as_deref())
        && matches(conditions.title_regex.as_deref(), title)
        && contains(conditions.title_substring.as_deref(), title)
        && eq(conditions.ax_role.as_deref(), Some(info.ax_role.as_str()))
        && eq(conditions.ax_subrole.as_deref(), info.ax_subrole.as_deref())
}

fn classify_window(rules: &[WindowRule], info: &LayoutWindowInfo) -> WindowClass {
    use LayoutWindowInfo as Info;

    // Phantom/non-window cases are handled first and can't be overridden by app
    // rules, since floating or tiling a window that doesn't really exist makes
    // no sense.
    match info {
        &Info { layer: Some(layer), .. } if layer != 0 => return WindowClass::Untracked,

        // Finder reports a nonstandard window that doesn't actually "exist".
        // In general windows with no layer info are suspect, since it means
        // we couldn't find a corresponding window server window, but we try
        // not to lean on this too much since it depends on a private API.
        Info {
            layer: None,
            is_standard: false,
            bundle_id: Some(bundle_id),
            ..
        } if bundle_id == "com.apple.finder" => return WindowClass::Untracked,

        // Firefox picture-in-picture windows sometimes get observed at layer 0
        // after they are created, even though the layer is later changed to 3.
        // We don't have an event source for the layer change so special case
        // them here. #154
        Info {
            title: Some(title),
            bundle_id: Some(bundle_id),
            ..
        } if bundle_id == "org.mozilla.firefox"
            && title.expose_secret() == "Picture-in-Picture" =>
        {
            return WindowClass::Untracked;
        }

        _ => {}
    }

    // The first matching user rule overrides the built-in heuristics below.
    if let Some(rule) = rules.iter().find(|rule| window_rule_matches(&rule.conditions, info)) {
        return if rule.float {
            WindowClass::FloatByDefault
        } else {
            WindowClass::Regular
        };
    }

    match info {
        Info { is_standard: false, .. } => WindowClass::FloatByDefault,
        Info { is_resizable: false, .. } => WindowClass::FloatByDefault,

        // Float system preferences windows, since they don't resize horiztonally.
        Info { bundle_id: Some(bundle_id), .. } if bundle_id == "com.apple.systempreferences" => {
            WindowClass::FloatByDefault
        }

        _ => WindowClass::Regular,
    }
}

fn default_config() -> Arc<Config> {
    Arc::new(Config::default())
}

impl LayoutManager {
    pub fn new(config: Arc<Config>) -> Self {
        LayoutManager {
            tree: LayoutTree::new(),
            layout_mapping: Default::default(),
            floating_windows: Default::default(),
            floating_restore_frames: Default::default(),
            active_floating_windows: Default::default(),
            minimized_windows: Default::default(),
            focused_window: None,
            last_floating_focus: None,
            viewports: Default::default(),
            default_layout_kind: LayoutKind::default(),
            scroll_cfg: Config::default().settings.experimental.scroll.validated(),
            scroll_enabled: false,
            window_rules: Vec::new(),
            interactive_move: None,
            generation: 0,
            config,
        }
    }

    pub fn set_config(&mut self, config: &Arc<Config>) {
        // TODO: read these through self.config instead of cloning them out
        self.config = config.clone();
        self.scroll_cfg = config.settings.experimental.scroll.clone().validated();
        self.scroll_enabled = self.scroll_cfg.enable;
        self.window_rules = config.window_rules.clone();
        self.default_layout_kind = match (self.scroll_enabled, config.settings.default_layout_kind)
        {
            (false, LayoutKind::Scroll) => {
                warn!(
                    "Ignoring default_layout_kind=scroll because experimental.scroll.enable=false"
                );
                LayoutKind::Tree
            }
            (_, kind) => kind,
        };
        if !self.scroll_enabled {
            // Converting scroll layouts is the only way a config change
            // modifies serialized state.
            // TODO: Remove this if scroll layouts are removed.
            self.generation += 1;
            self.convert_active_scroll_layouts_to_tree();
        }
    }

    fn convert_active_scroll_layouts_to_tree(&mut self) {
        for space in self.layout_mapping.keys().copied().collect::<Vec<_>>() {
            self.ensure_layout_kind_allowed_for_space(space);
        }
    }

    fn ensure_layout_kind_allowed_for_space(&mut self, space: SpaceId) {
        if self.scroll_enabled {
            return;
        }
        let Some(layout) = self.try_layout(space) else { return };
        if !self.tree.is_scroll_layout(layout) {
            return;
        }
        debug!(
            ?space,
            "Converting scroll layout to tree because scroll gate is disabled"
        );
        let new_layout = Self::convert_layout_kind(
            &mut self.tree,
            &self.scroll_cfg,
            self.focused_window,
            layout,
            LayoutKind::Tree,
        );
        if let Some(mapping) = self.layout_mapping.get_mut(&space)
            && mapping.active_layout() == layout
        {
            mapping.replace_active_layout(new_layout);
        }
        self.viewports.remove(&layout);
    }

    fn convert_layout_kind(
        tree: &mut LayoutTree,
        scroll_cfg: &ScrollConfig,
        focused_window: Option<WindowId>,
        layout: LayoutId,
        new_kind: LayoutKind,
    ) -> LayoutId {
        if tree.layout_kind(layout) == new_kind {
            return layout;
        }

        let selected_window = tree.window_at(tree.selection(layout));
        let windows: Vec<WindowId> = tree
            .root(layout)
            .traverse_postorder(tree.map())
            .filter_map(|n| tree.window_at(n))
            .collect();

        let new_layout = match new_kind {
            LayoutKind::Tree => tree.create_layout(),
            LayoutKind::Scroll => tree.create_scroll_layout(),
        };

        let visible_columns = scroll_cfg.visible_columns;
        for wid in windows {
            tree.remove_window(wid);
            if new_kind == LayoutKind::Scroll {
                tree.add_window_to_scroll_column_with_visible(
                    new_layout,
                    wid,
                    true,
                    visible_columns,
                );
            } else {
                let sel = tree.selection(new_layout);
                tree.add_window_after(new_layout, sel, wid);
            }
        }

        if let Some(wid) = focused_window.or(selected_window)
            && let Some(node) = tree.window_node(new_layout, wid)
        {
            tree.select(node);
        }

        new_layout
    }

    fn change_layout_index_filtered(
        mapping: &mut SpaceLayoutMapping,
        tree: &LayoutTree,
        offset: i16,
        allow_scroll: bool,
    ) -> LayoutId {
        let layouts: Vec<_> = mapping.layouts().collect();
        let len = layouts.len();
        if len <= 1 {
            return mapping.active_layout();
        }
        let cur_idx = mapping.active_layout_index() as i16;
        for step in 1..=len {
            let idx = (cur_idx + offset * step as i16).rem_euclid(len as i16) as usize;
            let candidate = layouts[idx];
            if allow_scroll || !tree.is_scroll_layout(candidate) {
                mapping.select_layout(candidate);
                return candidate;
            }
        }
        mapping.active_layout()
    }

    pub fn debug_tree(&self, space: SpaceId) {
        self.debug_tree_desc(space, "", false);
    }

    pub fn debug_tree_desc(&self, space: SpaceId, desc: &'static str, print: bool) {
        macro_rules! log {
            ($print:expr, $($args:tt)*) => {
                if $print {
                    tracing::warn!($($args)*);
                } else {
                    tracing::debug!($($args)*);
                }
            };
        }
        if let Some(layout) = self.try_layout(space) {
            log!(print, "Tree {desc}\n{}", self.tree.draw_tree(layout).trim());
        } else {
            log!(print, "No layout for space {space:?}");
        }
        let floating = self.active_floating_windows.in_space(space).collect::<Vec<_>>();
        if !floating.is_empty() {
            log!(print, "Floating {floating:?}");
        }
    }

    pub fn handle_event(&mut self, event: LayoutEvent) -> EventResponse {
        debug!(?event);
        self.generation += 1;
        match event {
            LayoutEvent::SpaceExposed(space, size) => {
                self.debug_tree(space);
                let kind = self.default_layout_kind;
                let orientation = if size.height > size.width {
                    Orientation::Vertical
                } else {
                    Orientation::Horizontal
                };
                {
                    let mapping = self.layout_mapping.entry(space).or_insert_with(|| {
                        SpaceLayoutMapping::new(size, &mut self.tree, kind, orientation)
                    });
                    mapping.activate_size(size, &mut self.tree);
                }
                self.ensure_layout_kind_allowed_for_space(space);
                return EventResponse {
                    frame_overrides: vec![],
                    raise_windows: self.top_layer_windows(space),
                    focus_window: None,
                };
            }
            LayoutEvent::WindowsOnScreenUpdated(space, pid, windows) => {
                self.debug_tree(space);
                // The windows may already be in the layout if we restored a saved state, so
                // make sure not to duplicate or erase them here.
                for (wid, info) in &windows {
                    self.floating_restore_frames
                        .entry(*wid)
                        .or_insert(FloatingRestoreFrame { frame: info.frame });
                }
                let window_map = windows.iter().cloned().collect::<HashMap<_, _>>();
                self.last_floating_focus
                    .take_if(|f| f.pid == pid && !window_map.contains_key(f));
                let layout = self.layout(space);
                let floating_active = self.active_floating_windows.reset_app(space, pid);
                let mut add_floating = Vec::new();
                let mut new_windows = Vec::new();
                let mut restored_windows = Vec::new();
                let tree_windows = windows
                    .iter()
                    .map(|(wid, _info)| *wid)
                    .filter(|wid| {
                        let floating = self.floating_windows.contains(wid);
                        if floating {
                            floating_active.insert(*wid);
                            return false;
                        }
                        if self.tree.window_node(layout, *wid).is_some() {
                            return true;
                        }
                        if self.minimized_windows.contains_key(wid) {
                            restored_windows.push(*wid);
                            return false;
                        }
                        match classify_window(&self.window_rules, window_map.get(wid).unwrap()) {
                            WindowClass::Untracked => false,
                            WindowClass::FloatByDefault => {
                                add_floating.push(*wid);
                                false
                            }
                            WindowClass::Regular => {
                                if self.tree.is_scroll_layout(layout) {
                                    new_windows.push(*wid);
                                    false
                                } else {
                                    true
                                }
                            }
                        }
                    })
                    .collect();
                self.tree.set_windows_for_app(self.layout(space), pid, tree_windows);
                for wid in new_windows {
                    self.add_scroll_window(layout, wid);
                }
                for wid in restored_windows {
                    self.restore_window_on_space(space, wid, window_map.get(&wid).unwrap());
                }
                for wid in add_floating {
                    self.add_floating_window(wid, Some(space));
                }
            }
            LayoutEvent::AppsRunningUpdated(hash_set) => {
                self.tree.retain_apps(|pid| hash_set.contains(&pid));
                self.floating_windows.retain(|wid| hash_set.contains(&wid.pid));
                self.active_floating_windows.retain_apps(|pid| hash_set.contains(&pid));
                self.floating_restore_frames.retain(|wid, _| hash_set.contains(&wid.pid));
                self.focused_window.take_if(|wid| !hash_set.contains(&wid.pid));
                self.last_floating_focus.take_if(|wid| !hash_set.contains(&wid.pid));
                self.minimized_windows.retain(|wid, _| hash_set.contains(&wid.pid));
            }
            LayoutEvent::AppClosed(pid) => {
                self.tree.remove_windows_for_app(pid);
                self.floating_windows.remove_all_for_pid(pid);
                self.active_floating_windows.remove_app(pid);
                self.floating_restore_frames.retain(|wid, _| wid.pid != pid);
                self.focused_window.take_if(|wid| wid.pid == pid);
                self.last_floating_focus.take_if(|wid| wid.pid == pid);
                self.minimized_windows.retain(|wid, _| wid.pid != pid);
            }
            LayoutEvent::WindowAdded(space, wid, info) => {
                self.debug_tree(space);
                self.floating_restore_frames
                    .entry(wid)
                    .or_insert(FloatingRestoreFrame { frame: info.frame });
                match classify_window(&self.window_rules, &info) {
                    WindowClass::FloatByDefault => self.add_floating_window(wid, Some(space)),
                    WindowClass::Regular => {
                        let layout = self.layout(space);
                        if self.tree.is_scroll_layout(layout) {
                            self.add_scroll_window(layout, wid);
                        } else {
                            self.tree.add_window_after(layout, self.tree.selection(layout), wid);
                        }
                    }
                    WindowClass::Untracked => (),
                }
            }
            LayoutEvent::WindowMinimized(wid) => {
                self.cancel_interactive_state_for(wid);
                self.focused_window.take_if(|f| *f == wid);
                self.last_floating_focus.take_if(|f| *f == wid);
                if self.floating_windows.contains(&wid) {
                    self.active_floating_windows.remove_window(wid);
                    return EventResponse::default();
                }
                let mut placements = HashMap::default();
                let layouts: Vec<_> =
                    self.layout_mapping.values().flat_map(|m| m.layouts()).collect();
                for layout in layouts {
                    let Some(node) = self.tree.window_node(layout, wid) else {
                        continue;
                    };
                    let placement = self.capture_tiled_placement(layout, node);
                    placements.insert(layout, placement);
                    self.tree.remove_window_from(layout, wid);
                }
                if !placements.is_empty() {
                    self.minimized_windows.insert(wid, MinimizedWindow { placements });
                }
            }
            LayoutEvent::WindowRestored(space, wid, info) => {
                self.restore_window_on_space(space, wid, &info);
            }
            LayoutEvent::WindowRemoved(wid) => {
                self.cancel_interactive_state_for(wid);
                self.tree.remove_window(wid);
                self.floating_windows.remove(&wid);
                self.active_floating_windows.remove_window(wid);
                self.floating_restore_frames.remove(&wid);
                self.focused_window.take_if(|focused| *focused == wid);
                self.last_floating_focus.take_if(|last| *last == wid);
                self.minimized_windows.remove(&wid);
            }
            LayoutEvent::WindowFrameChanged { wid, frame } => {
                if self.floating_windows.contains(&wid) {
                    self.floating_restore_frames.insert(wid, FloatingRestoreFrame { frame });
                }
            }
            LayoutEvent::WindowSpaceChanged { wid, added, removed, info } => {
                if self.floating_windows.contains(&wid) {
                    // Floating windows live outside the tree, tracked per space
                    // in active_floating_windows.
                    if let Some(added) = added {
                        self.add_floating_window(wid, Some(added));
                    }
                    if let Some(removed) = removed {
                        self.active_floating_windows.remove(removed, wid);
                    }
                } else {
                    if let Some(added) = added {
                        let class = if self.tree.has_window(wid) {
                            // A window we already tile keeps its placement.
                            WindowClass::Regular
                        } else {
                            // We may not have seen this window before, which can
                            // happen if it was off screen before.
                            classify_window(&self.window_rules, &info)
                        };
                        match class {
                            WindowClass::Untracked => (),
                            WindowClass::FloatByDefault => {
                                self.add_floating_window(wid, Some(added))
                            }
                            WindowClass::Regular => {
                                let layout = self.layout(added);
                                if self.tree.is_scroll_layout(layout) {
                                    self.add_scroll_window(layout, wid);
                                } else {
                                    self.tree.add_window_after(
                                        layout,
                                        self.tree.selection(layout),
                                        wid,
                                    );
                                }
                            }
                        }
                    }
                    if let Some(removed) = removed {
                        self.tree.remove_window_from(self.layout(removed), wid);
                    }
                }
            }
            LayoutEvent::WindowFocused(spaces, wid, requested) => {
                self.focused_window = Some(wid);
                if self.floating_windows.contains(&wid) {
                    self.last_floating_focus = Some(wid);
                } else {
                    for space in &spaces {
                        self.clear_user_scrolling(*space);
                    }
                    for space in spaces {
                        let layout = self.layout(space);
                        let selection = self.tree.selection(layout);
                        if requested && self.tree.selected_window_under(selection) == Some(wid) {
                            continue;
                        }
                        if let Some(node) = self.tree.window_node(layout, wid) {
                            self.tree.select(node);
                        }
                    }
                }
            }
            LayoutEvent::WindowResized {
                wid,
                old_frame,
                new_frame,
                screens,
            } => {
                for (space, screen) in screens {
                    let layout = self.layout(space);
                    let Some(node) = self.tree.window_node(layout, wid) else {
                        continue;
                    };
                    if !screen.size.contains(old_frame.size)
                        || !screen.size.contains(new_frame.size)
                    {
                        // Ignore resizes involving sizes outside the normal
                        // screen bounds. This can happen for instance if the
                        // window becomes fullscreen at the system level.
                        debug!("Ignoring out-of-bounds resize");
                        continue;
                    }
                    if new_frame == screen {
                        // Usually this happens because the user double-clicked
                        // the title bar.
                        self.tree.set_fullscreen(node, true);
                    } else if self.tree.is_fullscreen(node) {
                        // Either the user double-clicked the window to restore
                        // it from full-size, or they are in an interactive
                        // resize. In both cases we should ignore the old_frame
                        // because it does not reflect the layout size in the
                        // tree (fullscreen overrides that). In the interactive
                        // case clearing the fullscreen bit will cause us to
                        // resize the window to our expected restore size, and
                        // the next resize event we see from the user will
                        // correctly use that as the old_frame.
                        self.tree.set_fullscreen(node, false);
                    } else {
                        // n.b.: old_frame should reflect the current size in
                        // the layout tree so it can be accurately updated.
                        self.tree.set_frame_from_resize(
                            node,
                            old_frame,
                            new_frame,
                            screen,
                            &self.config,
                        );
                    }
                }
            }
            LayoutEvent::SelectWindow { spaces, wid } => {
                let mut raise_windows = Vec::new();
                for space in spaces {
                    let Some(mapping) = self.layout_mapping.get(&space) else {
                        continue;
                    };
                    let layout = mapping.active_layout();
                    if let Some(node) = self.tree.window_node(layout, wid) {
                        self.clear_user_scrolling(space);
                        raise_windows.extend(self.tree.select_returning_surfaced_windows(node));
                    }
                }
                return EventResponse {
                    frame_overrides: vec![],
                    raise_windows,
                    focus_window: Some(wid),
                };
            }
            LayoutEvent::MoveGroupChild { space_id, window, onto } => {
                if let Some(mapping) = self.layout_mapping.get_mut(&space_id)
                    && self.tree.can_move_group_child(mapping.active_layout(), window, onto)
                {
                    let layout = mapping.prepare_modify(&mut self.tree);
                    self.tree.move_group_child(layout, window, onto);
                }
            }
            LayoutEvent::MouseMovedOverWindow {
                over: (new_space, new_wid),
                current_main,
            } => {
                if let Some((cur_space, cur_wid)) = current_main
                    // If either window isn't in the layout at all, ignore. Only
                    // follow the mouse between tiled windows.
                    && let Some(_) = self.tree.window_node(self.layout(cur_space), cur_wid)
                    && let Some(new_node) =
                        self.tree.window_node(self.layout(new_space), new_wid)
                    // Don't follow the mouse to windows that aren't visible
                    // according to the layout. This can happen if there are gaps
                    // between windows or the occluding windows have different
                    // border shapes.
                    && self.tree.is_visible(new_node)
                {
                    return EventResponse {
                        frame_overrides: vec![],
                        raise_windows: vec![],
                        focus_window: Some(new_wid),
                    };
                }
            }
        }
        EventResponse::default()
    }

    fn floating_frame(
        &self,
        wid: WindowId,
        screen: Option<CGRect>,
        placement: FloatingPlacement,
    ) -> Option<CGRect> {
        let last = self.floating_restore_frame(wid);
        if placement == FloatingPlacement::default() {
            return last;
        }
        let placed = || {
            let screen = screen?;
            let scaled_screen_size = |width: f64, height: f64| {
                CGSize::new(screen.size.width * width, screen.size.height * height)
            };
            let size = match placement.size {
                FloatingSize::LastFloating => last?.size,
                FloatingSize::Percent(percent) => scaled_screen_size(percent, percent),
                FloatingSize::Percents { width, height } => scaled_screen_size(width, height),
            };
            let size = CGSize::new(
                size.width.min(screen.size.width),
                size.height.min(screen.size.height),
            );
            let origin = match placement.position {
                FloatingPosition::LastFloating => {
                    let origin = last?.origin;
                    let max = CGPoint::new(
                        (screen.max().x - size.width).max(screen.min().x),
                        (screen.max().y - size.height).max(screen.min().y),
                    );
                    CGPoint::new(
                        origin.x.clamp(screen.min().x, max.x),
                        origin.y.clamp(screen.min().y, max.y),
                    )
                }
                FloatingPosition::Center => {
                    let center = screen.mid();
                    CGPoint::new(center.x - size.width / 2.0, center.y - size.height / 2.0)
                }
            };
            Some(CGRect::new(origin, size))
        };
        placed().or(last)
    }

    fn toggle_window_floating(
        &mut self,
        space: Option<SpaceId>,
        screen: Option<CGRect>,
        placement: FloatingPlacement,
    ) -> EventResponse {
        let Some(wid) = self.focused_window else {
            return EventResponse::default();
        };
        if self.is_floating() {
            self.remove_floating_window(wid, space);
            self.last_floating_focus = None;
            return EventResponse::default();
        }
        let frame = self.floating_frame(wid, screen, placement);
        if let Some(frame) = frame {
            self.floating_restore_frames.insert(wid, FloatingRestoreFrame { frame });
        }
        self.add_floating_window(wid, space);
        self.tree.remove_window(wid);
        self.last_floating_focus = Some(wid);
        EventResponse {
            frame_overrides: frame.map(|frame| vec![(wid, frame)]).unwrap_or_default(),
            ..Default::default()
        }
    }

    pub fn handle_command(
        &mut self,
        space: Option<SpaceId>,
        screen: Option<CGRect>,
        visible_spaces: &[SpaceId],
        command: LayoutCommand,
    ) -> EventResponse {
        self.generation += 1;
        if let Some(space) = space {
            let layout = self.layout(space);
            debug!("Tree:\n{}", self.tree.draw_tree(layout).trim());
            debug!(selection = ?self.tree.selection(layout));
        }
        let is_floating = self.is_floating();
        debug!(?self.floating_windows);
        debug!(?self.focused_window, ?self.last_floating_focus, ?is_floating);

        // ToggleWindowFloating is the only command that works when the space is
        // disabled.
        if let LayoutCommand::ToggleWindowFloating(placement) = command {
            return self.toggle_window_floating(space, screen, placement);
        }

        if !self.scroll_enabled
            && matches!(
                command,
                LayoutCommand::CycleColumnWidth
                    | LayoutCommand::ToggleColumnTabbed
                    | LayoutCommand::ChangeLayoutKind
            )
        {
            warn!("Ignoring {command:?} because scroll layout is disabled");
            return EventResponse::default();
        }

        let Some(space) = space else {
            return EventResponse::default();
        };
        let Some(mapping) = self.layout_mapping.get_mut(&space) else {
            error!(
                ?command, ?self.layout_mapping,
                "Could not find layout mapping for current space");
            return EventResponse::default();
        };
        if command.modifies_layout() {
            mapping.prepare_modify(&mut self.tree);
        }
        let layout = mapping.active_layout();

        if let LayoutCommand::ToggleFocusFloating = &command {
            if is_floating {
                let selection = self.tree.selected_window_under(self.tree.selection(layout));
                let mut raise_windows = self.tree.visible_windows_under(self.tree.root(layout));
                // We need to focus some window to transition into floating
                // mode. If there is no selection, pick a window.
                let focus_window = selection.or_else(|| raise_windows.pop());
                return EventResponse {
                    frame_overrides: vec![],
                    raise_windows,
                    focus_window,
                };
            } else {
                let last_floating = self
                    .last_floating_focus
                    .filter(|&wid| self.active_floating_windows.contains(space, wid));
                let mut raise_windows: Vec<_> = self
                    .active_floating_windows
                    .in_space(space)
                    .filter(|&wid| Some(wid) != last_floating)
                    .collect();
                // We need to focus some window to transition into floating
                // mode. If there is no last floating window on this space, pick
                // one.
                let focus_window = last_floating.or_else(|| raise_windows.pop());
                return EventResponse {
                    frame_overrides: vec![],
                    raise_windows,
                    focus_window,
                };
            }
        }

        // Remaining commands only work for tiling layout.
        if is_floating {
            return EventResponse::default();
        }

        let next_space = |direction| {
            // Pick another space based on the order in visible_spaces.
            if visible_spaces.len() <= 1 {
                return None;
            }
            let idx = visible_spaces.iter().enumerate().find(|(_, s)| **s == space)?.0;
            let idx = match direction {
                Direction::Left | Direction::Up => idx as i32 - 1,
                Direction::Right | Direction::Down => idx as i32 + 1,
            };
            let idx = idx.rem_euclid(visible_spaces.len() as i32);
            Some(visible_spaces[idx as usize])
        };

        match command {
            // Handled above.
            LayoutCommand::ToggleWindowFloating(_) => unreachable!(),
            LayoutCommand::ToggleFocusFloating => unreachable!(),

            LayoutCommand::NextLayout => {
                // FIXME: Update windows in the new layout.
                let layout =
                    Self::change_layout_index_filtered(mapping, &self.tree, 1, self.scroll_enabled);
                if let Some(wid) = self.focused_window
                    && let Some(node) = self.tree.window_node(layout, wid)
                {
                    self.tree.select(node);
                }
                EventResponse::default()
            }
            LayoutCommand::PrevLayout => {
                // FIXME: Update windows in the new layout.
                let layout = Self::change_layout_index_filtered(
                    mapping,
                    &self.tree,
                    -1,
                    self.scroll_enabled,
                );
                if let Some(wid) = self.focused_window
                    && let Some(node) = self.tree.window_node(layout, wid)
                {
                    self.tree.select(node);
                }
                EventResponse::default()
            }
            LayoutCommand::MoveFocus(direction) => {
                let is_scroll = self.tree.is_scroll_layout(layout);
                let use_wrapping = self.scroll_enabled
                    && is_scroll
                    && self.scroll_config().infinite_loop
                    && matches!(direction, Direction::Left | Direction::Right);
                let new_focus = if use_wrapping {
                    self.tree.traverse_scroll_wrapping(
                        layout,
                        self.tree.selection(layout),
                        direction,
                    )
                } else {
                    self.tree.traverse(self.tree.selection(layout), direction)
                }
                .or_else(|| {
                    let layout = self.layout(next_space(direction)?);
                    Some(self.tree.selection(layout))
                });
                if new_focus.is_some() && is_scroll {
                    self.clear_user_scrolling(space);
                }
                let focus_window = new_focus.and_then(|new| self.tree.window_at(new));
                let raise_windows = new_focus
                    .map(|new| self.tree.select_returning_surfaced_windows(new))
                    .unwrap_or_default();
                EventResponse {
                    frame_overrides: vec![],
                    focus_window,
                    raise_windows,
                }
            }
            LayoutCommand::FocusNext => {
                let new_focus = self.tree.focus_next(layout, self.tree.selection(layout));
                let focus_window = new_focus.and_then(|new| self.tree.window_at(new));
                let raise_windows = new_focus
                    .map(|new| self.tree.select_returning_surfaced_windows(new))
                    .unwrap_or_default();
                EventResponse {
                    frame_overrides: vec![],
                    focus_window,
                    raise_windows,
                }
            }
            LayoutCommand::FocusPrev => {
                let new_focus = self.tree.focus_prev(layout, self.tree.selection(layout));
                let focus_window = new_focus.and_then(|new| self.tree.window_at(new));
                let raise_windows = new_focus
                    .map(|new| self.tree.select_returning_surfaced_windows(new))
                    .unwrap_or_default();
                EventResponse {
                    frame_overrides: vec![],
                    focus_window,
                    raise_windows,
                }
            }
            LayoutCommand::Ascend => {
                self.tree.ascend_selection(layout);
                EventResponse::default()
            }
            LayoutCommand::Descend => {
                self.tree.descend_selection(layout);
                EventResponse::default()
            }
            LayoutCommand::MoveNode(direction) => {
                let selection = self.tree.selection(layout);
                if !self.tree.move_node(layout, selection, direction) {
                    if let Some(new_space) = next_space(direction) {
                        let new_layout = self.layout(new_space);
                        self.tree.move_node_after(self.tree.selection(new_layout), selection);
                    }
                }
                EventResponse {
                    focus_window: self.tree.selected_window_under(selection),
                    ..Default::default()
                }
            }
            LayoutCommand::Split(orientation) => {
                // Don't mark as written yet, since merely splitting doesn't
                // usually have a visible effect.
                let selection = self.tree.selection(layout);
                self.tree.nest_in_container(layout, selection, ContainerKind::from(orientation));
                EventResponse::default()
            }
            LayoutCommand::ToggleOrientation => {
                if let Some(parent) = self.tree.selection(layout).parent(self.tree.map()) {
                    let kind = self.tree.container_kind(parent);
                    self.tree.set_container_kind(parent, kind.flip());
                }
                EventResponse::default()
            }
            LayoutCommand::Group(orientation) => {
                if let Some(parent) = self.tree.selection(layout).parent(self.tree.map()) {
                    self.tree.set_container_kind(parent, ContainerKind::group(orientation));
                }
                EventResponse::default()
            }
            LayoutCommand::Ungroup => {
                if let Some(parent) = self.tree.selection(layout).parent(self.tree.map()) {
                    if self.tree.container_kind(parent).is_group() {
                        self.tree.set_container_kind(
                            parent,
                            self.tree.last_ungrouped_container_kind(parent),
                        )
                    }
                }
                EventResponse::default()
            }
            LayoutCommand::Balance => {
                let root = self.tree.root(layout);
                self.tree.balance(root);
                EventResponse::default()
            }
            LayoutCommand::ToggleFullscreen => {
                // We don't consider this a structural change so don't save the
                // layout.
                let node = self.tree.selection(layout);
                if self.tree.toggle_fullscreen(node) {
                    // If we have multiple windows in the newly fullscreen node,
                    // make sure they are on top.
                    let node_windows = node
                        .traverse_preorder(self.tree.map())
                        .flat_map(|n| self.tree.window_at(n))
                        .collect();
                    EventResponse {
                        frame_overrides: vec![],
                        raise_windows: node_windows,
                        focus_window: None,
                    }
                } else {
                    EventResponse::default()
                }
            }
            LayoutCommand::Resize { direction, percent } => {
                let percent = percent.clamp(-100.0, 100.0);
                let node = self.tree.selection(layout);
                match direction {
                    Some(direction) => self.tree.resize(node, percent / 100.0, direction),
                    None => self.tree.resize_smart(node, percent / 100.0),
                };
                EventResponse::default()
            }
            LayoutCommand::CycleColumnWidth => {
                if !self.tree.is_scroll_layout(layout) {
                    return EventResponse::default();
                }
                let presets = &self.scroll_config().column_width_presets;
                if presets.is_empty() {
                    return EventResponse::default();
                }
                let selection = self.tree.selection(layout);
                if let Some(col) = self.tree.column_of(layout, selection) {
                    let current_proportion = self.tree.proportion(col).unwrap_or(1.0);
                    let next = presets
                        .iter()
                        .find(|&&p| p > current_proportion + 0.01)
                        .or(presets.first())
                        .copied()
                        .unwrap_or(current_proportion);
                    let delta = next - current_proportion;
                    if delta.abs() > 0.001 {
                        self.tree.resize(col, delta, Direction::Right);
                    }
                }
                EventResponse::default()
            }
            LayoutCommand::ToggleColumnTabbed => {
                if !self.tree.is_scroll_layout(layout) {
                    return EventResponse::default();
                }
                let selection = self.tree.selection(layout);
                if let Some(col) = self.tree.column_of(layout, selection) {
                    let new_kind = match self.tree.container_kind(col) {
                        ContainerKind::Vertical => ContainerKind::Tabbed,
                        ContainerKind::Tabbed => ContainerKind::Vertical,
                        other => other,
                    };
                    self.tree.set_container_kind(col, new_kind);
                }
                EventResponse::default()
            }
            LayoutCommand::ChangeLayoutKind => {
                let old_kind = self.tree.layout_kind(layout);
                let new_kind = match old_kind {
                    LayoutKind::Tree => LayoutKind::Scroll,
                    LayoutKind::Scroll => LayoutKind::Tree,
                };
                let new_layout = Self::convert_layout_kind(
                    &mut self.tree,
                    &self.scroll_cfg,
                    self.focused_window,
                    layout,
                    new_kind,
                );
                mapping.replace_active_layout(new_layout);
                self.viewports.remove(&layout);
                EventResponse::default()
            }
        }
    }
}

impl LayoutManager {
    fn is_floating(&self) -> bool {
        if let Some(focus) = self.focused_window {
            self.floating_windows.contains(&focus)
        } else {
            false
        }
    }

    fn add_floating_window(&mut self, wid: WindowId, space: Option<SpaceId>) {
        if let Some(space) = space {
            self.active_floating_windows.insert(space, wid);
        }
        self.floating_windows.insert(wid);
    }

    fn remove_floating_window(&mut self, wid: WindowId, space: Option<SpaceId>) {
        if let Some(space) = space {
            let layout = self.layout(space);
            let selection = self.tree.selection(layout);
            let node = self.tree.add_window_after(layout, selection, wid);
            self.tree.select(node);
            self.active_floating_windows.remove(space, wid);
        }
        self.floating_windows.remove(&wid);
    }

    fn capture_tiled_placement(&self, layout: LayoutId, node: NodeId) -> SavedTiledPlacement {
        if self.tree.is_scroll_layout(layout)
            && let Some(col) = self.tree.column_of(layout, node)
        {
            let (prev_col, next_col) = self.tree.sibling_windows(col);
            let (prev_in_col, next_in_col) = self.tree.sibling_windows(node);
            SavedTiledPlacement::Scroll {
                column_weight: self.tree.weight(col),
                prev_col,
                next_col,
                in_col_proportion: self.tree.node_proportion(node),
                prev_in_col,
                next_in_col,
            }
        } else {
            let (prev_sibling, next_sibling) = self.tree.sibling_windows(node);
            SavedTiledPlacement::Tree {
                proportion: self.tree.node_proportion(node),
                prev_sibling,
                next_sibling,
            }
        }
    }

    fn restore_window_on_space(&mut self, space: SpaceId, wid: WindowId, info: &LayoutWindowInfo) {
        let mut saved = self.minimized_windows.remove(&wid);
        self.floating_restore_frames
            .entry(wid)
            .or_insert(FloatingRestoreFrame { frame: info.frame });
        if self.floating_windows.contains(&wid) {
            self.add_floating_window(wid, Some(space));
            return;
        }
        let layout = self.layout(space);
        if self.tree.window_node(layout, wid).is_some() {
            return;
        }
        // Keep windows that were tiled before minimizing tiled on restore.
        let class = if saved.is_some() {
            WindowClass::Regular
        } else {
            classify_window(&self.window_rules, info)
        };
        match class {
            WindowClass::Untracked => (),
            WindowClass::FloatByDefault => self.add_floating_window(wid, Some(space)),
            WindowClass::Regular => {
                let placement = saved.as_mut().and_then(|s| s.placements.remove(&layout));
                self.insert_restored_window(layout, wid, placement);
            }
        }
    }

    fn insert_restored_window(
        &mut self,
        layout: LayoutId,
        wid: WindowId,
        placement: Option<SavedTiledPlacement>,
    ) {
        let anchor_in = |tree: &LayoutTree, prev: Option<WindowId>, next: Option<WindowId>| {
            prev.and_then(|p| tree.window_node(layout, p))
                .map(|n| (n, SiblingSide::After))
                .or_else(|| {
                    next.and_then(|n| tree.window_node(layout, n)).map(|n| (n, SiblingSide::Before))
                })
        };
        match placement {
            Some(SavedTiledPlacement::Tree {
                proportion,
                prev_sibling,
                next_sibling,
            }) => {
                let node = match anchor_in(&self.tree, prev_sibling, next_sibling) {
                    Some((anchor, SiblingSide::After)) => {
                        self.tree.add_window_after(layout, anchor, wid)
                    }
                    Some((anchor, SiblingSide::Before)) => {
                        self.tree.add_window_before(layout, anchor, wid)
                    }
                    None => self.tree.add_window_after(layout, self.tree.selection(layout), wid),
                };
                if let Some(p) = proportion {
                    self.tree.set_node_proportion(node, p);
                }
            }
            Some(SavedTiledPlacement::Scroll {
                column_weight,
                prev_col,
                next_col,
                in_col_proportion,
                prev_in_col,
                next_in_col,
            }) => {
                if let Some((anchor, side)) = anchor_in(&self.tree, prev_in_col, next_in_col) {
                    let node = match side {
                        SiblingSide::After => self.tree.add_window_after(layout, anchor, wid),
                        SiblingSide::Before => self.tree.add_window_before(layout, anchor, wid),
                    };
                    if let Some(p) = in_col_proportion {
                        self.tree.set_node_proportion(node, p);
                    }
                } else {
                    let anchor = anchor_in(&self.tree, prev_col, next_col);
                    self.tree.insert_scroll_column(layout, wid, anchor, column_weight);
                }
            }
            None if self.tree.is_scroll_layout(layout) => {
                self.add_scroll_window(layout, wid);
            }
            None => {
                self.tree.add_window_after(layout, self.tree.selection(layout), wid);
            }
        }
    }
}

/// Tracks which floating windows are present on each space.
#[derive(Default)]
struct ActiveFloatingWindows {
    by_space: HashMap<SpaceId, HashMap<pid_t, HashSet<WindowId>>>,
}

impl ActiveFloatingWindows {
    fn insert(&mut self, space: SpaceId, wid: WindowId) {
        self.by_space.entry(space).or_default().entry(wid.pid).or_default().insert(wid);
    }

    fn remove(&mut self, space: SpaceId, wid: WindowId) {
        if let Some(by_pid) = self.by_space.get_mut(&space)
            && let Some(wids) = by_pid.get_mut(&wid.pid)
        {
            wids.remove(&wid);
        }
    }

    fn contains(&self, space: SpaceId, wid: WindowId) -> bool {
        self.by_space
            .get(&space)
            .and_then(|by_pid| by_pid.get(&wid.pid))
            .is_some_and(|wids| wids.contains(&wid))
    }

    fn remove_window(&mut self, wid: WindowId) {
        for by_pid in self.by_space.values_mut() {
            if let Some(wids) = by_pid.get_mut(&wid.pid) {
                wids.remove(&wid);
            }
        }
    }

    fn remove_app(&mut self, pid: pid_t) {
        for by_pid in self.by_space.values_mut() {
            by_pid.remove(&pid);
        }
    }

    fn retain_apps(&mut self, mut keep: impl FnMut(pid_t) -> bool) {
        for by_pid in self.by_space.values_mut() {
            by_pid.retain(|&pid, _| keep(pid));
        }
    }
    /// Clears the set of floating windows for one app on one space and returns a
    /// handle for inserting that app's current floating windows.
    fn reset_app(&mut self, space: SpaceId, pid: pid_t) -> &mut HashSet<WindowId> {
        let set = self.by_space.entry(space).or_default().entry(pid).or_default();
        set.clear();
        set
    }

    fn in_space(&self, space: SpaceId) -> impl Iterator<Item = WindowId> + '_ {
        self.by_space
            .get(&space)
            .into_iter()
            .flat_map(|by_pid| by_pid.values().flatten().copied())
    }
}

impl LayoutManager {
    pub fn calculate_layout(
        &self,
        space: SpaceId,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> Vec<(WindowId, CGRect)> {
        let layout = self.layout(space);
        //debug!("{}", self.tree.draw_tree(space));
        let frames = self.tree.calculate_layout(layout, screen, config);
        if self.scroll_enabled && self.tree.is_scroll_layout(layout) {
            if let Some(vp) = self.viewports.get(&layout) {
                return vp.apply_viewport_to_frames(screen, frames, now);
            }
        }
        frames
    }

    pub fn calculate_layout_and_groups(
        &self,
        space: SpaceId,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> (Vec<(WindowId, CGRect)>, Vec<crate::model::GroupBarInfo>) {
        let layout = self.layout(space);
        let (sizes, mut groups) = self.tree.calculate_layout_and_groups(layout, screen, config);
        if self.is_floating() {
            // Make sure group bars don't cover the floating windows.
            for group in &mut groups {
                group.is_on_top = false;
            }
        }
        if self.scroll_enabled && self.tree.is_scroll_layout(layout) {
            if let Some(vp) = self.viewports.get(&layout) {
                let transformed = vp.apply_viewport_to_frames(screen, sizes, now);
                for group in &mut groups {
                    group.indicator_frame = vp.offset_rect(group.indicator_frame, now);
                }
                return (transformed, groups);
            }
        }
        (sizes, groups)
    }
}

impl LayoutManager {
    fn scroll_config(&self) -> &ScrollConfig {
        &self.scroll_cfg
    }

    fn add_scroll_window(&mut self, layout: LayoutId, wid: WindowId) {
        let new_column = self.scroll_config().new_window_in_column == NewWindowPlacement::NewColumn;
        self.tree.add_window_to_scroll_column_with_visible(
            layout,
            wid,
            new_column,
            self.scroll_config().visible_columns,
        );
    }

    pub fn viewport(&self, layout: LayoutId) -> Option<&ViewportState> {
        self.viewports.get(&layout)
    }

    pub fn viewport_mut(&mut self, layout: LayoutId, screen_width: f64) -> &mut ViewportState {
        self.viewports.entry(layout).or_insert_with(|| ViewportState::new(screen_width))
    }

    pub fn clear_user_scrolling(&mut self, space: SpaceId) {
        let layout = self.layout(space);
        if let Some(vp) = self.viewports.get_mut(&layout) {
            vp.user_scrolling = false;
        }
    }

    pub fn update_viewport_for_focus(
        &mut self,
        space: SpaceId,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) {
        if !self.scroll_enabled {
            return;
        }
        let layout = self.layout(space);
        if !self.tree.is_scroll_layout(layout) {
            return;
        }

        if self.viewport(layout).map_or(false, |vp| vp.user_scrolling) {
            return;
        }

        let frames = self.tree.calculate_layout(layout, screen, config);
        let selection = self.tree.selection(layout);
        let sel_wid = self.tree.selected_window_under(selection);
        let columns = self.tree.columns(layout);
        let col = self.tree.column_of(layout, selection);
        let center_mode = config.settings.experimental.scroll.center_focused_column;
        let gap = config.settings.inner_gap;

        let vp = self.viewport_mut(layout, screen.size.width);
        vp.set_screen_width(screen.size.width);

        if let Some(wid) = sel_wid {
            if let Some((_, frame)) = frames.iter().find(|(w, _)| *w == wid) {
                if let Some(c) = col {
                    let col_idx = columns.iter().position(|&n| n == c).unwrap_or(0);
                    vp.ensure_column_visible(
                        col_idx,
                        frame.origin.x,
                        frame.size.width,
                        center_mode,
                        gap,
                        now,
                    );
                }
            }
        }
    }

    pub fn has_active_scroll_animation(&self, now: Instant) -> bool {
        if !self.scroll_enabled {
            return false;
        }
        self.viewports.values().any(|vp| vp.is_animating(now))
    }

    pub fn tick_viewports(&mut self, now: Instant) {
        for vp in self.viewports.values_mut() {
            vp.tick(now);
        }
    }

    pub fn handle_scroll_wheel(
        &mut self,
        space: SpaceId,
        delta_x: f64,
        screen: &CGRect,
        config: &crate::config::ScrollConfig,
    ) -> EventResponse {
        self.generation += 1;
        if !self.scroll_enabled {
            return EventResponse::default();
        }
        let layout = self.layout(space);
        if !self.tree.is_scroll_layout(layout) {
            return EventResponse::default();
        }

        let columns = self.tree.columns(layout);
        let col_count = columns.len();
        if col_count == 0 {
            return EventResponse::default();
        }

        let step_threshold = screen.size.width / col_count.min(3) as f64;

        let delta = if config.invert_scroll_direction {
            -delta_x
        } else {
            delta_x
        };
        let scaled_delta = delta * config.scroll_sensitivity;

        let is_discrete = delta_x.abs() < 10.0 && delta_x.fract() == 0.0;
        let (effective_delta, effective_threshold) = if is_discrete {
            (scaled_delta.signum() * step_threshold, step_threshold)
        } else {
            (scaled_delta, step_threshold)
        };

        let vp = self.viewport_mut(layout, screen.size.width);
        vp.set_screen_width(screen.size.width);

        let steps = match vp.accumulate_scroll(effective_delta, effective_threshold) {
            Some(s) => s,
            None => return EventResponse::default(),
        };

        let selection = self.tree.selection(layout);
        let direction = if steps < 0 {
            Direction::Right
        } else {
            Direction::Left
        };
        let abs_steps = steps.unsigned_abs().min(16) as usize;

        let mut current = selection;
        for _ in 0..abs_steps {
            let next = if self.scroll_config().infinite_loop {
                self.tree.traverse_scroll_wrapping(layout, current, direction)
            } else {
                self.tree.traverse(current, direction)
            };
            match next {
                Some(n) => current = n,
                None => break,
            }
        }

        if current == selection {
            return EventResponse::default();
        }

        self.clear_user_scrolling(space);
        let focus_window = self.tree.window_at(current);
        let raise_windows = self.tree.select_returning_surfaced_windows(current);
        EventResponse {
            frame_overrides: vec![],
            focus_window,
            raise_windows,
        }
    }

    /// Whether the app under `point` would start a resize once clicked.
    ///
    /// The resize itself is performed by the app; we get updates through
    /// [`LayoutEvent::WindowResized`].
    pub(crate) fn is_on_scroll_resize_edge(
        &self,
        space: SpaceId,
        point: CGPoint,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> bool {
        if !self.scroll_enabled {
            return false;
        }
        let Some(layout) = self.try_layout(space) else {
            return false;
        };
        if !self.tree.is_scroll_layout(layout) {
            return false;
        }
        let frames = self.calculate_layout(space, screen, config, now);
        frames.iter().any(|(_, frame)| is_in_resize_band(point, *frame))
    }

    pub fn hit_test_scroll_window(
        &self,
        space: SpaceId,
        point: CGPoint,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> Option<(WindowId, NodeId)> {
        if !self.scroll_enabled {
            return None;
        }
        let layout = self.try_layout(space)?;
        if !self.tree.is_scroll_layout(layout) {
            return None;
        }
        let frames = self.calculate_layout(space, screen, config, now);
        for (wid, frame) in &frames {
            if frame.contains(point) {
                let node = self.tree.window_node(layout, *wid)?;
                return Some((*wid, node));
            }
        }
        None
    }

    /// Call this when a user resize of a tiled window ends, so the viewport
    /// is free to follow the selected column again.
    pub fn end_user_resize(&mut self, space: SpaceId) {
        if !self.scroll_enabled {
            return;
        }
        self.clear_user_scrolling(space);
    }

    pub fn begin_interactive_move(
        &mut self,
        space: SpaceId,
        wid: WindowId,
        node: NodeId,
        mouse: CGPoint,
    ) -> bool {
        if self.interactive_move.is_some() {
            return false;
        }
        let layout_id = self.layout(space);
        self.interactive_move = Some(InteractiveScrollMove {
            layout_id,
            window_id: wid,
            window_node: node,
            start_mouse: mouse,
            drag_active: false,
        });
        true
    }

    pub fn update_interactive_move(
        &mut self,
        mouse: CGPoint,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) -> bool {
        self.drop_stale_interactive_state();
        let Some(state) = self.interactive_move.as_mut() else {
            return false;
        };
        if !state.drag_active {
            let dx = mouse.x - state.start_mouse.x;
            let dy = mouse.y - state.start_mouse.y;
            if (dx * dx + dy * dy).sqrt() < MOVE_DRAG_THRESHOLD {
                return false;
            }
            state.drag_active = true;
        }
        let source_node = state.window_node;
        let source_wid = state.window_id;
        let layout = state.layout_id;
        let frames = self.tree.calculate_layout(layout, screen, config);
        let vp_opt = self.viewports.get(&layout);

        for (wid, frame) in &frames {
            if *wid == source_wid {
                continue;
            }

            let target_frame;
            if let Some(vp) = vp_opt {
                if !vp.is_visible(*frame, now) {
                    continue;
                }
                target_frame = vp.offset_rect(*frame, now);
            } else {
                target_frame = *frame;
            }

            if target_frame.contains(mouse)
                && let Some(target_node) = self.tree.window_node(layout, *wid)
            {
                self.tree.swap_windows(source_node, target_node);
                self.generation += 1;
                if let Some(state) = self.interactive_move.as_mut() {
                    state.window_node = target_node;
                }
                return true;
            }
        }
        false
    }

    pub fn end_interactive_move(
        &mut self,
        space: SpaceId,
        screen: CGRect,
        config: &Config,
        now: Instant,
    ) {
        if self.interactive_move.take().is_some() {
            self.clear_user_scrolling(space);
            self.update_viewport_for_focus(space, screen, config, now);
        }
    }

    pub fn cancel_interactive_state(&mut self) {
        self.interactive_move = None;
    }

    /// Drops interactive state that refers to a node the tree no longer has.
    fn drop_stale_interactive_state(&mut self) {
        if let Some(state) = &self.interactive_move
            && !self.tree.map().contains(state.window_node)
        {
            self.interactive_move = None;
        }
    }

    fn cancel_interactive_state_for(&mut self, wid: WindowId) {
        if self.interactive_move.as_ref().is_some_and(|state| state.window_id == wid) {
            self.interactive_move = None;
        }
    }

    pub fn has_interactive_state(&self) -> bool {
        self.interactive_move.is_some()
    }
}

impl LayoutManager {
    fn try_layout(&self, space: SpaceId) -> Option<LayoutId> {
        self.layout_mapping.get(&space)?.active_layout().into()
    }

    /// Whether `space` has been exposed and has a layout.
    pub fn has_layout(&self, space: SpaceId) -> bool {
        self.try_layout(space).is_some()
    }

    /// Whether `wid` is currently tracked on `space` (either tiled or floating).
    pub fn has_window(&self, space: SpaceId, wid: WindowId) -> bool {
        self.floating_windows.contains(&wid)
            || self
                .try_layout(space)
                .is_some_and(|layout| self.tree.window_node(layout, wid).is_some())
    }

    fn layout(&self, space: SpaceId) -> LayoutId {
        self.try_layout(space).unwrap()
    }

    /// Return the windows tiled on `space`, or nothing if it has no layout.
    #[cfg(test)]
    pub(crate) fn tiled_windows(&self, space: SpaceId) -> Vec<WindowId> {
        let Some(layout) = self.try_layout(space) else {
            return Vec::new();
        };
        self.tree.visible_windows_under(self.tree.root(layout))
    }

    fn top_layer_windows(&self, space: SpaceId) -> Vec<WindowId> {
        if self.is_floating() {
            // For now don't mess with window order if a floating window is focused.
            return Vec::new();
        }
        let Some(layout) = self.try_layout(space) else {
            return Vec::new();
        };
        self.tree.visible_windows_under(self.tree.root(layout))
    }

    /// Attach the config to a deserialized layout.
    pub fn with_restored_config(mut self, config: Arc<Config>) -> Self {
        // Only the field, not `set_config`: the caller applies the config, and
        // `set_config` also converts layouts the config no longer allows.
        self.config = config;
        self
    }

    /// A counter that changes whenever the serialized state may have changed.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn serialize_to_string(&self) -> String {
        ron::ser::to_string(&self).unwrap()
    }

    // This seems a bit messy, but it's simpler and more robust to write some
    // reactor tests as integration tests with this actor.
    #[cfg(test)]
    pub(super) fn selected_window(&mut self, space: SpaceId) -> Option<WindowId> {
        let layout = self.layout(space);
        self.tree.window_at(self.tree.selection(layout))
    }

    #[cfg(test)]
    pub(super) fn active_layout_kind(&self, space: SpaceId) -> LayoutKind {
        self.tree.layout_kind(self.layout(space))
    }

    #[cfg(test)]
    pub(super) fn floating_windows_in_space(&self, space: SpaceId) -> BTreeSet<WindowId> {
        self.active_floating_windows.in_space(space).collect()
    }

    pub(super) fn floating_restore_frame(&self, wid: WindowId) -> Option<CGRect> {
        self.floating_restore_frames.get(&wid).map(|restore| restore.frame)
    }

    /// Every window present in any layout. Used by the restore snapshot tests to
    /// confirm a deserialized layout retained its window mapping.
    #[cfg(test)]
    pub(crate) fn all_windows(&self) -> std::collections::BTreeSet<WindowId> {
        self.tree
            .layouts()
            .flat_map(|layout| self.tree.visible_windows_under(self.tree.root(layout)))
            .collect()
    }
}

/// Whether `point` is in the band along `frame`'s border where a press starts
/// the app's own resize rather than landing inside the window.
///
/// A window narrower than the band is all border, so it can't be dragged by
/// its middle.
fn is_in_resize_band(point: CGPoint, frame: CGRect) -> bool {
    let threshold = RESIZE_EDGE_THRESHOLD;
    let expanded = CGRect::new(
        CGPoint::new(frame.origin.x - threshold, frame.origin.y - threshold),
        CGSize::new(
            frame.size.width + threshold * 2.0,
            frame.size.height + threshold * 2.0,
        ),
    );
    if !expanded.contains(point) {
        return false;
    }
    let near_vertical_edge = point.x < frame.origin.x + threshold
        || point.x > frame.origin.x + frame.size.width - threshold;
    let near_horizontal_edge = point.y < frame.origin.y + threshold
        || point.y > frame.origin.y + frame.size.height - threshold;
    near_vertical_edge || near_horizontal_edge
}

#[cfg(test)]
impl LayoutManager {
    pub(crate) fn new_for_test() -> Self {
        Self::new(default_config())
    }

    /// Where the space's viewport is scrolled to, for tests outside this
    /// module that can't name a `LayoutId`.
    pub(crate) fn viewport_offset_for_test(&self, space: SpaceId) -> Option<f64> {
        Some(self.viewport(self.try_layout(space)?)?.target_offset())
    }
}

#[cfg(test)]
mod tests {
    use expect_test::expect;
    use objc2_core_foundation::CGPoint;
    use pretty_assertions::assert_eq;
    use test_log::test;

    use super::*;
    use crate::config::WindowRuleConditions;
    use crate::testing::scene::Scene;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> CGRect {
        CGRect::new(CGPoint::new(x as f64, y as f64), CGSize::new(w as f64, h as f64))
    }

    fn make_windows(pid: pid_t, num: u32) -> Vec<(WindowId, LayoutWindowInfo)> {
        (1..=num).map(|idx| (WindowId::new(pid, idx), win_info())).collect()
    }

    fn win_info() -> LayoutWindowInfo {
        LayoutWindowInfo {
            frame: CGRect::ZERO,
            bundle_id: None,
            app_name: None,
            title: None,
            layer: Some(0),
            is_standard: true,
            is_resizable: true,
            ax_role: String::new(),
            ax_subrole: None,
        }
    }

    fn config_with_scroll(enable: bool, default_layout_kind: LayoutKind) -> Arc<Config> {
        let mut config = Config::default();
        config.settings.experimental.scroll.enable = enable;
        config.settings.default_layout_kind = default_layout_kind;
        Arc::new(config)
    }

    #[test]
    fn no_rules_falls_back_to_builtin_heuristics() {
        let mut info = win_info();
        assert_eq!(classify_window(&[], &info), WindowClass::Regular);
        info.is_standard = false;
        assert_eq!(classify_window(&[], &info), WindowClass::FloatByDefault);
    }

    #[test]
    fn app_id_rule_floats_matching_window_only() {
        let rules = [WindowRule {
            conditions: WindowRuleConditions {
                app_id: Some("com.example.X".into()),
                ..Default::default()
            },
            float: true,
        }];

        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);

        info.bundle_id = Some("com.example.Y".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn earlier_rule_wins() {
        let rules = [
            WindowRule {
                conditions: WindowRuleConditions {
                    app_id: Some("com.example.X".into()),
                    title_regex: Some("Dialog".parse().unwrap()),
                    ..Default::default()
                },
                float: true,
            },
            WindowRule {
                conditions: WindowRuleConditions {
                    app_id: Some("com.example.X".into()),
                    ..Default::default()
                },
                float: false,
            },
        ];

        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        info.title = Some("My Dialog".to_owned().into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);

        info.title = Some("Main Window".to_owned().into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn rule_conditions_combine_with_and() {
        let rules = [WindowRule {
            conditions: WindowRuleConditions {
                app_name: Some("Code".into()),
                title_substring: Some("Settings".into()),
                ax_role: Some("AXWindow".into()),
                ax_subrole: Some("AXDialog".into()),
                ..Default::default()
            },
            float: true,
        }];

        let mut info = win_info();
        info.app_name = Some("Visual Studio Code".into());
        info.title = Some("Settings — main".to_owned().into());
        info.ax_role = "AXWindow".into();
        info.ax_subrole = Some("AXDialog".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);

        // One mismatched condition (subrole) means the rule does not apply.
        info.ax_subrole = Some("AXStandardWindow".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn rule_conditions_match_case_insensitively() {
        let rules = [WindowRule {
            conditions: WindowRuleConditions {
                app_id: Some("COM.EXAMPLE.x".into()),
                app_name: Some("code".into()),
                title_regex: Some("dialog".parse().unwrap()),
                title_substring: Some("SETTINGS".into()),
                ax_role: Some("axwindow".into()),
                ax_subrole: Some("AXDIALOG".into()),
            },
            float: true,
        }];

        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        info.app_name = Some("Visual Studio Code".into());
        info.title = Some("Settings Dialog".to_owned().into());
        info.ax_role = "AXWindow".into();
        info.ax_subrole = Some("AXDialog".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::FloatByDefault);
    }

    #[test]
    fn condition_does_not_match_when_attribute_is_absent() {
        // A rule that requires an attribute must not match a window that lacks
        // it; the condition should fail rather than be skipped.
        let rules = [WindowRule {
            conditions: WindowRuleConditions {
                app_id: Some("com.example.X".into()),
                ..Default::default()
            },
            float: true,
        }];
        let mut info = win_info();
        info.bundle_id = None;
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn rule_overrides_builtin_float_heuristics() {
        // System Preferences floats by default; a rule can force it to tile.
        let rules = [WindowRule {
            conditions: WindowRuleConditions {
                app_id: Some("com.apple.systempreferences".into()),
                ..Default::default()
            },
            float: false,
        }];
        let mut info = win_info();
        info.bundle_id = Some("com.apple.systempreferences".into());
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);

        // A non-resizable window floats by default; a rule can force it to tile.
        let rules = [WindowRule {
            conditions: WindowRuleConditions {
                app_id: Some("com.example.X".into()),
                ..Default::default()
            },
            float: false,
        }];
        let mut info = win_info();
        info.bundle_id = Some("com.example.X".into());
        info.is_resizable = false;
        assert_eq!(classify_window(&rules, &info), WindowClass::Regular);
    }

    #[test]
    fn rules_cannot_override_untracked_phantom_windows() {
        let rules = [WindowRule {
            conditions: WindowRuleConditions::default(),
            float: true,
        }];
        let mut info = win_info();
        info.layer = Some(3);
        assert_eq!(classify_window(&rules, &info), WindowClass::Untracked);
    }

    impl LayoutManager {
        fn layout_sorted(&self, space: SpaceId, screen: CGRect) -> Vec<(WindowId, CGRect)> {
            let mut layout = self.calculate_layout(
                space,
                screen,
                &Config::default(), // TODO stop being lazy
                Instant::now(),
            );
            layout.sort_by_key(|(wid, _)| *wid);
            layout
        }

        fn scene(&self, space: SpaceId, screen: CGRect) -> Scene {
            Scene::of(screen, self.layout_sorted(space, screen))
        }
    }

    #[test]
    fn it_maintains_separate_layouts_for_each_screen_size() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);
        // Set up the starting layout.
        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        _ = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Up));
        let one_on_top = mgr.scene(space, screen1).draw();
        expect![[r#"
            ┌───────────────────────┐
            │ a1                    │
            │                       │
            │                       │
            │                       │
            │                       │
            ├───────────┬───────────┤
            │ a2        │ a3        │
            │           │           │
            │           │           │
            │           │           │
            │           │           │
            └───────────┴───────────┘
        "#]]
        .assert_eq(&one_on_top);

        // Introduce new screen size.
        let screen2 = rect(0, 0, 1200, 1200);
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            one_on_top,
            mgr.scene(space, screen2).draw(),
            "layout was not correctly scaled to new screen size"
        );

        // Change the layout for the second screen size.
        _ = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Down));
        let three_columns = mgr.scene(space, screen2).draw();
        expect![[r#"
            ┌───────┬───────┬───────┐
            │ a1    │ a2    │ a3    │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            │       │       │       │
            └───────┴───────┴───────┘
        "#]]
        .assert_eq(&three_columns);

        // Switch back to the first size; the layout should be the same as before.
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(one_on_top, mgr.scene(space, screen1).draw());

        // Switch back to the second size.
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(three_columns, mgr.scene(space, screen2).draw());
    }

    #[test]
    fn it_keeps_a_tab_reorder_to_its_screen_size() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);
        let wid = |idx| WindowId::new(pid, idx);
        let tabs = |mgr: &LayoutManager, screen| {
            let (_, groups) =
                mgr.calculate_layout_and_groups(space, screen, &Config::default(), Instant::now());
            groups[0].windows.clone()
        };

        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], wid(1), false));
        _ = mgr.handle_command(Some(space), None, &[space], Group(Orientation::Horizontal));
        assert_eq!(tabs(&mgr, screen1), [wid(1), wid(2), wid(3)]);

        // The second screen size starts out sharing the layout.
        let screen2 = rect(0, 0, 1200, 1200);
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(MoveGroupChild {
            space_id: space,
            window: wid(1),
            onto: wid(3),
        });
        assert_eq!(tabs(&mgr, screen2), [wid(2), wid(3), wid(1)]);

        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(tabs(&mgr, screen1), [wid(1), wid(2), wid(3)]);

        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(tabs(&mgr, screen2), [wid(2), wid(3), wid(1)]);
    }

    #[test]
    fn select_window_selects_and_surfaces_windows() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let wid = |idx| WindowId::new(pid, idx);
        let screen = rect(0, 0, 120, 120);

        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));
        _ = mgr.handle_event(WindowFocused(vec![space], wid(1), false));
        // Put wid(1) and wid(3) in a vertical split inside the first tab,
        // with wid(2) as the second tab.
        _ = mgr.handle_command(Some(space), None, &[space], Group(Orientation::Horizontal));
        _ = mgr.handle_command(Some(space), None, &[space], Split(Orientation::Vertical));
        let (_, wid3_info) = make_windows(pid, 3).pop().unwrap();
        _ = mgr.handle_event(WindowAdded(space, wid(3), wid3_info));

        // Switch to wid(2) (the second tab).
        let response = mgr.handle_event(SelectWindow {
            spaces: vec![space],
            wid: wid(2),
        });
        assert_eq!(mgr.selected_window(space), Some(wid(2)));
        assert_eq!(response.focus_window, Some(wid(2)));

        // Selecting wid(1) selects it and surfaces both windows in its split.
        let response = mgr.handle_event(SelectWindow {
            spaces: vec![space],
            wid: wid(1),
        });
        assert_eq!(mgr.selected_window(space), Some(wid(1)));
        assert_eq!(response.focus_window, Some(wid(1)));
        assert!(response.raise_windows.contains(&wid(1)));
        assert!(response.raise_windows.contains(&wid(3)));
    }

    #[test]
    fn it_culls_unmodified_layouts() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);

        // Set up the starting layout but do not modify it.
        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 40, 120)),
                (WindowId::new(pid, 2), rect(40, 0, 40, 120)),
                (WindowId::new(pid, 3), rect(80, 0, 40, 120)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        // Introduce new screen size.
        let screen2 = rect(0, 0, 1200, 1200);
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 400, 1200)),
                (WindowId::new(pid, 2), rect(400, 0, 400, 1200)),
                (WindowId::new(pid, 3), rect(800, 0, 400, 1200)),
            ],
            mgr.layout_sorted(space, screen2),
            "layout was not correctly scaled to new screen size"
        );

        // Change the layout for the second screen size.
        _ = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Up));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 1200, 600)),
                (WindowId::new(pid, 2), rect(0, 600, 600, 600)),
                (WindowId::new(pid, 3), rect(600, 600, 600, 600)),
            ],
            mgr.layout_sorted(space, screen2),
        );

        // Switch back to the first size. We should see a downscaled
        // version of the modified layout.
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 120, 60)),
                (WindowId::new(pid, 2), rect(0, 60, 60, 60)),
                (WindowId::new(pid, 3), rect(60, 60, 60, 60)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        // Switch to a third size. We should see a scaled version of the same.
        let screen3 = rect(0, 0, 12, 12);
        _ = mgr.handle_event(SpaceExposed(space, screen3.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 12, 6)),
                (WindowId::new(pid, 2), rect(0, 6, 6, 6)),
                (WindowId::new(pid, 3), rect(6, 6, 6, 6)),
            ],
            mgr.layout_sorted(space, screen3),
        );

        // Modify the layout.
        _ = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Left));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 6, 12)),
                (WindowId::new(pid, 2), rect(6, 0, 3, 12)),
                (WindowId::new(pid, 3), rect(9, 0, 3, 12)),
            ],
            mgr.layout_sorted(space, screen3),
        );

        // Switch back to the first size. We should see a scaled
        // version of the newly modified layout.
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 60, 120)),
                (WindowId::new(pid, 2), rect(60, 0, 30, 120)),
                (WindowId::new(pid, 3), rect(90, 0, 30, 120)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        // Modify the layout in the first size.
        _ = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Right));

        // Switch back to the second screen size, then the first, then the
        // second again. Since the layout was modified in the second size, the
        // windows should go back to the way they were laid out then.
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 1200, 600)),
                (WindowId::new(pid, 2), rect(0, 600, 600, 600)),
                (WindowId::new(pid, 3), rect(600, 600, 600, 600)),
            ],
            mgr.layout_sorted(space, screen2),
        );
    }

    #[test]
    fn floating_window_placement() {
        use LayoutEvent::*;
        let space = SpaceId::new(1);
        let pid = 1;
        let screen = rect(0, 0, 1000, 800);
        let float = |size| {
            let mut mgr = LayoutManager::new_for_test();
            _ = mgr.handle_event(SpaceExposed(space, screen.size));
            _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));
            _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
            let placement = FloatingPlacement {
                position: FloatingPosition::Center,
                size,
            };
            mgr.handle_command(
                Some(space),
                Some(screen),
                &[],
                LayoutCommand::ToggleWindowFloating(placement),
            )
            .frame_overrides
        };
        let wid = WindowId::new(pid, 1);

        let half = FloatingSize::Percent(0.5);
        assert_eq!(float(half), vec![(wid, rect(250, 200, 500, 400))]);
        let wide = FloatingSize::Percents { width: 0.8, height: 0.5 };
        assert_eq!(float(wide), vec![(wid, rect(100, 200, 800, 400))]);
    }

    #[test]
    fn floating_window_restores_placed_frame() {
        use LayoutEvent::*;
        let space = SpaceId::new(1);
        let pid = 1;
        let screen = rect(0, 0, 1000, 800);
        let wid = WindowId::new(pid, 1);
        let mut mgr = LayoutManager::new_for_test();
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));
        _ = mgr.handle_event(WindowFocused(vec![space], wid, false));
        let mut toggle = |placement| {
            mgr.handle_command(
                Some(space),
                Some(screen),
                &[],
                LayoutCommand::ToggleWindowFloating(placement),
            )
            .frame_overrides
        };

        let centered = FloatingPlacement {
            position: FloatingPosition::Center,
            size: FloatingSize::Percent(0.5),
        };
        toggle(centered);
        toggle(FloatingPlacement::default());
        assert_eq!(
            toggle(FloatingPlacement::default()),
            vec![(wid, rect(250, 200, 500, 400))]
        );

        // A larger size at the last position is kept on the screen.
        toggle(FloatingPlacement::default());
        let larger = FloatingPlacement {
            position: FloatingPosition::LastFloating,
            size: FloatingSize::Percent(0.8),
        };
        assert_eq!(toggle(larger), vec![(wid, rect(200, 160, 800, 640))]);

        // Centering keeps the last size.
        toggle(FloatingPlacement::default());
        let center_last = FloatingPlacement {
            position: FloatingPosition::Center,
            size: FloatingSize::LastFloating,
        };
        assert_eq!(toggle(center_last), vec![(wid, rect(100, 80, 800, 640))]);
    }

    #[test]
    fn layout_command_ron_round_trip() {
        let sizes = [
            FloatingSize::LastFloating,
            FloatingSize::Percent(0.5),
            FloatingSize::Percents { width: 0.8, height: 0.25 },
        ];
        let mut commands = vec![
            LayoutCommand::NextLayout,
            LayoutCommand::MoveFocus(Direction::Left),
        ];
        for position in [FloatingPosition::LastFloating, FloatingPosition::Center] {
            for size in sizes {
                commands.push(LayoutCommand::ToggleWindowFloating(FloatingPlacement {
                    position,
                    size,
                }));
            }
        }
        for command in commands {
            let serialized = ron::ser::to_string(&command).unwrap();
            let deserialized: LayoutCommand =
                ron::de::from_str(&serialized).unwrap_or_else(|err| panic!("{serialized}: {err}"));
            assert_eq!(format!("{command:?}"), format!("{deserialized:?}"));
        }

        // Traces recorded before ToggleWindowFloating took options.
        let bare: LayoutCommand = ron::de::from_str("toggle_window_floating").unwrap();
        assert!(matches!(
            bare,
            LayoutCommand::ToggleWindowFloating(placement)
                if placement == FloatingPlacement::default()
        ));
    }

    #[test]
    fn floating_window_full_size_on_offset_screen() {
        use LayoutEvent::*;
        let space = SpaceId::new(1);
        let pid = 1;
        let wid = WindowId::new(pid, 1);
        let screen = CGRect::new(CGPoint::new(1440.1, 0.3), CGSize::new(1920.7, 1080.9));
        let mut mgr = LayoutManager::new_for_test();
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));
        _ = mgr.handle_event(WindowFocused(vec![space], wid, false));
        let mut toggle = |placement| {
            mgr.handle_command(
                Some(space),
                Some(screen),
                &[],
                LayoutCommand::ToggleWindowFloating(placement),
            )
            .frame_overrides
        };
        let centered = FloatingPlacement {
            position: FloatingPosition::Center,
            size: FloatingSize::Percent(0.5),
        };
        toggle(centered);
        toggle(FloatingPlacement::default());

        let full = FloatingPlacement {
            position: FloatingPosition::LastFloating,
            size: FloatingSize::Percent(1.0),
        };
        let frames = toggle(full);
        let [(_, frame)] = frames[..] else {
            panic!("unexpected frames {frames:?}");
        };
        assert!((frame.origin.x - screen.origin.x).abs() < 1e-6, "{frame:?}");
        assert!((frame.origin.y - screen.origin.y).abs() < 1e-6, "{frame:?}");
        assert_eq!(frame.size, screen.size);
    }

    #[test]
    fn floating_window_placement_on_disabled_space() {
        use LayoutEvent::*;
        let wid = WindowId::new(1, 1);
        let screen = rect(0, 0, 1000, 800);
        let mut mgr = LayoutManager::new_for_test();
        _ = mgr.handle_event(WindowFocused(vec![], wid, false));
        let centered = FloatingPlacement {
            position: FloatingPosition::Center,
            size: FloatingSize::Percent(0.5),
        };
        let response = mgr.handle_command(
            None,
            Some(screen),
            &[],
            LayoutCommand::ToggleWindowFloating(centered),
        );
        assert_eq!(response.frame_overrides, vec![(wid, rect(250, 200, 500, 400))]);
    }

    #[test]
    fn floating_windows() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let config = &Config::default();

        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));

        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // Make the first window float.
        _ = mgr.handle_command(
            Some(space),
            None,
            &[],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );
        let sizes: HashMap<_, _> = mgr
            .calculate_layout(space, screen1, config, Instant::now())
            .into_iter()
            .collect();
        assert_eq!(sizes[&WindowId::new(pid, 2)], rect(0, 0, 60, 120));
        assert_eq!(sizes[&WindowId::new(pid, 3)], rect(60, 0, 60, 120));

        // Toggle back to the tiled windows.
        let response = mgr.handle_command(Some(space), None, &[space], ToggleFocusFloating);
        assert_eq!(
            vec![WindowId::new(pid, 3), WindowId::new(pid, 2)],
            response.raise_windows
        );
        assert_eq!(Some(WindowId::new(pid, 2)), response.focus_window);
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }

        // Make the second window float.
        _ = mgr.handle_command(
            Some(space),
            None,
            &[],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );
        let sizes: HashMap<_, _> = mgr
            .calculate_layout(space, screen1, config, Instant::now())
            .into_iter()
            .collect();
        assert_eq!(sizes[&WindowId::new(pid, 3)], rect(0, 0, 120, 120));

        // Toggle back to tiled.
        let response = mgr.handle_command(Some(space), None, &[space], ToggleFocusFloating);
        assert_eq!(vec![WindowId::new(pid, 3)], response.raise_windows);
        assert_eq!(Some(WindowId::new(pid, 3)), response.focus_window);
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }

        // Toggle back to floating.
        let response = mgr.handle_command(Some(space), None, &[space], ToggleFocusFloating);
        assert_eq!(vec![WindowId::new(pid, 1)], response.raise_windows);
        assert_eq!(Some(WindowId::new(pid, 2)), response.focus_window);
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }
    }

    #[test]
    fn floating_windows_space_disabled() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let config = &Config::default();

        _ = mgr.handle_event(WindowFocused(vec![], WindowId::new(pid, 1), false));

        // Make the first window float.
        _ = mgr.handle_command(
            None,
            None,
            &[],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );

        // Enable the space.
        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));

        let sizes: HashMap<_, _> = mgr
            .calculate_layout(space, screen1, config, Instant::now())
            .into_iter()
            .collect();
        assert_eq!(sizes[&WindowId::new(pid, 2)], rect(0, 0, 60, 120));
        assert_eq!(sizes[&WindowId::new(pid, 3)], rect(60, 0, 60, 120));

        // Toggle back to the tiled windows.
        let response = mgr.handle_command(Some(space), None, &[space], ToggleFocusFloating);
        let mut raised_windows = response.raise_windows;
        raised_windows.extend(response.focus_window);
        raised_windows.sort();
        assert_eq!(
            vec![WindowId::new(pid, 2), WindowId::new(pid, 3)],
            raised_windows
        );
        // This if let is kind of load bearing for this test: previously we
        // allowed passing None for the window id of this event, except we
        // did that in the test but not in production. This led to an uncaught
        // bug!
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }

        // Toggle back to floating.
        let response = mgr.handle_command(Some(space), None, &[space], ToggleFocusFloating);
        assert!(response.raise_windows.is_empty());
        assert_eq!(Some(WindowId::new(pid, 1)), response.focus_window);
        if let Some(focus) = response.focus_window {
            _ = mgr.handle_event(WindowFocused(vec![space], focus, false));
        }
    }

    #[test]
    fn space_exposed_does_not_bury_focused_floating_window() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen1 = rect(0, 0, 120, 120);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // With a tiled window focused, re-exposing the space (e.g. via mission
        // control) raises the tiled windows on top.
        let response = mgr.handle_event(SpaceExposed(space, screen1.size));
        assert!(!response.raise_windows.is_empty());

        // Float the focused window and re-expose the space. The floating window
        // must not be buried, so no tiled windows are raised over it.
        _ = mgr.handle_command(
            Some(space),
            None,
            &[],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );
        let response = mgr.handle_event(SpaceExposed(space, screen1.size));
        assert!(
            response.raise_windows.is_empty()
                || response.raise_windows.contains(&WindowId::new(pid, 1))
        );
    }

    #[test]
    fn it_adds_new_windows_behind_selection() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 5);

        let screen1 = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows.clone()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 5), false));
        _ = mgr.handle_command(
            Some(space),
            None,
            &[],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );
        _ = mgr.handle_command(Some(space), None, &[space], ToggleFocusFloating);
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_command(Some(space), None, &[space], Split(Orientation::Vertical));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 3), false));
        _ = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Left));

        expect![[r#"
            ┌───────┬───────┬───────┐
            │ a1    │ a2    │ a4    │
            │       ├───────┤       │
            │       │ a3    │       │
            └───────┴───────┴───────┘
        "#]]
        .assert_eq(&mgr.scene(space, screen1).draw());

        // Add a new window when the left window is selected.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 6), win_info()));
        let scene = mgr.scene(space, screen1);
        scene.assert("a6").right_of("a1").left_of("a2").left_of("a3").same_size_as("a1");
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 6)));

        // Add a new window when the top middle is selected.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 6), win_info()));
        let scene = mgr.scene(space, screen1);
        scene.assert("a6").below("a2").above("a3").same_size_as("a2");
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 6)));

        // Same thing, but unfloat an existing window instead of making a new one.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 5), false));
        _ = mgr.handle_command(
            Some(space),
            None,
            &[],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );
        let scene = mgr.scene(space, screen1);
        scene.assert("a5").below("a2").above("a3").same_size_as("a2");
        _ = mgr.handle_command(
            Some(space),
            None,
            &[],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );

        // Add a new window when the bottom middle is selected.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 3), false));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 6), win_info()));
        let scene = mgr.scene(space, screen1);
        scene.assert("a6").below("a3").same_size_as("a3");
        scene.assert("a3").below("a2");
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 6)));

        // Add a new window when the right window is selected.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 4), false));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 6), win_info()));
        let scene = mgr.scene(space, screen1);
        scene.assert("a6").right_of("a4").same_size_as("a4");
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 6)));
    }

    #[test]
    fn add_remove_add() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, vec![]));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 1), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 3), win_info()));

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 3)));
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 1)));
        _ = mgr.handle_event(WindowRemoved(WindowId::new(pid, 2)));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 1), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 3), win_info()));

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );
    }

    #[test]
    fn resize_to_full_screen_and_back_preserves_layout() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, vec![]));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 1), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 3), win_info()));

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        _ = mgr.handle_event(WindowResized {
            wid: WindowId::new(pid, 2),
            old_frame: rect(100, 0, 100, 30),
            new_frame: screen1,
            screens: vec![(space, screen1)],
        });

        // Check that the other windows aren't resized (especially to zero);
        // otherwise, we will lose the layout state as we receive nonconforming
        // frame changed events.
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), screen1),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );

        _ = mgr.handle_event(WindowResized {
            wid: WindowId::new(pid, 2),
            old_frame: screen1,
            new_frame: rect(100, 0, 100, 30),
            screens: vec![(space, screen1)],
        });

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 30)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 30)),
            ],
            mgr.layout_sorted(space, screen1),
        );
    }

    #[test]
    fn resize_to_system_full_screen_and_back_preserves_layout() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen1 = rect(0, 10, 300, 20);
        let screen1_full = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen1.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, vec![]));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 1), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 3), win_info()));

        let orig = vec![
            (WindowId::new(pid, 1), rect(0, 10, 100, 20)),
            (WindowId::new(pid, 2), rect(100, 10, 100, 20)),
            (WindowId::new(pid, 3), rect(200, 10, 100, 20)),
        ];
        assert_eq!(orig, mgr.layout_sorted(space, screen1));

        // Simulate a window going fullscreen on the current space.
        //
        // The leftmost window is better for testing because it passes the
        // "only resize in 2 directions" requirement.
        _ = mgr.handle_event(WindowResized {
            wid: WindowId::new(pid, 1),
            old_frame: rect(0, 10, 100, 20),
            new_frame: screen1_full,
            screens: vec![(space, screen1)],
        });

        _ = mgr.handle_event(WindowResized {
            wid: WindowId::new(pid, 1),
            old_frame: screen1_full,
            new_frame: rect(0, 10, 100, 20),
            screens: vec![(space, screen1)],
        });

        assert_eq!(orig, mgr.layout_sorted(space, screen1));
    }

    #[test]
    fn flip_between_screens() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        let screen2 = rect(300, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space1, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space1,
            pid,
            vec![
                (WindowId::new(pid, 1), win_info()),
                (WindowId::new(pid, 2), win_info()),
            ],
        ));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space2,
            pid,
            vec![
                (WindowId::new(pid, 3), win_info()),
                (WindowId::new(pid, 4), win_info()),
            ],
        ));
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 3), false));
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 1), false));

        // Test moving focus between screens.
        assert_eq!(
            mgr.handle_command(
                Some(space1),
                None,
                &[space1, space2],
                MoveFocus(Direction::Right)
            )
            .focus_window,
            Some(WindowId::new(pid, 2))
        );
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 2), false));
        assert_eq!(
            mgr.handle_command(
                Some(space1),
                None,
                &[space1, space2],
                MoveFocus(Direction::Right)
            )
            .focus_window,
            Some(WindowId::new(pid, 3))
        );
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 3), false));
        assert_eq!(
            mgr.handle_command(Some(space2), None, &[space1, space2], MoveFocus(Direction::Left))
                .focus_window,
            Some(WindowId::new(pid, 2))
        );
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], WindowId::new(pid, 3), false));

        // Test moving a node between screens.
        _ = mgr.handle_command(Some(space1), None, &[space1, space2], MoveNode(Direction::Right));
        mgr.debug_tree(space2);
        assert_eq!(
            vec![(WindowId::new(pid, 1), rect(0, 0, 300, 30)),],
            mgr.layout_sorted(space1, screen1),
        );
        assert_eq!(
            vec![
                // Note that 2 is moved to the right of 3.
                (WindowId::new(pid, 2), rect(400, 0, 100, 30)),
                (WindowId::new(pid, 3), rect(300, 0, 100, 30)),
                (WindowId::new(pid, 4), rect(500, 0, 100, 30)),
            ],
            mgr.layout_sorted(space2, screen2),
        );
        assert_eq!(Some(WindowId::new(pid, 2)), mgr.selected_window(space2));

        // Finally, test moving focus after moving the node.
        assert_eq!(
            mgr.handle_command(
                Some(space2),
                None,
                &[space1, space2],
                MoveFocus(Direction::Right)
            )
            .focus_window,
            Some(WindowId::new(pid, 4))
        );
    }

    #[test]
    fn move_node_between_spaces_keeps_window_mapping_consistent() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        let screen2 = rect(300, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space1, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space1,
            pid,
            vec![
                (WindowId::new(pid, 1), win_info()),
                (WindowId::new(pid, 2), win_info()),
            ],
        ));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space2, pid, vec![]));

        let moved = WindowId::new(pid, 2);
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], moved, false));

        // Move the selected window off the right edge of space1, into space2.
        _ = mgr.handle_command(Some(space1), None, &[space1, space2], MoveNode(Direction::Right));

        let windows_in = |mgr: &LayoutManager, space, screen| {
            mgr.layout_sorted(space, screen)
                .into_iter()
                .map(|(wid, _)| wid)
                .collect::<Vec<_>>()
        };
        assert!(!windows_in(&mgr, space1, screen1).contains(&moved));
        assert!(windows_in(&mgr, space2, screen2).contains(&moved));

        // The window <-> layout mapping must follow the node into space2. The
        // old move_node_after reparented the node but left this mapping pointing
        // at space1, so window_node lookups returned the wrong layout. This is
        // the long-standing bug this assertion guards against.
        assert_eq!(None, mgr.tree.window_node(mgr.layout(space1), moved));
        assert!(mgr.tree.window_node(mgr.layout(space2), moved).is_some());

        // A follow-up that resolves the window through its mapping now works.
        // Focusing it must select it in space2 (WindowFocused uses window_node),
        // and moving it left must carry it back to space1. With a stale mapping
        // the focus would miss and the window would never return to space1.
        _ = mgr.handle_event(WindowFocused(vec![space1, space2], moved, false));
        _ = mgr.handle_command(Some(space2), None, &[space1, space2], MoveNode(Direction::Left));
        assert!(windows_in(&mgr, space1, screen1).contains(&moved));
        assert!(!windows_in(&mgr, space2, screen2).contains(&moved));
    }

    #[test]
    fn floating_window_space_change_stays_floating() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        let screen2 = rect(300, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space1, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space1, pid, make_windows(pid, 2)));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space2, pid, vec![]));

        // Float the first window on space1.
        let floated = WindowId::new(pid, 1);
        _ = mgr.handle_event(WindowFocused(vec![space1], floated, false));
        _ = mgr.handle_command(
            Some(space1),
            None,
            &[],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );
        assert_eq!(BTreeSet::from([floated]), mgr.floating_windows_in_space(space1));

        // Drag the floating window onto space2.
        _ = mgr.handle_event(WindowSpaceChanged {
            wid: floated,
            added: Some(space2),
            removed: Some(space1),
            info: win_info(),
        });

        // It must remain floating, tracked under space2 and not space1. It must
        // not be tiled into either layout: the old handler called
        // add_window_after unconditionally, which pulled it into space2's tree.
        assert_eq!(BTreeSet::new(), mgr.floating_windows_in_space(space1));
        assert_eq!(BTreeSet::from([floated]), mgr.floating_windows_in_space(space2));
        let tiled = |mgr: &LayoutManager, space, screen| {
            mgr.layout_sorted(space, screen)
                .into_iter()
                .map(|(wid, _)| wid)
                .collect::<Vec<_>>()
        };
        assert!(!tiled(&mgr, space1, screen1).contains(&floated));
        assert!(!tiled(&mgr, space2, screen2).contains(&floated));
    }

    #[test]
    fn window_entering_a_space_for_the_first_time_is_classified() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen = rect(0, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));

        // A window that was off screen when we first saw it never went through
        // classification, so a space change is its first layout event.
        let nonstandard = WindowId::new(pid, 3);
        _ = mgr.handle_event(WindowSpaceChanged {
            wid: nonstandard,
            added: Some(space),
            removed: None,
            info: LayoutWindowInfo {
                is_standard: false,
                ..win_info()
            },
        });

        assert_eq!(
            BTreeSet::from([nonstandard]),
            mgr.floating_windows_in_space(space)
        );
        let tiled = mgr
            .layout_sorted(space, screen)
            .into_iter()
            .map(|(wid, _)| wid)
            .collect::<Vec<_>>();
        assert!(!tiled.contains(&nonstandard));
    }

    #[test]
    fn resize_band_covers_the_border_and_not_the_interior() {
        // The band is RESIZE_EDGE_THRESHOLD (8) wide on each side of the
        // border, so it reaches 92..108 around a left edge at x = 100.
        let frame = rect(100, 100, 200, 100);
        let cases = [
            ((200.0, 150.0), false, "the middle"),
            ((103.0, 150.0), true, "inside the left edge"),
            ((95.0, 150.0), true, "outside the left edge"),
            ((85.0, 150.0), false, "too far outside the left edge"),
            ((295.0, 150.0), true, "inside the right edge"),
            ((285.0, 150.0), false, "inside, past the right band"),
            ((200.0, 103.0), true, "inside the top edge"),
            ((200.0, 195.0), true, "inside the bottom edge"),
            ((103.0, 103.0), true, "the top left corner"),
        ];
        for ((x, y), expected, desc) in cases {
            assert_eq!(
                expected,
                is_in_resize_band(CGPoint::new(x, y), frame),
                "({x}, {y}) is {desc}"
            );
        }

        // A window narrower than the band has no interior to drag by.
        let sliver = rect(100, 100, 10, 100);
        assert!(is_in_resize_band(CGPoint::new(105.0, 150.0), sliver));
    }

    /// A resize comes back from the app as a new frame, so a scroll layout has
    /// to widen the column from the reported frame rather than the mouse.
    #[test]
    fn window_resized_widens_the_column_in_a_scroll_layout() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let config = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config);
        let space = SpaceId::new(1);
        let pid = 1;
        let screen = rect(0, 0, 1000, 1000);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));

        let frames = |mgr: &LayoutManager| -> HashMap<WindowId, CGRect> {
            mgr.calculate_layout(space, screen, &config, Instant::now())
                .into_iter()
                .collect()
        };
        let resized = WindowId::new(pid, 1);
        let old_frame = frames(&mgr)[&resized];
        let new_frame = CGRect::new(
            old_frame.origin,
            CGSize::new(old_frame.size.width + 100.0, old_frame.size.height),
        );

        _ = mgr.handle_event(WindowResized {
            wid: resized,
            old_frame,
            new_frame,
            screens: vec![(space, screen)],
        });

        let width = frames(&mgr)[&resized].size.width;
        assert!(
            (width - new_frame.size.width).abs() <= 1.0,
            "column should follow the resized frame, but was {width} \
             instead of {}",
            new_frame.size.width
        );
    }

    #[test]
    fn window_dragged_into_scroll_space_joins_a_column() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        mgr.set_config(&config_with_scroll(true, LayoutKind::Scroll));
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let pid = 1;

        let screen1 = rect(0, 0, 300, 30);
        let screen2 = rect(300, 0, 300, 30);
        _ = mgr.handle_event(SpaceExposed(space1, screen1.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen2.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space1, pid, make_windows(pid, 2)));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space2, pid, vec![]));
        assert_eq!(LayoutKind::Scroll, mgr.active_layout_kind(space2));

        // Drag a window from the scroll space1 into the scroll space2.
        let moved = WindowId::new(pid, 1);
        _ = mgr.handle_event(WindowSpaceChanged {
            wid: moved,
            added: Some(space2),
            removed: Some(space1),
            info: win_info(),
        });

        // In a scroll layout windows live inside column containers, never as a
        // direct child of the root. The old handler called add_window_after,
        // which dropped a bare window node directly under the root.
        let layout2 = mgr.layout(space2);
        let node = mgr.tree.window_node(layout2, moved).expect("window should be in space2");
        assert_ne!(
            Some(mgr.tree.root(layout2)),
            node.parent(mgr.tree.map()),
            "scroll-space window should be nested in a column, not under the root"
        );
    }

    #[test]
    fn focus_next_prev() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;

        let screen = rect(0, 0, 1000, 1000);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(
            space,
            pid,
            vec![
                (WindowId::new(pid, 1), win_info()),
                (WindowId::new(pid, 2), win_info()),
                (WindowId::new(pid, 3), win_info()),
            ],
        ));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // Test FocusNext
        assert_eq!(
            mgr.handle_command(Some(space), None, &[space], FocusNext).focus_window,
            Some(WindowId::new(pid, 2))
        );
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));

        assert_eq!(
            mgr.handle_command(Some(space), None, &[space], FocusNext).focus_window,
            Some(WindowId::new(pid, 3))
        );
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 3), false));

        assert_eq!(
            mgr.handle_command(Some(space), None, &[space], FocusNext).focus_window,
            Some(WindowId::new(pid, 1))
        ); // wraparound
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // Test FocusPrev
        assert_eq!(
            mgr.handle_command(Some(space), None, &[space], FocusPrev).focus_window,
            Some(WindowId::new(pid, 3))
        ); // wraparound
    }

    #[test]
    fn resize_without_a_direction_grows_and_shrinks_either_window() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        let grow = Resize { direction: None, percent: 10.0 };
        let shrink = Resize {
            direction: None,
            percent: -10.0,
        };

        _ = mgr.handle_command(Some(space), None, &[space], grow.clone());
        mgr.scene(space, screen).assert("a1").wider_than("a2", 20.0);

        _ = mgr.handle_command(Some(space), None, &[space], shrink.clone());
        mgr.scene(space, screen).assert("a1").same_size_as("a2");

        // The last window has no neighbour on its far side. Growing it has to
        // take from the window before it rather than doing nothing.
        _ = mgr.handle_command(Some(space), None, &[space], MoveFocus(Direction::Right));
        _ = mgr.handle_command(Some(space), None, &[space], grow);
        mgr.scene(space, screen).assert("a2").wider_than("a1", 20.0);

        _ = mgr.handle_command(Some(space), None, &[space], shrink);
        mgr.scene(space, screen).assert("a1").same_size_as("a2");
    }

    #[test]
    fn resize_without_a_direction_takes_from_the_next_window() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);

        let screen = rect(0, 0, 900, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));

        // The middle window has a neighbour on both sides. It takes from the
        // one after it, leaving the window before it where it is.
        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            Resize { direction: None, percent: 10.0 },
        );
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 300, 100)),
                (WindowId::new(pid, 2), rect(300, 0, 390, 100)),
                (WindowId::new(pid, 3), rect(690, 0, 210, 100)),
            ],
            mgr.layout_sorted(space, screen),
        );
    }

    #[test]
    fn resize_without_a_direction_follows_the_container_axis() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 1);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        // Stack the windows vertically, so growing means taller, not wider.
        _ = mgr.handle_command(Some(space), None, &[space], Split(Orientation::Vertical));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 2), win_info()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            Resize { direction: None, percent: 10.0 },
        );
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 60)),
                (WindowId::new(pid, 2), rect(0, 60, 100, 40)),
            ],
            mgr.layout_sorted(space, screen),
        );
    }

    #[test]
    fn move_node_on_a_container_focuses_its_selected_window() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 3);

        let screen = rect(0, 0, 300, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));

        //   +-----+-----+-----+
        //   |     |  2  |     |
        //   |  1  +-----+  3  |
        //   |     |  4  |     |
        //   +-----+-----+-----+
        _ = mgr.handle_command(Some(space), None, &[space], Split(Orientation::Vertical));
        _ = mgr.handle_event(WindowAdded(space, WindowId::new(pid, 4), win_info()));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        _ = mgr.handle_command(Some(space), None, &[space], Ascend);

        //   +-----+-----+-----+
        //   |  2  |     |     |
        //   +-----+  1  |  3  |
        //   |  4  |     |     |
        //   +-----+-----+-----+
        let response = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Left));
        assert_eq!(response.focus_window, Some(WindowId::new(pid, 2)));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(100, 0, 100, 100)),
                (WindowId::new(pid, 2), rect(0, 0, 100, 50)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 100)),
                (WindowId::new(pid, 4), rect(0, 50, 100, 50)),
            ],
            mgr.layout_sorted(space, screen),
        );

        // The requested focus of the window the container leads to keeps the
        // container selected, so the next move takes the whole container.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), true));
        let response = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Right));
        assert_eq!(response.focus_window, Some(WindowId::new(pid, 2)));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 100)),
                (WindowId::new(pid, 2), rect(100, 0, 100, 50)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 100)),
                (WindowId::new(pid, 4), rect(100, 50, 100, 50)),
            ],
            mgr.layout_sorted(space, screen),
        );

        // Any other focus of that window selects the window itself.
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 2), false));
        let response = mgr.handle_command(Some(space), None, &[space], MoveNode(Direction::Down));
        assert_eq!(response.focus_window, Some(WindowId::new(pid, 2)));
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 100, 100)),
                (WindowId::new(pid, 2), rect(100, 50, 100, 50)),
                (WindowId::new(pid, 3), rect(200, 0, 100, 100)),
                (WindowId::new(pid, 4), rect(100, 0, 100, 50)),
            ],
            mgr.layout_sorted(space, screen),
        );
    }

    #[test]
    fn it_resizes_windows_with_resize_command() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 50, 100)),
                (WindowId::new(pid, 2), rect(50, 0, 50, 100)),
            ],
            mgr.layout_sorted(space, screen),
        );

        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            Resize {
                direction: Some(Direction::Right),
                percent: 10.0,
            },
        );
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 60, 100)),
                (WindowId::new(pid, 2), rect(60, 0, 40, 100)),
            ],
            mgr.layout_sorted(space, screen),
        );

        _ = mgr.handle_command(Some(space), None, &[space], MoveFocus(Direction::Right));
        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            Resize {
                direction: Some(Direction::Left),
                percent: 10.0,
            },
        );
        assert_eq!(
            vec![
                (WindowId::new(pid, 1), rect(0, 0, 50, 100)),
                (WindowId::new(pid, 2), rect(50, 0, 50, 100)),
            ],
            mgr.layout_sorted(space, screen),
        );
    }

    #[test]
    fn it_arranges_windows_vertically_on_a_portrait_screen() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 300);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));

        mgr.scene(space, screen).assert("a1").above("a2").same_size_as("a2");
    }

    #[test]
    fn it_arranges_windows_horizontally_on_a_landscape_screen() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 300, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));

        mgr.scene(space, screen).assert("a1").left_of("a2").same_size_as("a2");
    }

    #[test]
    fn it_flips_the_container_with_toggle_orientation() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        mgr.scene(space, screen).assert("a1").left_of("a2").same_size_as("a2");

        // Side by side becomes stacked top to bottom.
        _ = mgr.handle_command(Some(space), None, &[space], ToggleOrientation);
        mgr.scene(space, screen).assert("a1").above("a2").same_size_as("a2");

        // Toggling again returns to the original layout.
        _ = mgr.handle_command(Some(space), None, &[space], ToggleOrientation);
        mgr.scene(space, screen).assert("a1").left_of("a2").same_size_as("a2");
    }

    #[test]
    fn toggle_orientation_keeps_a_group_a_group() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        _ = mgr.handle_command(Some(space), None, &[space], Group(Orientation::Horizontal));
        _ = mgr.handle_command(Some(space), None, &[space], ToggleOrientation);

        let layout = mgr.layout(space);
        let parent = mgr.tree.selection(layout).parent(mgr.tree.map()).unwrap();
        assert_eq!(ContainerKind::Stacked, mgr.tree.container_kind(parent));
    }

    #[test]
    fn it_evens_out_window_sizes_with_balance() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let pid = 1;
        let windows = make_windows(pid, 2);

        let screen = rect(0, 0, 100, 100);
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, windows));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));

        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            Resize {
                direction: Some(Direction::Right),
                percent: 20.0,
            },
        );
        mgr.scene(space, screen).assert("a1").wider_than("a2", 40.0);

        _ = mgr.handle_command(Some(space), None, &[space], Balance);
        mgr.scene(space, screen).assert("a1").left_of("a2").same_size_as("a2");
    }

    #[test]
    fn space_exposed_forces_tree_when_scroll_gate_disabled() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let config = config_with_scroll(false, LayoutKind::Scroll);
        mgr.set_config(&config);

        let space = SpaceId::new(1);
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 300, 200).size));

        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
    }

    #[test]
    fn change_layout_kind_noops_when_scroll_gate_disabled() {
        use LayoutCommand::*;
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config);

        let space = SpaceId::new(1);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 400, 200).size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 2)));
        _ = mgr.handle_command(Some(space), None, &[space], ChangeLayoutKind);

        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
    }

    #[test]
    fn active_scroll_layout_converts_to_tree_when_gate_disabled() {
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config_on = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config_on);

        let space = SpaceId::new(1);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 500, 300).size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);

        let config_off = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config_off);

        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
    }

    #[test]
    fn next_layout_skips_scroll_when_gate_disabled() {
        use LayoutCommand::*;
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config_on = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config_on);

        let space = SpaceId::new(1);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, rect(0, 0, 500, 300).size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);

        _ = mgr.handle_command(Some(space), None, &[space], ChangeLayoutKind);
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);

        let config_off = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config_off);
        _ = mgr.handle_command(Some(space), None, &[space], NextLayout);

        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
    }

    #[test]
    fn scroll_wheel_is_ignored_when_scroll_gate_disabled() {
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config_on = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config_on);

        let space = SpaceId::new(1);
        let screen = rect(0, 0, 900, 600);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        _ = mgr.handle_event(WindowFocused(vec![space], WindowId::new(pid, 1), false));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);

        let config_off = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config_off);
        let response =
            mgr.handle_scroll_wheel(space, -1.0, &screen, &config_off.settings.experimental.scroll);
        assert!(response.raise_windows.is_empty());
        assert!(response.focus_window.is_none());
    }

    #[test]
    fn scroll_only_commands_noop_when_gate_disabled() {
        use LayoutCommand::*;
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let config_on = config_with_scroll(true, LayoutKind::Scroll);
        mgr.set_config(&config_on);

        let space = SpaceId::new(1);
        let screen = rect(0, 0, 1000, 600);
        let pid = 1;
        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, pid, make_windows(pid, 3)));
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Scroll);

        let config_off = config_with_scroll(false, LayoutKind::Tree);
        mgr.set_config(&config_off);
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);

        let before = mgr.layout_sorted(space, screen);
        _ = mgr.handle_command(Some(space), None, &[space], CycleColumnWidth);
        _ = mgr.handle_command(Some(space), None, &[space], ToggleColumnTabbed);
        assert_eq!(mgr.active_layout_kind(space), LayoutKind::Tree);
        assert_eq!(mgr.layout_sorted(space, screen), before);
    }

    #[test]
    fn event_response_coalesce_downgrades_extra_focus_to_raise() {
        let response = EventResponse {
            frame_overrides: vec![],
            raise_windows: vec![WindowId::new(1, 1)],
            focus_window: Some(WindowId::new(1, 2)),
        }
        .coalesce(EventResponse {
            frame_overrides: vec![],
            raise_windows: vec![WindowId::new(1, 3)],
            focus_window: Some(WindowId::new(1, 4)),
        });

        assert_eq!(
            response.raise_windows,
            vec![
                WindowId::new(1, 1),
                WindowId::new(1, 3),
                WindowId::new(1, 4)
            ]
        );
        assert_eq!(response.focus_window, Some(WindowId::new(1, 2)));
    }
    #[test]
    fn toggle_focus_floating_clears_stale_floating_state_on_close() {
        use LayoutCommand::*;
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let screen = rect(0, 0, 120, 120);
        let a = WindowId::new(1, 1);
        let b = WindowId::new(2, 1);
        let c = WindowId::new(3, 1);
        let tiled = WindowId::new(4, 1);

        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, 1)));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 2, make_windows(2, 1)));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 3, make_windows(3, 1)));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 4, make_windows(4, 1)));

        for wid in [b, c, a] {
            _ = mgr.handle_event(WindowFocused(vec![space], wid, false));
            _ = mgr.handle_command(
                Some(space),
                None,
                &[],
                ToggleWindowFloating(Default::default()),
            );
        }
        assert_eq!(mgr.last_floating_focus, Some(a));
        assert_eq!(mgr.floating_windows_in_space(space), BTreeSet::from([a, b, c]));

        // Closing the last focused floating window clears it from active and
        // last_floating_focus, so toggling to floating picks a remaining one.
        _ = mgr.handle_event(WindowRemoved(a));
        assert_eq!(mgr.focused_window, None);
        assert_eq!(mgr.last_floating_focus, None);
        assert_eq!(mgr.floating_windows_in_space(space), BTreeSet::from([b, c]));

        // Focus b, then close app 2 via AppClosed.
        _ = mgr.handle_event(WindowFocused(vec![space], b, false));
        assert_eq!(mgr.last_floating_focus, Some(b));
        _ = mgr.handle_event(AppClosed(2));
        assert_eq!(mgr.focused_window, None);
        assert_eq!(mgr.last_floating_focus, None);
        assert_eq!(mgr.floating_windows_in_space(space), BTreeSet::from([c]));

        // Toggling from tiled to floating now focuses c directly.
        _ = mgr.handle_event(WindowFocused(vec![space], tiled, false));
        let response = mgr.handle_command(Some(space), None, &[space], ToggleFocusFloating);
        assert!(response.raise_windows.is_empty());
        assert_eq!(response.focus_window, Some(c));

        // Focus c, then drop app 3 via AppsRunningUpdated.
        _ = mgr.handle_event(WindowFocused(vec![space], c, false));
        _ = mgr.handle_event(AppsRunningUpdated(HashSet::from_iter([4])));
        assert_eq!(mgr.focused_window, None);
        assert_eq!(mgr.last_floating_focus, None);
        assert!(mgr.floating_windows_in_space(space).is_empty());
        assert!(!mgr.floating_windows.contains(&c));
    }

    #[test]
    fn toggle_focus_floating_ignores_last_floating_focus_on_other_space() {
        use LayoutCommand::*;
        use LayoutEvent::*;

        let mut mgr = LayoutManager::new_for_test();
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);
        let screen = rect(0, 0, 120, 120);
        let f1 = WindowId::new(1, 1);
        let t2 = WindowId::new(2, 1);
        let f2 = WindowId::new(2, 2);

        _ = mgr.handle_event(SpaceExposed(space1, screen.size));
        _ = mgr.handle_event(SpaceExposed(space2, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space1, 1, make_windows(1, 1)));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space2, 2, make_windows(2, 2)));

        // Float f1 on space1 so last_floating_focus points to f1.
        _ = mgr.handle_event(WindowFocused(vec![space1], f1, false));
        _ = mgr.handle_command(Some(space1), None, &[], ToggleWindowFloating(Default::default()));
        assert_eq!(mgr.last_floating_focus, Some(f1));

        // On space2 with no floating windows, ToggleFocusFloating is a no-op.
        _ = mgr.handle_event(WindowFocused(vec![space2], t2, false));
        let response = mgr.handle_command(Some(space2), None, &[space2], ToggleFocusFloating);
        assert!(response.raise_windows.is_empty());
        assert_eq!(response.focus_window, None);

        // Float f2 on space2, then re-focus f1 on space1 so last_floating_focus
        // is again on space1.
        _ = mgr.handle_event(WindowFocused(vec![space2], f2, false));
        _ = mgr.handle_command(Some(space2), None, &[], ToggleWindowFloating(Default::default()));
        _ = mgr.handle_event(WindowFocused(vec![space1], f1, false));
        _ = mgr.handle_event(WindowFocused(vec![space2], t2, false));

        // On space2, ToggleFocusFloating must focus f2 rather than f1.
        let response = mgr.handle_command(Some(space2), None, &[space2], ToggleFocusFloating);
        assert!(response.raise_windows.is_empty());
        assert_eq!(response.focus_window, Some(f2));
    }

    #[test]
    fn minimize_and_restore_preserves_resized_tree_proportion() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let screen = rect(0, 0, 1000, 1000);
        let w1 = WindowId::new(1, 1);
        let w2 = WindowId::new(1, 2);

        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, 2)));
        _ = mgr.handle_event(WindowFocused(vec![space], w1, false));
        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            Resize {
                direction: Some(Direction::Right),
                percent: -20.0,
            },
        );
        let before = mgr.layout_sorted(space, screen);
        assert_eq!(
            before,
            vec![(w1, rect(0, 0, 300, 1000)), (w2, rect(300, 0, 700, 1000))]
        );

        _ = mgr.handle_event(WindowMinimized(w1));
        assert_eq!(
            mgr.layout_sorted(space, screen),
            vec![(w2, rect(0, 0, 1000, 1000))]
        );

        _ = mgr.handle_event(WindowRestored(space, w1, win_info()));
        assert_eq!(mgr.layout_sorted(space, screen), before);
        assert!(!mgr.minimized_windows.contains_key(&w1));
    }

    #[test]
    fn restoring_sole_minimized_window_after_new_window_does_not_crush_sibling() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let screen = rect(0, 0, 1000, 1000);
        let w1 = WindowId::new(1, 1);
        let w2 = WindowId::new(1, 2);

        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowAdded(space, w1, win_info()));
        _ = mgr.handle_event(WindowMinimized(w1));
        _ = mgr.handle_event(WindowAdded(space, w2, win_info()));
        _ = mgr.handle_event(WindowRestored(space, w1, win_info()));

        assert_eq!(
            mgr.layout_sorted(space, screen),
            vec![(w1, rect(500, 0, 500, 1000)), (w2, rect(0, 0, 500, 1000))]
        );
    }

    #[test]
    fn minimize_and_restore_preserves_scroll_column_width() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        mgr.set_config(&config_with_scroll(true, LayoutKind::Scroll));
        let space = SpaceId::new(1);
        let screen = rect(0, 0, 1000, 600);
        let w1 = WindowId::new(1, 1);

        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, 2)));
        _ = mgr.handle_event(WindowFocused(vec![space], w1, false));
        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            Resize {
                direction: Some(Direction::Right),
                percent: 20.0,
            },
        );
        let layout = mgr.layout(space);
        let before_weight = mgr
            .tree
            .weight(mgr.tree.column_of(layout, mgr.tree.window_node(layout, w1).unwrap()).unwrap());

        _ = mgr.handle_event(WindowMinimized(w1));
        _ = mgr.handle_event(WindowRestored(space, w1, win_info()));

        let after_weight = mgr
            .tree
            .weight(mgr.tree.column_of(layout, mgr.tree.window_node(layout, w1).unwrap()).unwrap());
        assert!((after_weight - before_weight).abs() < 1e-6);
        let ordered: Vec<_> = mgr.tree.columns(layout);
        assert_eq!(ordered.len(), 2);
        assert_eq!(
            mgr.tree.window_node(layout, w1).and_then(|n| mgr.tree.column_of(layout, n)),
            Some(ordered[0])
        );
    }

    #[test]
    fn windows_on_screen_updated_restores_minimized_window_with_saved_size() {
        use LayoutCommand::*;
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let screen = rect(0, 0, 1000, 1000);
        let w1 = WindowId::new(1, 1);

        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, 2)));
        _ = mgr.handle_event(WindowFocused(vec![space], w1, false));
        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            Resize {
                direction: Some(Direction::Right),
                percent: -20.0,
            },
        );
        let before = mgr.layout_sorted(space, screen);

        _ = mgr.handle_event(WindowMinimized(w1));
        // SpaceChanged arriving before WindowRestored delivers both windows.
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, 2)));
        assert_eq!(mgr.layout_sorted(space, screen), before);
        assert!(!mgr.minimized_windows.contains_key(&w1));
    }

    #[test]
    fn floating_window_stays_floating_and_closing_minimized_cleans_up() {
        use LayoutEvent::*;
        let mut mgr = LayoutManager::new_for_test();
        let space = SpaceId::new(1);
        let screen = rect(0, 0, 1000, 1000);
        let w1 = WindowId::new(1, 1);
        let f1 = WindowId::new(1, 2);

        _ = mgr.handle_event(SpaceExposed(space, screen.size));
        _ = mgr.handle_event(WindowsOnScreenUpdated(space, 1, make_windows(1, 2)));
        _ = mgr.handle_event(WindowFocused(vec![space], f1, false));
        _ = mgr.handle_command(
            Some(space),
            None,
            &[space],
            LayoutCommand::ToggleWindowFloating(Default::default()),
        );
        assert!(mgr.floating_windows.contains(&f1));

        _ = mgr.handle_event(WindowMinimized(f1));
        assert!(mgr.floating_windows.contains(&f1));
        assert_eq!(mgr.active_floating_windows.in_space(space).count(), 0);
        _ = mgr.handle_event(WindowRestored(space, f1, win_info()));
        assert!(mgr.floating_windows.contains(&f1));
        assert_eq!(
            mgr.active_floating_windows.in_space(space).collect::<Vec<_>>(),
            vec![f1]
        );

        _ = mgr.handle_event(WindowMinimized(w1));
        assert!(mgr.minimized_windows.contains_key(&w1));
        _ = mgr.handle_event(WindowRemoved(w1));
        assert!(!mgr.minimized_windows.contains_key(&w1));
    }
}
