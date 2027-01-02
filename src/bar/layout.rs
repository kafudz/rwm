//! Pure bar layout math: centre-group placement, status-label spans and
//! prefix spans. No X11 calls; unit-tested in `super`.

use super::*;
use crate::font::parse_pattern;
use crate::network::{status_labels, StatusIcon};

/// Fit a square control icon cell to the bar without limiting it to the font's
/// cap height. Short custom bars reduce the cell to preserve vertical insets.
pub(super) fn fit_icon_cell_size(preferred: u32, bar_height: u32, vertical_inset: u32) -> u32 {
    preferred
        .min(bar_height.saturating_sub(vertical_inset).max(1))
        .max(1)
}

pub(super) fn centered_span(width: u32, left: i32, right: i32) -> Option<(i32, u32)> {
    let available = right.saturating_sub(left).max(0) as u32;
    if width > available {
        return None;
    }
    let offset = (available - width) / 2;
    Some((
        left.saturating_add(offset.min(i32::MAX as u32) as i32),
        width,
    ))
}

/// Resolve a font's configured/default pixel size and scale it with the bar.
/// `FontSet::load_with_dpi` applies display-DPI scaling afterwards.
pub(super) fn scaled_font_size(pattern: &str, requested: Option<f32>, bar_scale: f32) -> f32 {
    let (_, pattern_size) = parse_pattern(pattern);
    let base = requested.unwrap_or(pattern_size);
    let valid = if base.is_finite() && base > 0.0 {
        base
    } else {
        12.0
    };
    (valid * bar_scale).clamp(1.0, 256.0)
}

/// Width of a text-label cluster. Each token receives horizontal padding and
/// labels are separated by a fixed gap. The measuring closure is the same font
/// advance calculation used by the renderer, so hit boxes exactly follow text.
pub(super) fn status_labels_width_for<F>(text: &str, pad_x: u32, gap: u32, mut measure: F) -> u32
where
    F: FnMut(&str) -> u32,
{
    let mut total = 0u32;
    let mut count = 0u32;
    for label in status_labels(text) {
        if count > 0 {
            total = total.saturating_add(gap);
        }
        total = total.saturating_add(measure(label).saturating_add(pad_x.saturating_mul(2)));
        count = count.saturating_add(1);
    }
    total
}

/// Index of the first status label for `kind` in the rendered label sequence.
pub(super) fn status_label_index_for(text: &str, icon: StatusIcon) -> Option<usize> {
    status_labels(text).position(|label| status_label_kind(label) == Some(icon))
}

/// Box `(x, width)` of the `index`-th status label in a right-aligned cluster.
/// The label width is measured with the active font and includes its horizontal
/// padding; `leading_pad` is the cluster's outer left inset.
pub(super) fn status_label_span_for<F>(
    span: (i32, u32),
    text: &str,
    index: usize,
    pad_x: u32,
    gap: u32,
    leading_pad: u32,
    mut measure: F,
) -> Option<(i32, u32)>
where
    F: FnMut(&str) -> u32,
{
    let mut x = span
        .0
        .saturating_add(leading_pad.min(i32::MAX as u32) as i32);
    for (current, label) in status_labels(text).enumerate() {
        let width = measure(label).saturating_add(pad_x.saturating_mul(2));
        if current == index {
            return Some((x, width));
        }
        x = x
            .saturating_add(width.min(i32::MAX as u32) as i32)
            .saturating_add(gap.min(i32::MAX as u32) as i32);
    }
    None
}

/// Index of the label whose clickable cell centre is nearest to `x`. A click
/// in the inter-label gap is assigned to the nearest adjacent label.
pub(super) fn status_label_index_at_for<F>(
    span: (i32, u32),
    text: &str,
    x: i32,
    pad_x: u32,
    gap: u32,
    leading_pad: u32,
    mut measure: F,
) -> Option<usize>
where
    F: FnMut(&str) -> u32,
{
    status_labels(text)
        .enumerate()
        .filter_map(|(index, _)| {
            let (left, width) =
                status_label_span_for(span, text, index, pad_x, gap, leading_pad, &mut measure)?;
            let centre = left.saturating_add((width / 2).min(i32::MAX as u32) as i32);
            Some((index, (x as i64 - centre as i64).unsigned_abs()))
        })
        .min_by_key(|&(_, distance)| distance)
        .map(|(index, _)| index)
}

/// Inputs to `status_icon_prefix_spans_for`.
pub(super) struct PrefixSpansInput {
    pub(super) network_x: Option<i32>,
    pub(super) status_x: i32,
    pub(super) left_pad: u32,
    /// Space inside a status cell before its icon.
    pub(super) label_pad: u32,
    pub(super) caps_launcher_gap: u32,
    pub(super) launcher_network_gap: u32,
    /// Visible Caps Lock cell width; zero when Caps Lock is inactive or the
    /// module is hidden, which still leaves the anchor used by the tray.
    pub(super) caps_size: u32,
    pub(super) launcher_size: u32,
    /// Whether the launcher module is visible at all.
    pub(super) launcher_visible: bool,
    pub(super) tray_width: u32,
    pub(super) caps_tray_gap: u32,
    pub(super) tray_launcher_gap: u32,
}

/// Total width reserved by the status area (external status text and/or
/// native modules). Hidden modules contribute no width or inter-module gap.
pub(crate) fn status_area_width_for<I>(
    show_status: bool,
    external_width: u32,
    show_modules: bool,
    module_widths: I,
    module_gap: u32,
) -> u32
where
    I: IntoIterator<Item = u32>,
{
    let external = if show_status { external_width } else { 0 };
    if !show_modules {
        return external;
    }
    let mut modules = 0u32;
    let mut count = 0u32;
    for width in module_widths {
        if count > 0 {
            modules = modules.saturating_add(module_gap);
        }
        modules = modules.saturating_add(width);
        count = count.saturating_add(1);
    }
    if count == 0 {
        return external;
    }
    let between = if external > 0 { module_gap } else { 0 };
    external.saturating_add(between).saturating_add(modules)
}

/// Centered square card inside a tag's horizontal slot. Used by both the
/// selected/urgent workspace card and the hover highlight so they share the
/// exact same size and position.
pub(crate) fn tag_card_rect(x: i32, width: u32, height: u32, side: u32) -> Rect {
    let side = side.min(width);
    Rect::new(
        x.saturating_add(((width - side) / 2) as i32),
        (height.saturating_sub(side) / 2) as i32,
        side,
        side.min(height),
    )
}

/// Width of the visible left prefix (tags and layout symbol). Each hidden
/// module contributes zero, matching drawing and click hit-testing.
pub(crate) fn visible_prefix_width<I>(
    show_tags: bool,
    tag_widths: I,
    show_layout: bool,
    layout_width: u32,
) -> i32
where
    I: IntoIterator<Item = u32>,
{
    let clamp = |v: u32| v.min(i32::MAX as u32) as i32;
    let mut width = 0i32;
    if show_tags {
        for tag in tag_widths {
            width = width.saturating_add(clamp(tag));
        }
    }
    if show_layout {
        width = width.saturating_add(clamp(layout_width));
    }
    width
}

/// Inputs to `center_module_layout_for_group`.
pub(super) struct CenterGroupInput {
    pub(super) clock_width: u32,
    pub(super) lrpad: u32,
    pub(super) left: i32,
    pub(super) right: i32,
    pub(super) full_width: u32,
    pub(super) tray_width: u32,
    pub(super) tray_gap: u32,
    pub(super) caps_width: u32,
    pub(super) caps_gap: u32,
}

/// Inputs to `Bar::center_module_layout_with_caps` besides the clock text
/// (from which the clock width and Caps visibility are derived).
pub(crate) struct CenterCapsInput {
    pub(crate) left: i32,
    pub(crate) right: i32,
    pub(crate) full_width: u32,
    pub(crate) tray_width: u32,
    pub(crate) tray_gap: u32,
    pub(crate) caps_width: u32,
    pub(crate) caps_gap: u32,
}

/// Boxes `(caps, launcher)` for legacy right-side control layouts. When the
/// after-Caps tray mode is enabled, its slot is inserted between Caps Lock and
/// MENU. The default dynamic-centre layout draws Caps Lock beside the clock
/// instead and uses only the launcher span as the right-side boundary.
///
/// `network_x` is the left edge of the status-label cluster; its first label is
/// drawn `left_pad` pixels into that box. Without a status cluster the launcher
/// sits `launcher_network_gap` pixels left of `status_x`. Hidden modules
/// collapse to zero width (launcher returns `None`) so drawing, hit-testing and
/// the centre layout do not reserve space for them. Caps Lock still returns a
/// zero-width anchor when hidden/inactive so after-Caps tray placement keeps its
/// slot.
pub(super) fn status_icon_prefix_spans_for(
    input: PrefixSpansInput,
) -> ((i32, u32), Option<(i32, u32)>) {
    let PrefixSpansInput {
        network_x,
        status_x,
        left_pad,
        label_pad,
        caps_launcher_gap,
        launcher_network_gap,
        caps_size,
        launcher_size,
        launcher_visible,
        tray_width,
        caps_tray_gap,
        tray_launcher_gap,
    } = input;
    let clamp = |v: u32| v.min(i32::MAX as u32) as i32;
    let base = match network_x {
        Some(nx) => nx.saturating_add(clamp(left_pad)),
        None => status_x,
    };
    // Hidden modules still yield no box/width; the Caps slot keeps an anchor
    // (possibly zero-width) for after-Caps tray placement.
    let launcher = launcher_visible.then(|| {
        let launcher_right = base.saturating_sub(clamp(launcher_network_gap));
        (
            launcher_right.saturating_sub(clamp(launcher_size)),
            launcher_size,
        )
    });
    let caps_to_next_gap = if launcher.is_some() {
        if tray_width > 1 {
            clamp(caps_tray_gap)
                .saturating_add(clamp(tray_width))
                .saturating_add(clamp(tray_launcher_gap))
        } else {
            clamp(caps_launcher_gap)
        }
    } else if tray_width > 1 {
        // No launcher: the tray still sits between Caps Lock and the status
        // cluster. Its window already ends with one icon gap, so it reaches to
        // the first status icon and the gap seen is exactly that one.
        clamp(caps_tray_gap)
            .saturating_add(clamp(tray_width))
            .saturating_sub(if network_x.is_some() {
                clamp(label_pad)
            } else {
                0
            })
    } else {
        clamp(launcher_network_gap)
    };
    let caps_base = launcher.map_or(base, |(launcher_x, _)| launcher_x);
    let caps_right = caps_base.saturating_sub(caps_to_next_gap);
    let caps_x = caps_right.saturating_sub(clamp(caps_size));
    ((caps_x, caps_size), launcher)
}

/// Width of the clock's rendered content (the clock icon, its gap and the
/// time), which is also the popup overline. In the default dynamic-centre
/// layout, the Caps Lock cell is measured separately immediately to the left
/// of this clock content; legacy layouts keep their own right-side placement.
pub(super) fn clock_overline_width_scaled(
    text_width: u32,
    clock_icon_size: u32,
    clock_icon_gap: u32,
) -> u32 {
    clock_icon_size
        .saturating_add(clock_icon_gap)
        .saturating_add(text_width)
}

/// Resolve the single overline from the same popup anchor used by the click
/// handler and popup process lifecycle. Geometry is supplied by the renderer,
/// so the indicator cannot drift from the clickable control when the bar
/// layout changes.
pub(super) fn popup_overline_span(
    active_popup: Option<PopupAnchor>,
    clock_span: Option<(i32, u32)>,
    launcher_span: Option<(i32, u32)>,
    status_span: Option<(i32, u32)>,
) -> Option<(i32, u32)> {
    match active_popup? {
        PopupAnchor::Clock => clock_span,
        PopupAnchor::Launcher => launcher_span,
        PopupAnchor::Status(_) => status_span,
    }
}

/// Convert the right edge of the padded clock hitbox to the visible content
/// edge. The renderer starts content at floor(lrpad / 2), leaving the
/// complementary half as trailing padding.
pub(super) fn clock_visible_right(box_right: i32, lrpad: u32) -> i32 {
    let trailing_pad = lrpad.saturating_sub(lrpad / 2).min(i32::MAX as u32) as i32;
    box_right.saturating_sub(trailing_pad)
}

/// Place the clock and optional tray as one centre group. The group is anchored
/// to the monitor midpoint and shifts left only when right-side controls need
/// room. `center_module_layout_for_group` adds the optional Caps Lock prefix.
pub(super) fn center_module_layout_for(
    clock_width: u32,
    lrpad: u32,
    left: i32,
    right: i32,
    full_width: u32,
    tray_width: u32,
    tray_gap: u32,
) -> Option<CenterModuleLayout> {
    center_module_layout_for_group(CenterGroupInput {
        clock_width,
        lrpad,
        left,
        right,
        full_width,
        tray_width,
        tray_gap,
        caps_width: 0,
        caps_gap: 0,
    })
}

/// Place an optional Caps Lock cell, clock and tray as one dynamic centre
/// group. The visible order is `Caps Lock -> Clock -> Tray`. The group is
/// centred on the monitor midpoint and only shifts left to avoid controls on
/// its right; it is never pushed right to compensate for the workspace prefix.
/// If the tray cannot fit, Caps Lock + clock are kept centred and the tray is
/// hidden. If that pair cannot fit, the clock alone is retained where possible.
pub(super) fn center_module_layout_for_group(
    input: CenterGroupInput,
) -> Option<CenterModuleLayout> {
    let CenterGroupInput {
        clock_width,
        lrpad,
        left,
        right,
        full_width,
        tray_width,
        tray_gap,
        caps_width,
        caps_gap,
    } = input;
    if clock_width == 0 || full_width == 0 {
        return None;
    }

    let leading_pad = (lrpad / 2).min(i32::MAX as u32) as i32;
    let trailing_pad = lrpad.saturating_sub(lrpad / 2).min(i32::MAX as u32) as i32;
    let content_width = clock_width.saturating_sub(lrpad);
    let bar_center = (full_width.min(i32::MAX as u32) / 2) as i32;
    let caps_gap = if caps_width > 0 { caps_gap } else { 0 };
    let visible_caps_width = if caps_width > 0 { caps_width } else { 0 };

    let build_layout =
        |visible_left: i32, include_caps: bool, include_tray: bool| -> CenterModuleLayout {
            let active_caps_width = if include_caps { visible_caps_width } else { 0 };
            let active_caps_gap = if include_caps { caps_gap } else { 0 };
            let caps_span = include_caps.then_some((visible_left, active_caps_width));
            let clock_visible_left = visible_left
                .saturating_add(active_caps_width.min(i32::MAX as u32) as i32)
                .saturating_add(active_caps_gap.min(i32::MAX as u32) as i32);
            let clock_x = clock_visible_left.saturating_sub(leading_pad);
            let tray_clock_right = include_tray.then_some(
                clock_visible_left.saturating_add(content_width.min(i32::MAX as u32) as i32),
            );
            CenterModuleLayout {
                caps_span,
                clock_span: (clock_x, clock_width),
                tray_clock_right,
            }
        };

    let left_bound = left.max(0);
    let right_bound = right.min(full_width.min(i32::MAX as u32) as i32);

    // First preference: centre the complete Caps + clock + tray group. As in
    // the previous clock/tray layout, reserve an outer gap after the tray for
    // the right-side launcher/status cluster without biasing the group's centre.
    if tray_width > 1 {
        let group_width = visible_caps_width
            .saturating_add(caps_gap)
            .saturating_add(content_width)
            .saturating_add(tray_gap)
            .saturating_add(tray_width);
        let ideal_left = bar_center.saturating_sub((group_width.min(i32::MAX as u32) / 2) as i32);
        let group_right = right_bound.saturating_sub(tray_gap.min(i32::MAX as u32) as i32);
        let max_left = group_right.saturating_sub(group_width.min(i32::MAX as u32) as i32);
        let visible_left = ideal_left.min(max_left);
        if visible_left >= left_bound {
            return Some(build_layout(visible_left, visible_caps_width > 0, true));
        }
    }

    // If the tray would overlap another control, keep the Caps + clock pair
    // centred and let the XEmbed tray hide itself for this refresh.
    if visible_caps_width > 0 {
        let group_width = visible_caps_width
            .saturating_add(caps_gap)
            .saturating_add(content_width);
        let ideal_left = bar_center.saturating_sub((group_width.min(i32::MAX as u32) / 2) as i32);
        let outer_gap = if tray_width > 1 { tray_gap } else { 0 };
        let group_right = right_bound.saturating_sub(outer_gap.min(i32::MAX as u32) as i32);
        let max_left = group_right.saturating_sub(group_width.min(i32::MAX as u32) as i32);
        let visible_left = ideal_left.min(max_left);
        if visible_left >= left_bound {
            return Some(build_layout(visible_left, true, false));
        }
    }

    // Last fallback: centre only the clock. This preserves the highest-value
    // control on narrow bars and never draws a Caps icon over workspace labels.
    let ideal_left = bar_center.saturating_sub((content_width.min(i32::MAX as u32) / 2) as i32);
    let content_left = left_bound.saturating_add(leading_pad);
    let content_right = right_bound.saturating_sub(trailing_pad);
    let max_left = content_right.saturating_sub(content_width.min(i32::MAX as u32) as i32);
    let visible_left = ideal_left.min(max_left);
    if visible_left < content_left {
        return None;
    }
    Some(build_layout(visible_left, false, false))
}
