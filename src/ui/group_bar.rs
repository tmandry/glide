// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Group indicator UI component for displaying window group information.
//!
//! This module provides a segmented bar for visualizing groups:
//! - Horizontal groups (tabbed): horizontal bar at top
//! - Vertical groups (stacked): vertical bar on the side
//! - Each segment represents one child in the group
//! - Selected segment is highlighted
//! - Segments can be labeled with their window's title and icon; on a vertical
//!   bar the title is rotated to read from top to bottom

use std::cell::RefCell;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{AnyThread, DeclaredClass, MainThreadOnly, msg_send};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSColor, NSEvent, NSFont, NSGlassEffectView, NSImage,
    NSLayoutConstraint, NSLayoutPriorityDefaultHigh, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindowOrderingMode,
};
use objc2_core_foundation::{CFType, CGAffineTransform, CGPoint, CGRect, CGSize};
use objc2_foundation::{MainThreadMarker, NSString};
use objc2_quartz_core::{
    CALayer, CATextLayer, CATransaction, kCAAlignmentCenter, kCAGravityResizeAspect,
    kCATruncationEnd,
};
use redact::Secret;

use crate::config::{Color, GroupBarStyle, GroupBars, GroupBarsExperimental};
use crate::sys::geometry::CGRectExt;
use crate::sys::window_server::WindowId;

pub trait ColorExt {
    fn to_nscolor(&self) -> Retained<NSColor>;
}

impl ColorExt for Color {
    fn to_nscolor(&self) -> Retained<NSColor> {
        let c = |v: u8| f64::from(v) / 255.0;
        NSColor::colorWithRed_green_blue_alpha(c(self.r), c(self.g), c(self.b), c(self.a))
    }
}

/// Group orientation for bar placement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GroupKind {
    /// Tabbed group – bar at top.
    Horizontal,
    /// Stacked group – bar on the side.
    Vertical,
}

/// High-level data about a group for display.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupDisplayData {
    pub group_kind: GroupKind,
    pub selected_index: usize,
    pub frame: CGRect,
    pub is_selected: bool,
    /// Tabs in display order.
    pub tabs: Vec<TabData>,
}

/// Data for a single tab in a group bar.
#[derive(Debug, Clone)]
pub struct TabData {
    pub id: WindowId,
    pub title: Secret<String>,
    pub icon: Option<Retained<NSImage>>,
}

impl TabData {
    pub fn new(id: WindowId) -> Self {
        Self {
            id,
            title: Secret::default(),
            icon: None,
        }
    }
}

impl PartialEq for TabData {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.title.expose_secret() == other.title.expose_secret()
            && self.icon == other.icon
    }
}

pub type SegmentClickCallback = Rc<dyn Fn(usize)>;
/// Called with the old and new index of a tab dragged to a new position.
pub type TabMoveCallback = Rc<dyn Fn(usize, usize)>;

/// How far the mouse must move before a press on a tab becomes a drag.
const DRAG_THRESHOLD: f64 = 8.0;

/// Z-position for the dragged tab's selection highlight, above resting tabs.
const DRAGGED_SELECTED_Z: f64 = 1.0;
/// Z-position for the dragged tab's icon and title, above its highlight.
const DRAGGED_LABEL_Z: f64 = 2.0;

/// State for a tab press, drag, or pending drop.
///
/// This view is a pure UI component that does not own the tab order. Dropping a
/// tab notifies the owner via `move_callback` and optimistically holds the tab
/// in its target slot (`dropped = true`) so it does not flash back to its old
/// position while the owner applies the reorder asynchronously. When `update`
/// receives a `GroupDisplayData` with a different tab list, the pending drop is
/// cleared and the new order is applied in place without animating.
struct TabDrag {
    index: usize,
    /// Where along the bar the press began.
    start: f64,
    /// How far the tab has been dragged, once past the threshold.
    offset: Option<f64>,
    /// Target index where the dragged tab will land.
    target: usize,
    /// Whether the tab has been dropped and is holding the optimistic order.
    dropped: bool,
}

/// Compute the displacement of `index` while dragging `from` toward `to` by
/// `offset`, shifting any passed tabs by `step`.
fn drag_displacement(index: usize, from: usize, to: usize, offset: f64, step: f64) -> f64 {
    if index == from {
        offset
    } else if from < index && index <= to {
        -step
    } else if to <= index && index < from {
        step
    } else {
        0.0
    }
}

/// Signed distance between adjacent tabs along the bar axis.
fn tab_step(group_data: &GroupDisplayData, bounds: CGRect) -> f64 {
    let count = group_data.tabs.len().max(1) as f64;
    match group_data.group_kind {
        GroupKind::Horizontal => bounds.size.width / count,
        // Tab 0 is at the top; AppKit y increases upward.
        GroupKind::Vertical => -bounds.size.height / count,
    }
}

const LABEL_PADDING: f64 = 8.0;
const LABEL_SPACING: f64 = 5.0;

/// Sizes of the label elements for a bar of the given bounds.
struct LabelMetrics {
    font_size: f64,
    /// Side of the square icon and close button.
    side: f64,
    line_height: f64,
}

impl LabelMetrics {
    fn new(group_kind: GroupKind, bounds: CGRect) -> Self {
        let thickness = match group_kind {
            GroupKind::Horizontal => bounds.size.height,
            GroupKind::Vertical => bounds.size.width,
        };
        let font_size = (thickness * 0.5).clamp(8.0, 14.0);
        Self {
            font_size,
            side: (font_size + 3.0).min(thickness),
            line_height: (font_size * 1.3).min(thickness),
        }
    }
}

/// Placement of a tab's icon, title, and close button within its segment.
///
/// The icon leads the title and the close button follows it, running left to
/// right on a horizontal bar and top to bottom on a vertical one.
struct LabelLayout {
    /// Icon frame, or `None` if the segment is too short to fit it.
    icon: Option<CGRect>,
    /// Close button frame, or `None` if the segment cannot fit both the icon
    /// and the close button.
    close_button: Option<CGRect>,
    /// Available length for the title along the bar axis.
    title_length: f64,
}

impl LabelLayout {
    fn new(group_kind: GroupKind, segment: CGRect, side: f64) -> Self {
        let square = |x, y| CGRect::new(CGPoint::new(x, y), CGSize::new(side, side));
        // Reserving the same room at both ends keeps the title centered in the
        // segment.
        let reserved = LABEL_PADDING + side + LABEL_SPACING;
        let length = match group_kind {
            GroupKind::Horizontal => segment.size.width,
            GroupKind::Vertical => segment.size.height,
        };
        let fits_icon = length >= 2.0 * LABEL_PADDING + side;
        let fits_close_button = length >= 2.0 * (LABEL_PADDING + side) + LABEL_SPACING;
        let (icon, close_button) = match group_kind {
            GroupKind::Horizontal => {
                let y = segment.mid().y - side / 2.0;
                (
                    square(segment.origin.x + LABEL_PADDING, y),
                    square(segment.max().x - LABEL_PADDING - side, y),
                )
            }
            GroupKind::Vertical => {
                let x = segment.mid().x - side / 2.0;
                (
                    square(x, segment.max().y - LABEL_PADDING - side),
                    square(x, segment.origin.y + LABEL_PADDING),
                )
            }
        };
        Self {
            icon: fits_icon.then_some(icon),
            close_button: fits_close_button.then_some(close_button),
            title_length: (length - 2.0 * reserved).max(0.0),
        }
    }
}

/// Translate `frame` by `offset` along the bar axis.
fn offset_along(mut frame: CGRect, group_kind: GroupKind, offset: f64) -> CGRect {
    match group_kind {
        GroupKind::Horizontal => frame.origin.x += offset,
        GroupKind::Vertical => frame.origin.y += offset,
    }
    frame
}

fn set_font(layer: &CATextLayer, font: &NSFont) {
    // SAFETY: NSFont is toll-free bridged with CTFont, which this property
    // accepts.
    unsafe { layer.setFont(Some(&*(font as *const NSFont as *const CFType))) };
}

/// Inner state for `ClickableIndicatorView`.
pub struct IndicatorState {
    config: GroupBars,
    experimental: GroupBarsExperimental,
    backdrop: Option<GlassBackdrop>,
    group_data: Option<GroupDisplayData>,
    background_layer: Option<Retained<CALayer>>,
    separator_layers: Vec<Retained<CALayer>>,
    selected_layer: Option<Retained<CALayer>>,
    label_layers: Vec<LabelLayers>,
    close_button: Option<CloseButton>,
    hover_layer: Option<Retained<CALayer>>,
    /// The segment under the mouse.
    hovered_index: Option<usize>,
    drag: Option<TabDrag>,
    click_callback: Option<SegmentClickCallback>,
    close_callback: Option<SegmentClickCallback>,
    move_callback: Option<TabMoveCallback>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateKind {
    Unchanged,
    Animate,
    Snap,
}

impl IndicatorState {
    fn new(config: &GroupBars, experimental: &GroupBarsExperimental) -> Self {
        Self {
            config: config.clone(),
            experimental: experimental.clone(),
            backdrop: None,
            group_data: None,
            background_layer: None,
            separator_layers: Vec::new(),
            selected_layer: None,
            label_layers: Vec::new(),
            close_button: None,
            hover_layer: None,
            hovered_index: None,
            drag: None,
            click_callback: None,
            close_callback: None,
            move_callback: None,
        }
    }

    /// Replace `group_data`, cancelling any drag when the tab list changes.
    ///
    /// Return `UpdateKind::Snap` when a pending drop's reorder arrives so the
    /// bar transitions in place without animating back first.
    fn set_group_data(&mut self, group_data: GroupDisplayData) -> UpdateKind {
        let tabs_changed = self.group_data.as_ref().is_some_and(|old| {
            old.tabs.len() != group_data.tabs.len()
                || old.tabs.iter().zip(&group_data.tabs).any(|(a, b)| a.id != b.id)
        });
        let snap = tabs_changed && self.drag.take().is_some_and(|drag| drag.dropped);
        if !snap && self.group_data.as_ref() == Some(&group_data) {
            return UpdateKind::Unchanged;
        }
        self.group_data = Some(group_data);
        if snap {
            UpdateKind::Snap
        } else {
            UpdateKind::Animate
        }
    }

    /// Drag displacement for the tab at `index`.
    fn drag_offset(&self, index: usize, bounds: CGRect) -> f64 {
        match (&self.drag, &self.group_data) {
            (
                Some(TabDrag {
                    index: from,
                    offset: Some(offset),
                    target,
                    ..
                }),
                Some(group_data),
            ) => drag_displacement(index, *from, *target, *offset, tab_step(group_data, bounds)),
            _ => 0.0,
        }
    }

    fn is_dragged(&self, index: usize) -> bool {
        self.is_dragging() && self.drag.as_ref().is_some_and(|drag| drag.index == index)
    }

    fn is_dragging(&self) -> bool {
        self.drag.as_ref().is_some_and(|drag| drag.offset.is_some())
    }
}

/// A square with an ✕ drawn from two crossed strokes.
struct CloseButton {
    square: Retained<CALayer>,
    strokes: [Retained<CALayer>; 2],
}

impl CloseButton {
    fn new(parent_layer: &CALayer) -> Self {
        let square = CALayer::layer();
        let strokes = [CALayer::layer(), CALayer::layer()];
        for (stroke, angle) in strokes.iter().zip([1.0, -1.0f64]) {
            let (sin, cos) = (angle * std::f64::consts::FRAC_PI_4).sin_cos();
            stroke.setAffineTransform(CGAffineTransform {
                a: cos,
                b: sin,
                c: -sin,
                d: cos,
                tx: 0.0,
                ty: 0.0,
            });
            square.addSublayer(stroke);
        }
        parent_layer.addSublayer(&square);
        Self { square, strokes }
    }

    fn update(&self, frame: CGRect, config: &GroupBarsExperimental) {
        let side = frame.size.width;
        self.square.setFrame(frame);
        self.square.setCornerRadius(side * 0.25);
        self.square
            .setBackgroundColor(Some(&config.close_background_color.to_nscolor().CGColor()));
        let stroke_color = config.close_color;
        const STROKE_WIDTH: f64 = 1.5;
        for stroke in &self.strokes {
            stroke.setBounds(CGRect::new(CGPoint::ZERO, CGSize::new(side * 0.5, STROKE_WIDTH)));
            stroke.setPosition(CGPoint::new(side / 2.0, side / 2.0));
            stroke.setCornerRadius(STROKE_WIDTH / 2.0);
            stroke.setBackgroundColor(Some(&stroke_color.to_nscolor().CGColor()));
        }
        self.square.setHidden(false);
    }
}

struct LabelLayers {
    icon: Retained<CALayer>,
    title: Retained<CATextLayer>,
}

impl LabelLayers {
    fn new(parent_layer: &CALayer) -> Self {
        let icon = CALayer::layer();
        // SAFETY: The gravity constant is a valid value for this property.
        icon.setContentsGravity(unsafe { kCAGravityResizeAspect });
        let title = CATextLayer::layer();
        title.setTruncationMode(unsafe { kCATruncationEnd });
        title.setAlignmentMode(unsafe { kCAAlignmentCenter });
        parent_layer.addSublayer(&icon);
        parent_layer.addSublayer(&title);
        Self { icon, title }
    }

    fn remove(&self) {
        self.icon.removeFromSuperlayer();
        self.title.removeFromSuperlayer();
    }
}

objc2::define_class!(
    #[unsafe(super(NSView))]
    #[ivars = RefCell<IndicatorState>]
    pub struct ClickableIndicatorView;

    impl ClickableIndicatorView {
        // Take the click that activates the window too, so one click selects a tab.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let location = self.convertPoint_fromView(event.locationInWindow(), None);

            let state = self.ivars().borrow();
            // Ignore clicks while a drop is pending; visual tab order may not
            // match `group_data` yet.
            if state.drag.as_ref().is_some_and(|drag| drag.dropped) {
                return;
            }
            let Some(group_data) = &state.group_data else { return };
            let bounds = self.bounds();
            let Some(segment_index) = Self::segment_at_point_static(
                location,
                group_data,
                &bounds,
            ) else {
                return
            };
            // The button only shows on the hovered tab.
            let on_close_button = state.hovered_index == Some(segment_index)
                && state.experimental.shows_labels()
                && Self::close_button_frame(group_data, bounds, segment_index)
                    .is_some_and(|frame| frame.contains(location));
            let callback = if on_close_button {
                state.close_callback.clone()
            } else {
                state.click_callback.clone()
            };
            let can_drag = !on_close_button;
            let start = match group_data.group_kind {
                GroupKind::Horizontal => location.x,
                GroupKind::Vertical => location.y,
            };

            // Drop the active borrow before invoking the callback.
            drop(state);
            if can_drag {
                self.ivars().borrow_mut().drag = Some(TabDrag {
                    index: segment_index,
                    start,
                    offset: None,
                    target: segment_index,
                    dropped: false,
                });
            }
            if let Some(callback) = callback {
                callback(segment_index);
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let location = self.convertPoint_fromView(event.locationInWindow(), None);
            let bounds = self.bounds();
            let retargeted = {
                let mut state = self.ivars().borrow_mut();
                let state = &mut *state;
                let (Some(drag), Some(group_data)) = (&mut state.drag, &state.group_data) else {
                    return;
                };
                if drag.dropped {
                    return;
                }
                let along = match group_data.group_kind {
                    GroupKind::Horizontal => location.x,
                    GroupKind::Vertical => location.y,
                };
                let offset = along - drag.start;
                if drag.offset.is_none() && offset.abs() < DRAG_THRESHOLD {
                    return;
                }
                drag.offset = Some(offset);
                let target = Self::segment_along(location, group_data, &bounds);
                std::mem::replace(&mut drag.target, target) != target
            };
            // Enable implicit animations only when the drop target changes so
            // neighboring tabs slide aside, then strip animations from the
            // dragged tab so it tracks the cursor directly.
            CATransaction::begin();
            CATransaction::setDisableActions(!retargeted);
            self.update_layers();
            if retargeted {
                self.stop_animating_dragged_tab();
            }
            CATransaction::commit();
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let location = self.convertPoint_fromView(event.locationInWindow(), None);
            let bounds = self.bounds();
            let mut state = self.ivars().borrow_mut();
            let state_ref = &mut *state;
            let Some(drag) = &mut state_ref.drag else { return };
            if drag.dropped {
                return;
            }
            let from = drag.index;
            let (Some(_), Some(group_data)) = (drag.offset, &state_ref.group_data) else {
                state_ref.drag = None;
                return;
            };
            let to = Self::segment_along(location, group_data, &bounds);
            let callback = state_ref.move_callback.clone().filter(|_| to != from);
            if callback.is_some() {
                // Hold the dragged tab in its target slot until `update`
                // arrives with the new tab order.
                let slots = to as f64 - from as f64;
                drag.offset = Some(slots * tab_step(group_data, bounds));
                drag.target = to;
                drag.dropped = true;
            } else {
                state_ref.drag = None;
            }
            drop(state);
            if let Some(callback) = callback {
                self.update_layers_without_animating();
                callback(from, to);
            } else {
                self.update_layers();
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let location = self.convertPoint_fromView(event.locationInWindow(), None);
            let hovered_index = {
                let state = self.ivars().borrow();
                state.group_data.as_ref().and_then(|group_data| {
                    Self::segment_at_point_static(location, group_data, &self.bounds())
                })
            };
            self.set_hovered_index(hovered_index);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.set_hovered_index(None);
        }
    }
);

/// `NSView` wrapper for displaying a group bar with `CALayer`.
pub struct GroupIndicatorNSView {
    /// Container holding the optional `GlassBackdrop` and `view` above it.
    root: Retained<NSView>,
    view: Retained<ClickableIndicatorView>,
}

/// The material drawn behind the segments when `style = "glass"`.
enum GlassBackdrop {
    /// Liquid Glass, macOS 26 and later.
    Glass {
        view: Retained<NSGlassEffectView>,
        /// Size constraints above `NSLayoutPriorityDefaultHigh` to override
        /// `NSGlassEffectView`'s internal 10pt compression resistance.
        width: Retained<NSLayoutConstraint>,
        height: Retained<NSLayoutConstraint>,
    },
    /// A behind-window blur, for earlier versions of macOS.
    Blur(Retained<NSVisualEffectView>),
}

impl GlassBackdrop {
    fn new(frame: CGRect, mtm: MainThreadMarker) -> Self {
        if AnyClass::get(c"NSGlassEffectView").is_some() {
            let view = NSGlassEffectView::initWithFrame(NSGlassEffectView::alloc(mtm), frame);
            let width = view.widthAnchor().constraintEqualToConstant(frame.size.width);
            let height = view.heightAnchor().constraintEqualToConstant(frame.size.height);
            let priority = NSLayoutPriorityDefaultHigh + 50.0;
            width.setPriority(priority);
            height.setPriority(priority);
            width.setActive(true);
            height.setActive(true);
            GlassBackdrop::Glass { view, width, height }
        } else {
            let view = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), frame);
            view.setMaterial(NSVisualEffectMaterial::HUDWindow);
            view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            view.setState(NSVisualEffectState::Active);
            view.setWantsLayer(true);
            GlassBackdrop::Blur(view)
        }
    }

    fn view(&self) -> &NSView {
        match self {
            GlassBackdrop::Glass { view, .. } => view,
            GlassBackdrop::Blur(v) => v,
        }
    }

    fn set_size(&self, size: CGSize) {
        if let GlassBackdrop::Glass { width, height, .. } = self {
            width.setConstant(size.width);
            height.setConstant(size.height);
        }
    }

    /// Apply `corner_radius` and `tint` to the backdrop.
    ///
    /// Return whether `background_layer` must paint `tint` itself (`true` for
    /// `Blur`, which has no tint property; `false` for `Glass`).
    #[must_use]
    fn set_appearance(&self, corner_radius: f64, tint: &Color) -> bool {
        match self {
            GlassBackdrop::Glass { view, .. } => {
                view.setCornerRadius(corner_radius);
                view.setTintColor(Some(&tint.to_nscolor()));
                false
            }
            GlassBackdrop::Blur(v) => {
                if let Some(layer) = v.layer() {
                    layer.setCornerRadius(corner_radius);
                    layer.setMasksToBounds(true);
                }
                true
            }
        }
    }
}

fn fill_superview(view: &NSView) {
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
}

/// Configured corner radius, clamped to half the bar's shorter side.
fn corner_radius(config: &GroupBars, bounds: CGRect) -> f64 {
    config
        .corner_radius
        .clamp(0.0, f64::min(bounds.size.width, bounds.size.height) / 2.0)
}

impl ClickableIndicatorView {
    /// Update layers immediately and cancel any in-flight tab animations.
    fn update_layers_without_animating(&self) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.update_layers();
        let state = self.ivars().borrow();
        for layers in &state.label_layers {
            layers.icon.removeAllAnimations();
            layers.title.removeAllAnimations();
        }
        if let Some(layer) = &state.selected_layer {
            layer.removeAllAnimations();
        }
        drop(state);
        CATransaction::commit();
    }

    /// Remove implicit animations from the dragged tab's layers so it tracks
    /// the cursor immediately.
    fn stop_animating_dragged_tab(&self) {
        let state = self.ivars().borrow();
        let Some(drag) = &state.drag else { return };
        if let Some(layers) = state.label_layers.get(drag.index) {
            layers.icon.removeAllAnimations();
            layers.title.removeAllAnimations();
        }
        let is_selected =
            state.group_data.as_ref().is_some_and(|data| data.selected_index == drag.index);
        if is_selected && let Some(layer) = &state.selected_layer {
            layer.removeAllAnimations();
        }
    }

    /// Recompute `hovered_index` from the current mouse position if a tab is
    /// hovered.
    fn refresh_hover(&self) {
        let hovered_index = {
            let state = self.ivars().borrow();
            if state.hovered_index.is_none() {
                return;
            }
            self.window().zip(state.group_data.as_ref()).and_then(|(window, group_data)| {
                let location =
                    self.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
                Self::segment_at_point_static(location, group_data, &self.bounds())
            })
        };
        self.ivars().borrow_mut().hovered_index = hovered_index;
    }

    fn set_hovered_index(&self, hovered_index: Option<usize>) {
        let mut state = self.ivars().borrow_mut();
        if state.hovered_index != hovered_index {
            state.hovered_index = hovered_index;
            drop(state);
            self.update_hover_layers();
        }
    }

    /// Frame of the close button for tab `index`, if it fits.
    fn close_button_frame(
        group_data: &GroupDisplayData,
        bounds: CGRect,
        index: usize,
    ) -> Option<CGRect> {
        let segment = Self::calculate_segment_frame(group_data, bounds, index);
        let side = LabelMetrics::new(group_data.group_kind, bounds).side;
        LabelLayout::new(group_data.group_kind, segment, side).close_button
    }

    /// Highlight the hovered tab of a labeled bar and show its close button.
    fn update_hover_layers(&self) {
        let Some(parent_layer) = self.layer() else { return };
        self.ivars().borrow_mut().update_hover_layers(&parent_layer, self.bounds());
    }

    fn segment_at_point_static(
        point: CGPoint,
        group_data: &GroupDisplayData,
        bounds: &CGRect,
    ) -> Option<usize> {
        if !bounds.contains(point) {
            return None;
        }

        if group_data.tabs.is_empty() {
            return None;
        }

        Some(Self::segment_along(point, group_data, bounds))
    }

    /// Segment index at `point` along the bar, clamping points past either end
    /// to the first or last segment.
    fn segment_along(point: CGPoint, group_data: &GroupDisplayData, bounds: &CGRect) -> usize {
        let pct = match group_data.group_kind {
            GroupKind::Horizontal => (point.x - bounds.min().x) / bounds.size.width,
            // Tab 0 is at the top; AppKit y increases upward.
            GroupKind::Vertical => (bounds.max().y - point.y) / bounds.size.height,
        };
        let count = group_data.tabs.len();
        (pct * count as f64).floor().clamp(0.0, count.saturating_sub(1) as f64) as usize
    }
}

impl GroupIndicatorNSView {
    pub fn new(
        frame: CGRect,
        config: &GroupBars,
        experimental: &GroupBarsExperimental,
        mtm: MainThreadMarker,
    ) -> Self {
        let state = IndicatorState::new(config, experimental);
        let view = ClickableIndicatorView::alloc(mtm).set_ivars(RefCell::new(state));
        // The view fills `root`, which takes `frame`.
        let bounds = CGRect::new(CGPoint::ZERO, frame.size);
        let view: Retained<_> = unsafe { msg_send![super(view), initWithFrame: bounds] };

        view.setWantsLayer(true);
        let parent_layer = view.makeBackingLayer();
        view.setLayer(Some(&parent_layer));

        // SAFETY: The mask must not have a superlayer; we use a brand new layer.
        unsafe { parent_layer.setMask(Some(&CALayer::layer())) };

        // Glide is rarely the active app, so track the mouse regardless.
        let tracking_area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                CGRect::ZERO,
                NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::MouseMoved
                    | NSTrackingAreaOptions::ActiveAlways
                    | NSTrackingAreaOptions::InVisibleRect,
                Some(&view),
                None,
            )
        };
        view.addTrackingArea(&tracking_area);

        let root = NSView::initWithFrame(NSView::alloc(mtm), frame);
        fill_superview(&view);
        root.addSubview(&view);

        view.update_backdrop();
        Self { root, view }
    }

    pub fn view(&self) -> &NSView {
        &self.root
    }

    /// Update the backdrop size constraints before resizing the hosting window.
    pub fn set_size(&self, size: CGSize) {
        if let Some(backdrop) = &self.view.ivars().borrow().backdrop {
            backdrop.set_size(size);
        }
    }

    pub fn update(&mut self, group_data: GroupDisplayData) {
        let update = self.view.ivars().borrow_mut().set_group_data(group_data);
        if matches!(update, UpdateKind::Unchanged) {
            return;
        }

        // The tabs may have shifted under a mouse that hasn't moved.
        self.view.refresh_hover();
        match update {
            UpdateKind::Snap => self.view.update_layers_without_animating(),
            // Changing the selected layer's frame here is implicitly animated by
            // Core Animation.
            UpdateKind::Animate => self.view.update_layers(),
            UpdateKind::Unchanged => unreachable!(),
        }
    }

    pub fn set_config(&mut self, config: &GroupBars, experimental: &GroupBarsExperimental) {
        {
            let mut state = self.view.ivars().borrow_mut();
            state.config = config.clone();
            state.experimental = experimental.clone();
            if !experimental.mouse {
                // No mouseExited or mouseUp arrives once the bar ignores the mouse.
                state.hovered_index = None;
                state.drag = None;
            }
        }
        self.view.update_backdrop();
        self.view.update_layers();
    }

    pub fn clear(&mut self) {
        self.view.ivars().borrow_mut().group_data = None;
        self.view.clear_layers();
    }

    pub fn clear_hover(&mut self) {
        self.view.set_hovered_index(None);
    }

    pub fn set_click_callback(&mut self, callback: SegmentClickCallback) {
        self.view.ivars().borrow_mut().click_callback = Some(callback);
    }

    pub fn set_close_callback(&mut self, callback: SegmentClickCallback) {
        self.view.ivars().borrow_mut().close_callback = Some(callback);
    }

    pub fn set_move_callback(&mut self, callback: TabMoveCallback) {
        self.view.ivars().borrow_mut().move_callback = Some(callback);
    }

    /// Cancel any active or pending tab drag.
    pub fn cancel_drag(&mut self) {
        if self.view.ivars().borrow_mut().drag.take().is_some() {
            self.view.update_layers();
        }
    }

    pub fn group_data(&self) -> Option<GroupDisplayData> {
        self.view.ivars().borrow().group_data.clone()
    }

    /// Handle a click at the given segment index (for demo purposes).
    pub fn click_segment(&mut self, segment_index: usize) {
        if let Some(group_data) = self.group_data() {
            if segment_index < group_data.tabs.len() {
                let mut updated_data = group_data;
                updated_data.selected_index = segment_index;
                self.update(updated_data);
            }
        }
    }
}

impl ClickableIndicatorView {
    /// Add or remove `GlassBackdrop` on `root` to match `experimental.style`.
    fn update_backdrop(&self) {
        // SAFETY: The view's superview is the root view, an ordinary NSView.
        let Some(root) = (unsafe { self.superview() }) else {
            return;
        };
        let mut state = self.ivars().borrow_mut();
        match (state.experimental.style, &state.backdrop) {
            (GroupBarStyle::Glass, None) => {
                let backdrop = GlassBackdrop::new(root.bounds(), MainThreadMarker::from(self));
                fill_superview(backdrop.view());
                root.addSubview_positioned_relativeTo(
                    backdrop.view(),
                    NSWindowOrderingMode::Below,
                    Some(self),
                );
                state.backdrop = Some(backdrop);
            }
            (GroupBarStyle::Solid, Some(backdrop)) => {
                backdrop.view().removeFromSuperview();
                state.backdrop = None;
            }
            _ => {}
        }
    }

    fn clear_layers(&self) {
        self.ivars().borrow_mut().clear_layers(self.layer().as_deref());
    }

    fn update_layers(&self) {
        let Some(parent_layer) = self.layer() else {
            return;
        };
        let scale = self.window().map_or(2.0, |w| w.backingScaleFactor());
        self.ivars().borrow_mut().update_layers(&parent_layer, self.bounds(), scale);
    }

    fn calculate_segment_frame(
        group_data: &GroupDisplayData,
        bounds: CGRect,
        segment_index: usize,
    ) -> CGRect {
        let segment_length = match group_data.group_kind {
            GroupKind::Horizontal => bounds.size.width / group_data.tabs.len() as f64,
            GroupKind::Vertical => bounds.size.height / group_data.tabs.len() as f64,
        };

        let (seg_x, seg_y, seg_width, seg_height) = match group_data.group_kind {
            GroupKind::Horizontal => {
                let seg_start = segment_index as f64 * segment_length;
                (seg_start, 0.0, segment_length, bounds.size.height)
            }
            GroupKind::Vertical => {
                let seg_start = segment_index as f64 * segment_length;
                (
                    0.0,
                    bounds.size.height - seg_start - segment_length,
                    bounds.size.width,
                    segment_length,
                )
            }
        };

        CGRect::new(CGPoint::new(seg_x, seg_y), CGSize::new(seg_width, seg_height))
    }
}

impl IndicatorState {
    fn clear_layers(&mut self, parent_layer: Option<&CALayer>) {
        unsafe {
            if let Some(parent_layer) = parent_layer {
                if let Some(sublayers) = parent_layer.sublayers() {
                    // Convert to vec before iterating to avoid mutation panic.
                    for sublayer in sublayers.to_vec() {
                        sublayer.removeFromSuperlayer();
                    }
                }
            }
        }

        self.background_layer = None;
        self.separator_layers.clear();
        self.selected_layer = None;
        self.label_layers.clear();
        self.close_button = None;
        self.hover_layer = None;
    }

    fn update_layers(&mut self, parent_layer: &CALayer, bounds: CGRect, scale: f64) {
        let Some(group_data) = self.group_data.clone() else {
            self.clear_layers(Some(parent_layer));
            return;
        };

        self.ensure_separator_layers(group_data.tabs.len());
        self.update_background_layer(parent_layer, &group_data, bounds);
        self.update_separator_layers(parent_layer, &group_data, bounds);
        self.update_selected_layer(parent_layer, &group_data, bounds);
        self.update_label_layers(parent_layer, &group_data, bounds, scale);
        self.update_hover_layers(parent_layer, bounds);
    }

    fn update_hover_layers(&mut self, parent_layer: &CALayer, bounds: CGRect) {
        let hovered =
            self.group_data.as_ref().zip(self.hovered_index).filter(|(group_data, index)| {
                self.experimental.shows_labels()
                    && *index < group_data.tabs.len()
                    && !self.is_dragging()
            });
        let close_frame = hovered.and_then(|(group_data, index)| {
            ClickableIndicatorView::close_button_frame(group_data, bounds, index)
        });
        // Jump straight to the hovered tab rather than sliding between tabs.
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        match close_frame {
            Some(frame) => {
                self.close_button
                    .get_or_insert_with(|| CloseButton::new(parent_layer))
                    .update(frame, &self.experimental);
            }
            None => {
                if let Some(button) = &self.close_button {
                    button.square.setHidden(true);
                }
            }
        }
        match hovered {
            Some((group_data, index)) => {
                // The selected tab is already highlighted.
                let highlight = index != group_data.selected_index;
                let hover_layer = self.hover_layer.get_or_insert_with(|| {
                    let layer = CALayer::layer();
                    // Below the labels, above the bar's background.
                    parent_layer.insertSublayer_above(&layer, self.background_layer.as_deref());
                    layer
                });
                hover_layer.setFrame(ClickableIndicatorView::calculate_segment_frame(
                    group_data, bounds, index,
                ));
                let hover_color = self.experimental.hover_color.to_nscolor();
                hover_layer.setBackgroundColor(Some(&hover_color.CGColor()));
                hover_layer.setHidden(!highlight);
            }
            None => {
                if let Some(layer) = &self.hover_layer {
                    layer.setHidden(true);
                }
            }
        }
        CATransaction::commit();
    }

    /// Lay out the icon and title of each tab.
    fn update_label_layers(
        &mut self,
        parent_layer: &CALayer,
        group_data: &GroupDisplayData,
        bounds: CGRect,
        scale: f64,
    ) {
        let show_titles = self.experimental.show_titles;
        let show_icons = self.experimental.show_icons;
        let wanted = if self.experimental.shows_labels() {
            group_data.tabs.len()
        } else {
            0
        };
        while self.label_layers.len() > wanted {
            self.label_layers.pop().unwrap().remove();
        }
        while self.label_layers.len() < wanted {
            self.label_layers.push(LabelLayers::new(parent_layer));
        }

        let group_kind = group_data.group_kind;
        let LabelMetrics { font_size, side, line_height } = LabelMetrics::new(group_kind, bounds);
        let title_transform = match group_kind {
            GroupKind::Horizontal => CGAffineTransform {
                a: 1.0,
                b: 0.0,
                c: 0.0,
                d: 1.0,
                tx: 0.0,
                ty: 0.0,
            },
            // A quarter turn clockwise, so the title reads from the top down.
            GroupKind::Vertical => CGAffineTransform {
                a: 0.0,
                b: -1.0,
                c: 1.0,
                d: 0.0,
                tx: 0.0,
                ty: 0.0,
            },
        };
        let regular = NSFont::systemFontOfSize(font_size);
        let bold = NSFont::boldSystemFontOfSize(font_size);
        let text_color = self.experimental.text_color;
        let inactive_text_color = self.experimental.inactive_text_color;

        for (index, (layers, tab)) in self.label_layers.iter().zip(&group_data.tabs).enumerate() {
            let is_active = index == group_data.selected_index;
            let segment = offset_along(
                ClickableIndicatorView::calculate_segment_frame(group_data, bounds, index),
                group_kind,
                self.drag_offset(index, bounds),
            );
            let z_position = if self.is_dragged(index) {
                DRAGGED_LABEL_Z
            } else {
                0.0
            };
            layers.icon.setZPosition(z_position);
            layers.title.setZPosition(z_position);
            let layout = LabelLayout::new(group_kind, segment, side);

            let icon = tab.icon.as_ref().filter(|_| show_icons).zip(layout.icon);
            layers.icon.setHidden(icon.is_none());
            if let Some((icon, frame)) = icon {
                layers.icon.setFrame(frame);
                // SAFETY: CALayer accepts an NSImage as its contents.
                unsafe { layers.icon.setContents(Some(icon.as_ref() as &AnyObject)) };
                layers.icon.setOpacity(if is_active { 1.0 } else { 0.7 });
            }

            layers.title.setHidden(!show_titles);
            if show_titles {
                layers.title.setBounds(CGRect::new(
                    CGPoint::ZERO,
                    CGSize::new(layout.title_length, line_height),
                ));
                layers.title.setPosition(segment.mid());
                layers.title.setAffineTransform(title_transform);
                let title = NSString::from_str(tab.title.expose_secret());
                // SAFETY: NSString is toll-free bridged with CFString, which
                // this property accepts.
                unsafe { layers.title.setString(Some(&title)) };
                set_font(&layers.title, if is_active { &bold } else { &regular });
                layers.title.setFontSize(font_size);
                let color = if is_active {
                    text_color
                } else {
                    inactive_text_color
                };
                layers.title.setForegroundColor(Some(&color.to_nscolor().CGColor()));
                layers.title.setContentsScale(scale);
            }
        }
    }

    fn ensure_separator_layers(&mut self, total_count: usize) {
        let needed_count = total_count.saturating_sub(1);
        while self.separator_layers.len() > needed_count {
            if let Some(layer) = self.separator_layers.pop() {
                layer.removeFromSuperlayer();
            }
        }
        while self.separator_layers.len() < needed_count {
            self.separator_layers.push(CALayer::layer());
        }
    }

    fn update_background_layer(
        &mut self,
        parent_layer: &CALayer,
        group_data: &GroupDisplayData,
        bounds: CGRect,
    ) {
        let background_layer = self.background_layer.get_or_insert_with(|| {
            let layer = CALayer::layer();
            parent_layer.addSublayer(&layer);
            layer
        });
        background_layer.setFrame(bounds);

        let bg_color = if group_data.is_selected {
            self.config.background_color
        } else {
            self.config.inactive_background_color
        };
        let paint_background = match &self.backdrop {
            Some(backdrop) => {
                backdrop.set_appearance(corner_radius(&self.config, bounds), &bg_color)
            }
            None => true,
        };
        let border_color = self.config.border_color.to_nscolor();
        background_layer.setBackgroundColor(
            paint_background.then(|| bg_color.to_nscolor().CGColor()).as_deref(),
        );
        background_layer.setBorderColor(Some(&border_color.CGColor()));
        background_layer.setBorderWidth(self.config.border_width);

        if let Some(mask) = parent_layer.mask() {
            mask.setFrame(bounds);
            mask.setCornerRadius(corner_radius(&self.config, bounds));
            mask.setBackgroundColor(Some(&NSColor::whiteColor().CGColor()));
        }
    }

    fn update_separator_layers(
        &self,
        parent_layer: &CALayer,
        group_data: &GroupDisplayData,
        bounds: CGRect,
    ) {
        if group_data.tabs.len() <= 1 {
            return;
        }

        let segment_length = match group_data.group_kind {
            GroupKind::Horizontal => bounds.size.width / group_data.tabs.len() as f64,
            GroupKind::Vertical => bounds.size.height / group_data.tabs.len() as f64,
        };

        let separator_color = self.config.border_color.to_nscolor().CGColor();
        for (index, layer) in self.separator_layers.iter().enumerate() {
            let separator_pos = (index + 1) as f64 * segment_length;
            let (sep_x, sep_y, sep_width, sep_height) = match group_data.group_kind {
                GroupKind::Horizontal => (separator_pos - 0.5, 0.0, 1.0, bounds.size.height),
                GroupKind::Vertical => (0.0, separator_pos - 0.5, bounds.size.width, 1.0),
            };
            layer.setFrame(CGRect::new(
                CGPoint::new(sep_x, sep_y),
                CGSize::new(sep_width, sep_height),
            ));
            layer.setBackgroundColor(Some(&separator_color));
            if layer.superlayer().is_none() {
                parent_layer.addSublayer(layer);
            }
        }
    }

    fn update_selected_layer(
        &mut self,
        parent_layer: &CALayer,
        group_data: &GroupDisplayData,
        bounds: CGRect,
    ) {
        if group_data.tabs.is_empty() {
            return;
        }

        let segment_frame = offset_along(
            ClickableIndicatorView::calculate_segment_frame(
                group_data,
                bounds,
                group_data.selected_index,
            ),
            group_data.group_kind,
            self.drag_offset(group_data.selected_index, bounds),
        );
        let is_dragged = self.is_dragged(group_data.selected_index);
        let selected_color = if group_data.is_selected {
            self.config.selected_color.to_nscolor()
        } else {
            self.config.inactive_selected_color.to_nscolor()
        };

        let selected_layer = self.selected_layer.get_or_insert_with(|| {
            let layer = CALayer::layer();
            parent_layer.addSublayer(&layer);
            layer
        });
        selected_layer.setFrame(segment_frame);
        selected_layer.setZPosition(if is_dragged { DRAGGED_SELECTED_Z } else { 0.0 });
        selected_layer.setBackgroundColor(Some(&selected_color.CGColor()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tabs(count: usize) -> Vec<TabData> {
        (0..count).map(|i| TabData::new(WindowId::new(1, i as u32))).collect()
    }

    #[test]
    fn dragging_a_tab_moves_the_tabs_it_passes() {
        let displacements = |from, to, offset, step| {
            (0..4)
                .map(|index| drag_displacement(index, from, to, offset, step))
                .collect::<Vec<_>>()
        };
        // Dragging right shifts the passed tabs left by one slot.
        assert_eq!(displacements(0, 2, 170.0, 100.0), [170.0, -100.0, -100.0, 0.0]);
        // Dragging left shifts the passed tabs right by one slot.
        assert_eq!(displacements(3, 1, -170.0, 100.0), [0.0, 100.0, 100.0, -170.0]);
        // Dragging within the original slot moves only the dragged tab.
        assert_eq!(displacements(1, 1, 20.0, 100.0), [0.0, 20.0, 0.0, 0.0]);

        // Vertical bars lay out tabs top-to-bottom; AppKit y increases upward.
        let group = GroupDisplayData {
            group_kind: GroupKind::Vertical,
            selected_index: 0,
            frame: CGRect::ZERO,
            is_selected: true,
            tabs: test_tabs(3),
        };
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(24.0, 300.0));
        assert_eq!(tab_step(&group, bounds), -100.0);
        assert_eq!(displacements(0, 1, -120.0, -100.0), [-120.0, 100.0, 0.0, 0.0]);
    }

    #[test]
    fn updating_with_changed_tabs_cancels_drag_and_snaps_pending_drop() {
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(300.0, 24.0));
        let config = crate::config::Config::default();
        let mut state = IndicatorState::new(
            &config.settings.group_bars,
            &config.settings.experimental.group_bars,
        );
        let group = |ids: &[u32], selected_index| GroupDisplayData {
            group_kind: GroupKind::Horizontal,
            selected_index,
            frame: bounds,
            is_selected: true,
            tabs: ids.iter().map(|&id| TabData::new(WindowId::new(1, id))).collect(),
        };

        assert_eq!(state.set_group_data(group(&[1, 2, 3], 0)), UpdateKind::Animate);

        // Updating with the same tab order preserves a pending drop.
        state.drag = Some(TabDrag {
            index: 0,
            start: 50.0,
            offset: Some(100.0),
            target: 1,
            dropped: true,
        });
        assert_eq!(state.set_group_data(group(&[1, 2, 3], 1)), UpdateKind::Animate);
        assert!(state.drag.is_some());

        // Updating with the reordered tab list clears the pending drop and snaps.
        assert_eq!(state.set_group_data(group(&[2, 1, 3], 1)), UpdateKind::Snap);
        assert!(state.drag.is_none());

        // An active (not yet dropped) drag is cancelled without snapping when
        // the tab list changes.
        state.drag = Some(TabDrag {
            index: 0,
            start: 50.0,
            offset: Some(40.0),
            target: 0,
            dropped: false,
        });
        assert_eq!(state.set_group_data(group(&[2, 1], 0)), UpdateKind::Animate);
        assert!(state.drag.is_none());
    }

    #[test]
    fn dragged_tab_layers_above_displaced_tabs() {
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(300.0, 24.0));
        let mut config = crate::config::Config::default();
        config.settings.experimental.group_bars.show_titles = true;
        let parent_layer = CALayer::layer();
        let mut state = IndicatorState::new(
            &config.settings.group_bars,
            &config.settings.experimental.group_bars,
        );
        state.group_data = Some(GroupDisplayData {
            group_kind: GroupKind::Horizontal,
            selected_index: 0,
            frame: bounds,
            is_selected: true,
            tabs: vec![
                TabData {
                    id: WindowId::new(1, 1),
                    title: Secret::new("One".to_string()),
                    icon: None,
                },
                TabData {
                    id: WindowId::new(1, 2),
                    title: Secret::new("Two".to_string()),
                    icon: None,
                },
            ],
        });
        state.update_layers(&parent_layer, bounds, 2.0);

        let z_positions = |state: &IndicatorState| {
            let selected = state.selected_layer.as_ref().unwrap().zPosition();
            let labels: Vec<_> = state
                .label_layers
                .iter()
                .map(|l| (l.icon.zPosition(), l.title.zPosition()))
                .collect();
            (selected, labels)
        };

        // At rest, every layer sits at z = 0.
        assert_eq!(z_positions(&state), (0.0, vec![(0.0, 0.0), (0.0, 0.0)]));

        // Dragging the selected tab raises its highlight above other tabs'
        // labels, and its own label above its highlight.
        state.drag = Some(TabDrag {
            index: 0,
            start: 50.0,
            offset: Some(60.0),
            target: 1,
            dropped: false,
        });
        state.update_layers(&parent_layer, bounds, 2.0);
        let (selected, labels) = z_positions(&state);
        assert!(selected > labels[1].0 && selected > labels[1].1);
        assert!(labels[0].0 > selected && labels[0].1 > selected);

        // Dragging an unselected tab leaves the selected highlight at rest.
        state.drag = Some(TabDrag {
            index: 1,
            start: 200.0,
            offset: Some(-60.0),
            target: 0,
            dropped: false,
        });
        state.update_layers(&parent_layer, bounds, 2.0);
        let (selected, labels) = z_positions(&state);
        assert_eq!(selected, 0.0);
        assert!(labels[1].0 > selected && labels[1].1 > selected);
        assert_eq!(labels[0], (0.0, 0.0));
    }

    #[test]
    fn narrow_tabs_have_no_close_button() {
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(400.0, 24.0));
        let group = |total_count| GroupDisplayData {
            group_kind: GroupKind::Horizontal,
            selected_index: 0,
            frame: bounds,
            is_selected: true,
            tabs: test_tabs(total_count),
        };
        let close_button =
            |count| ClickableIndicatorView::close_button_frame(&group(count), bounds, 0);
        // A 24pt bar has 15pt squares, so a tab needs 51pt for both of them.
        assert!(close_button(4).is_some());
        assert!(close_button(10).is_none());
    }

    #[test]
    fn test_segment_click_detection() {
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(300.0, 100.0));
        let group = |group_kind, total_count| GroupDisplayData {
            group_kind,
            selected_index: 0,
            frame: bounds,
            is_selected: true,
            tabs: test_tabs(total_count),
        };

        // Horizontal segments are 100px wide, ordered left to right.
        let horizontal = group(GroupKind::Horizontal, 3);
        let hit = |x, y| {
            ClickableIndicatorView::segment_at_point_static(
                CGPoint::new(x, y),
                &horizontal,
                &bounds,
            )
        };
        assert_eq!(hit(50.0, 98.0), Some(0));
        assert_eq!(hit(150.0, 98.0), Some(1));
        assert_eq!(hit(250.0, 98.0), Some(2));
        assert_eq!(hit(300.0, 98.0), Some(2)); // far edge
        assert_eq!(hit(50.0, -10.0), None);

        // Vertical segments are 25px tall, ordered top to bottom (y is up).
        let vertical = group(GroupKind::Vertical, 4);
        let hit = |x, y| {
            ClickableIndicatorView::segment_at_point_static(CGPoint::new(x, y), &vertical, &bounds)
        };
        assert_eq!(hit(298.0, 87.0), Some(0));
        assert_eq!(hit(298.0, 62.0), Some(1));
        assert_eq!(hit(298.0, 37.0), Some(2));
        assert_eq!(hit(298.0, 12.0), Some(3));
        assert_eq!(hit(298.0, 0.0), Some(3)); // far edge
        assert_eq!(hit(-10.0, 50.0), None);

        assert_eq!(
            ClickableIndicatorView::segment_at_point_static(
                CGPoint::new(10.0, 10.0),
                &group(GroupKind::Horizontal, 0),
                &bounds,
            ),
            None
        );
    }

    #[test]
    fn hit_testing_matches_drawn_segments() {
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(40.0, 120.0));
        for kind in [GroupKind::Horizontal, GroupKind::Vertical] {
            let data = GroupDisplayData {
                group_kind: kind,
                selected_index: 0,
                frame: bounds,
                is_selected: true,
                tabs: test_tabs(5),
            };
            for index in 0..5 {
                let frame = ClickableIndicatorView::calculate_segment_frame(&data, bounds, index);
                assert_eq!(
                    ClickableIndicatorView::segment_at_point_static(frame.mid(), &data, &bounds),
                    Some(index),
                    "{kind:?} segment {index}"
                );
            }
        }
    }

    #[test]
    fn vertical_labels_run_from_the_top_of_the_segment() {
        let segment = CGRect::new(CGPoint::new(0.0, 100.0), CGSize::new(24.0, 200.0));
        let layout = LabelLayout::new(GroupKind::Vertical, segment, 16.0);
        let square = |x, y| CGRect::new(CGPoint::new(x, y), CGSize::new(16.0, 16.0));
        assert_eq!(layout.icon, Some(square(4.0, 276.0)));
        assert_eq!(layout.close_button, Some(square(4.0, 108.0)));
        assert_eq!(layout.title_length, 142.0);

        // Too short for the icon and the close button.
        let segment = CGRect::new(CGPoint::new(0.0, 100.0), CGSize::new(24.0, 50.0));
        let layout = LabelLayout::new(GroupKind::Vertical, segment, 16.0);
        assert_eq!(layout.icon, Some(square(4.0, 126.0)));
        assert_eq!(layout.close_button, None);

        // Too short for the icon.
        let segment = CGRect::new(CGPoint::new(0.0, 100.0), CGSize::new(24.0, 30.0));
        assert_eq!(LabelLayout::new(GroupKind::Vertical, segment, 16.0).icon, None);
    }

    #[test]
    fn points_beyond_the_bar_map_to_its_end_segments() {
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(24.0, 300.0));
        let group = GroupDisplayData {
            group_kind: GroupKind::Vertical,
            selected_index: 0,
            frame: bounds,
            is_selected: true,
            tabs: test_tabs(3),
        };
        let segment =
            |y| ClickableIndicatorView::segment_along(CGPoint::new(12.0, y), &group, &bounds);
        assert_eq!(segment(350.0), 0);
        assert_eq!(segment(150.0), 1);
        assert_eq!(segment(-50.0), 2);
    }
}
